//! The whole sign-in flow against a fake provider that serves HTTPS with a
//! self-signed certificate. Needs no database.

#[macro_use]
extern crate rocket;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use ethel::auth::{self, SESSION_COOKIE};
use ethel::oidc::{self, OidcConfig};
use openidconnect::reqwest::Url;
use openssl::asn1::Asn1Time;
use openssl::bn::BigNum;
use openssl::hash::MessageDigest;
use openssl::pkey::{PKey, Private};
use openssl::rsa::Rsa;
use openssl::sign::Signer;
use openssl::ssl::{SslAcceptor, SslMethod};
use openssl::x509::extension::{BasicConstraints, SubjectAlternativeName};
use openssl::x509::{X509NameBuilder, X509};
use rocket::http::Status;
use rocket::local::blocking::{Client, LocalResponse};
use rocket::serde::json::serde_json::{json, Value};

const CLIENT_ID: &str = "ethel-client";
const PUBLIC_URL: &str = "https://ethel.example.test";

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn base64url(bytes: &[u8]) -> String {
    openssl::base64::encode_block(bytes).replace('+', "-").replace('/', "_").replace('=', "")
}

fn rsa_key() -> PKey<Private> {
    PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap()
}

/// A self-signed certificate for `localhost` that is also marked as a CA, as
/// `openssl req -x509` produces by default.
fn self_signed(key: &PKey<Private>) -> X509 {
    let mut name = X509NameBuilder::new().unwrap();
    name.append_entry_by_text("CN", "localhost").unwrap();
    let name = name.build();

    let mut cert = X509::builder().unwrap();
    cert.set_version(2).unwrap();
    cert.set_serial_number(&BigNum::from_u32(1).unwrap().to_asn1_integer().unwrap()).unwrap();
    cert.set_subject_name(&name).unwrap();
    cert.set_issuer_name(&name).unwrap();
    cert.set_pubkey(key).unwrap();
    cert.set_not_before(&Asn1Time::days_from_now(0).unwrap()).unwrap();
    cert.set_not_after(&Asn1Time::days_from_now(1).unwrap()).unwrap();
    cert.append_extension(BasicConstraints::new().critical().ca().build().unwrap()).unwrap();
    let san = SubjectAlternativeName::new()
        .dns("localhost")
        .build(&cert.x509v3_context(None, None))
        .unwrap();
    cert.append_extension(san).unwrap();
    cert.sign(key, MessageDigest::sha256()).unwrap();
    cert.build()
}

fn sign_jwt(key: &PKey<Private>, claims: &Value) -> String {
    let header = json!({ "alg": "RS256", "kid": "test" });
    let input = format!(
        "{}.{}",
        base64url(header.to_string().as_bytes()),
        base64url(claims.to_string().as_bytes())
    );
    let mut signer = Signer::new(MessageDigest::sha256(), key).unwrap();
    signer.update(input.as_bytes()).unwrap();
    format!("{input}.{}", base64url(&signer.sign_to_vec().unwrap()))
}

#[derive(Default)]
struct Tokens {
    /// Returned by the token endpoint.
    id_token: String,
    /// Body of the last token request.
    request: String,
}

struct Provider {
    issuer: String,
    ca_pem: Vec<u8>,
    signing_key: PKey<Private>,
    tokens: Arc<Mutex<Tokens>>,
}

impl Provider {
    fn start() -> Self {
        let tls_key = rsa_key();
        let cert = self_signed(&tls_key);
        let mut acceptor = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server()).unwrap();
        acceptor.set_private_key(&tls_key).unwrap();
        acceptor.set_certificate(&cert).unwrap();
        let acceptor = acceptor.build();

        let signing_key = rsa_key();
        let public = signing_key.rsa().unwrap();
        let jwks = json!({ "keys": [{
            "kty": "RSA", "use": "sig", "alg": "RS256", "kid": "test",
            "n": base64url(&public.n().to_vec()),
            "e": base64url(&public.e().to_vec()),
        }]});

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("https://localhost:{}", listener.local_addr().unwrap().port());
        let issuer = format!("{base}/application/o/ethel/");
        let discovery = json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "jwks_uri": format!("{base}/jwks"),
            "response_types_supported": ["code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["RS256"],
        });

        let tokens = Arc::new(Mutex::new(Tokens::default()));
        let shared = tokens.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                // A client that rejects the certificate fails the handshake.
                let Ok(stream) = acceptor.accept(stream.unwrap()) else { continue };
                let mut reader = BufReader::new(stream);
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let mut length: usize = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();

                let path = request_line.split(' ').nth(1).unwrap_or_default();
                let response = match path {
                    "/application/o/ethel/.well-known/openid-configuration" => discovery.to_string(),
                    "/jwks" => jwks.to_string(),
                    "/token" => {
                        let mut tokens = shared.lock().unwrap();
                        tokens.request = String::from_utf8(body).unwrap();
                        json!({
                            "access_token": "access",
                            "token_type": "Bearer",
                            "id_token": tokens.id_token,
                        })
                        .to_string()
                    }
                    _ => panic!("unexpected request: {request_line}"),
                };
                let mut stream = reader.into_inner();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                )
                .unwrap();
                let _ = stream.shutdown();
            }
        });

        Self { issuer, ca_pem: cert.to_pem().unwrap(), signing_key, tokens }
    }

    fn app(&self) -> Client {
        app(&self.issuer, Some(&self.ca_pem))
    }

    /// Claims of a valid ID token for this sign-in.
    fn claims(&self, pending: &Pending) -> Value {
        json!({
            "iss": self.issuer,
            "aud": CLIENT_ID,
            "sub": "someone",
            "iat": now(),
            "exp": now() + 300,
            "nonce": pending.nonce,
        })
    }

    /// Returns from "authentik" with a code whose ID token has these claims.
    fn finish<'c>(&self, app: &'c Client, pending: &Pending, claims: Value) -> LocalResponse<'c> {
        self.tokens.lock().unwrap().id_token = sign_jwt(&self.signing_key, &claims);
        app.get(format!("{}?code=the-code&state={}", oidc::CALLBACK_PATH, pending.state)).dispatch()
    }
}

fn app(issuer: &str, ca_pem: Option<&[u8]>) -> Client {
    let config = OidcConfig::new(PUBLIC_URL, issuer, CLIENT_ID, "shh", ca_pem).unwrap();
    let rocket = rocket::build()
        .manage(config)
        .mount("/api/auth", routes![auth::me])
        .mount("/api/auth/oidc", routes![oidc::login, oidc::callback]);
    Client::tracked(rocket).unwrap()
}

/// What Ethel sent to the authorization endpoint.
struct Pending {
    url: Url,
    state: String,
    nonce: String,
}

fn param(url: &Url, name: &str) -> String {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .unwrap_or_else(|| panic!("no {name} in {url}"))
        .1
        .into_owned()
}

fn location<'r>(response: &'r LocalResponse<'_>) -> &'r str {
    response.headers().get_one("Location").expect("a redirect")
}

fn begin(app: &Client) -> Pending {
    let response = app.get("/api/auth/oidc/login").dispatch();
    let url = Url::parse(location(&response)).expect("redirect to the provider");
    Pending { state: param(&url, "state"), nonce: param(&url, "nonce"), url }
}

fn signed_in(app: &Client) -> bool {
    app.get("/api/auth/me").dispatch().status() == Status::NoContent
}

fn assert_rejected(app: &Client, response: LocalResponse<'_>, code: &str) {
    assert_eq!(location(&response), format!("/login?error={code}"));
    assert!(!signed_in(app));
}

#[test]
fn a_successful_sign_in_starts_a_session() {
    let provider = Provider::start();
    let app = provider.app();

    let response = app.get("/api/auth/oidc/login").dispatch();
    let flow_cookie = response.headers().get_one("Set-Cookie").unwrap().to_string();
    for attribute in ["HttpOnly", "Secure", "SameSite=Lax", "Path=/api/auth/oidc"] {
        assert!(flow_cookie.contains(attribute), "{attribute}: {flow_cookie}");
    }

    let pending = begin(&app);
    assert_eq!(pending.url.path(), "/authorize");
    assert_eq!(param(&pending.url, "client_id"), CLIENT_ID);
    assert_eq!(param(&pending.url, "response_type"), "code");
    assert_eq!(param(&pending.url, "code_challenge_method"), "S256");
    assert_eq!(
        param(&pending.url, "redirect_uri"),
        "https://ethel.example.test/api/auth/oidc/callback"
    );

    let response = provider.finish(&app, &pending, provider.claims(&pending));
    assert_eq!(location(&response), "/bottles");
    let session = response
        .headers()
        .get("Set-Cookie")
        .find(|c| c.starts_with(SESSION_COOKIE))
        .expect("session cookie")
        .to_string();
    for attribute in ["HttpOnly", "Secure", "SameSite=Strict"] {
        assert!(session.contains(attribute), "{attribute}: {session}");
    }
    assert!(signed_in(&app));

    // PKCE: the verifier sent with the code matches the earlier challenge.
    let request = provider.tokens.lock().unwrap().request.clone();
    let form = Url::parse(&format!("https://x/?{request}")).unwrap();
    assert_eq!(param(&form, "code"), "the-code");
    let digest = openssl::sha::sha256(param(&form, "code_verifier").as_bytes());
    assert_eq!(base64url(&digest), param(&pending.url, "code_challenge"));
}

#[test]
fn invalid_id_tokens_are_rejected() {
    let provider = Provider::start();
    for (claim, value) in [
        ("nonce", json!("someone-elses-nonce")),
        ("aud", json!("another-app")),
        ("iss", json!("https://evil.example/")),
        ("exp", json!(now() - 3600)),
    ] {
        let app = provider.app();
        let pending = begin(&app);
        let mut claims = provider.claims(&pending);
        claims[claim] = value;
        let response = provider.finish(&app, &pending, claims);
        assert_rejected(&app, response, "failed");
    }
}

#[test]
fn an_id_token_signed_with_another_key_is_rejected() {
    let provider = Provider::start();
    let app = provider.app();
    let pending = begin(&app);
    provider.tokens.lock().unwrap().id_token = sign_jwt(&rsa_key(), &provider.claims(&pending));
    let response =
        app.get(format!("{}?code=c&state={}", oidc::CALLBACK_PATH, pending.state)).dispatch();
    assert_rejected(&app, response, "failed");
}

#[test]
fn a_callback_needs_the_matching_state_and_works_once() {
    let provider = Provider::start();
    let app = provider.app();

    // No sign-in was started in this browser.
    let response = app.get("/api/auth/oidc/callback?code=c&state=guess").dispatch();
    assert_rejected(&app, response, "expired");

    let pending = begin(&app);
    let response = app.get("/api/auth/oidc/callback?code=c&state=wrong").dispatch();
    assert_rejected(&app, response, "expired");

    // The failed attempt used up the flow.
    let response = provider.finish(&app, &pending, provider.claims(&pending));
    assert_rejected(&app, response, "expired");
}

#[test]
fn access_denied_by_the_provider_is_reported() {
    let provider = Provider::start();
    let app = provider.app();
    let pending = begin(&app);
    let response = app
        .get(format!("{}?error=access_denied&state={}", oidc::CALLBACK_PATH, pending.state))
        .dispatch();
    assert_rejected(&app, response, "denied");
}

#[test]
fn the_self_signed_certificate_is_rejected_unless_configured() {
    let provider = Provider::start();
    let app = app(&provider.issuer, None);
    let response = app.get("/api/auth/oidc/login").dispatch();
    assert_rejected(&app, response, "unavailable");
}

#[test]
fn bad_settings_refuse_to_start() {
    let new = |public: &str, issuer: &str, ca: Option<&[u8]>| {
        OidcConfig::new(public, issuer, "id", "secret", ca).is_ok()
    };
    let issuer = "https://auth.example.test/application/o/ethel/";
    assert!(new(PUBLIC_URL, issuer, None));
    assert!(!new("ethel.example.test", issuer, None));
    assert!(!new("https://ethel.example.test/app", issuer, None));
    assert!(!new(PUBLIC_URL, "http://auth.example.test/", None));
    assert!(!new(PUBLIC_URL, issuer, Some(b"not a certificate")));
}
