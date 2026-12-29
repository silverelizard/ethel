//! Sign-in through authentik (OpenID Connect authorization code flow + PKCE).
//!
//! `GET /api/auth/oidc/login` stores the state, nonce and PKCE verifier in a
//! short-lived private cookie and redirects to authentik.
//! `GET /api/auth/oidc/callback` checks them, exchanges the code, validates the
//! ID token and starts an Ethel session. Who may sign in is decided by the
//! application bindings in authentik.
//!
//! The provider is contacted only during sign-in (discovery and signing keys
//! are fetched each time), so the app starts and serves the public list while
//! authentik is down, and key rotation needs no restart.

use std::error::Error;
use std::time::Duration;

use openidconnect::core::{CoreAuthenticationFlow, CoreClient, CoreProviderMetadata};
use openidconnect::reqwest::{redirect, Certificate, Client, Url};
use openidconnect::{
    AuthorizationCode, ClientId, ClientSecret, CsrfToken, IssuerUrl, Nonce, PkceCodeChallenge,
    PkceCodeVerifier, RedirectUrl, TokenResponse,
};
use rocket::http::{Cookie, CookieJar, SameSite};
use rocket::response::Redirect;
use rocket::serde::{json, Deserialize, Serialize};
use rocket::State;

use crate::auth;

const FLOW_COOKIE: &str = "ethel_oidc";
const FLOW_PATH: &str = "/api/auth/oidc";
const FLOW_MAX_AGE_SECS: u64 = 10 * 60;
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
pub const CALLBACK_PATH: &str = "/api/auth/oidc/callback";

/// Provider configuration, read once at launch.
pub struct OidcConfig {
    issuer: IssuerUrl,
    client_id: ClientId,
    client_secret: ClientSecret,
    redirect_url: RedirectUrl,
    secure_cookie: bool,
    http: Client,
}

impl OidcConfig {
    /// `ca_pem` holds extra certificates to trust when talking to the
    /// provider (a private CA or a self-signed certificate).
    pub fn new(
        public_url: &str,
        issuer: &str,
        client_id: &str,
        client_secret: &str,
        ca_pem: Option<&[u8]>,
    ) -> Result<Self, String> {
        let public = Url::parse(public_url)
            .map_err(|e| format!("ETHEL_PUBLIC_URL is not a valid URL: {e}"))?;
        if !matches!(public.scheme(), "http" | "https")
            || public.path() != "/"
            || public.query().is_some()
            || public.fragment().is_some()
        {
            return Err("ETHEL_PUBLIC_URL must look like https://ethel.example.com".into());
        }
        if !issuer.starts_with("https://") {
            return Err("ETHEL_OIDC_ISSUER must be an https:// URL".into());
        }
        let issuer = IssuerUrl::new(issuer.to_string())
            .map_err(|e| format!("ETHEL_OIDC_ISSUER is not a valid URL: {e}"))?;
        let redirect_url =
            RedirectUrl::new(format!("{}{CALLBACK_PATH}", public.as_str().trim_end_matches('/')))
                .map_err(|e| format!("ETHEL_PUBLIC_URL is not a valid URL: {e}"))?;

        // Following redirects would open the client up to SSRF.
        let mut http = Client::builder().redirect(redirect::Policy::none()).timeout(HTTP_TIMEOUT);
        if let Some(pem) = ca_pem {
            let certs = Certificate::from_pem_bundle(pem)
                .map_err(|e| format!("ETHEL_OIDC_CA_FILE is not a PEM certificate: {e}"))?;
            if certs.is_empty() {
                return Err("ETHEL_OIDC_CA_FILE contains no PEM certificate".into());
            }
            for cert in certs {
                http = http.add_root_certificate(cert);
            }
        }

        Ok(Self {
            issuer,
            client_id: ClientId::new(client_id.to_string()),
            client_secret: ClientSecret::new(client_secret.to_string()),
            redirect_url,
            secure_cookie: public.scheme() == "https",
            http: http.build().map_err(|e| format!("could not set up the HTTP client: {e}"))?,
        })
    }

    /// Reads the `ETHEL_*` settings from the environment. Fails closed: the
    /// app must not start without a way to check who is signing in.
    pub fn from_env() -> Result<Self, String> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let required = |name: &str| var(name).ok_or_else(|| format!("{name} must be set"));
        let ca_pem = var("ETHEL_OIDC_CA_FILE")
            .map(|path| {
                std::fs::read(&path)
                    .map_err(|e| format!("could not read ETHEL_OIDC_CA_FILE ({path}): {e}"))
            })
            .transpose()?;
        Self::new(
            &required("ETHEL_PUBLIC_URL")?,
            &required("ETHEL_OIDC_ISSUER")?,
            &required("ETHEL_OIDC_CLIENT_ID")?,
            &required("ETHEL_OIDC_CLIENT_SECRET")?,
            ca_pem.as_deref(),
        )
    }

    async fn discover(&self) -> Result<CoreProviderMetadata, String> {
        CoreProviderMetadata::discover_async(self.issuer.clone(), &self.http)
            .await
            .map_err(|e| format!("discovery failed: {}", describe(&e)))
    }
}

/// An error with its causes; the top-level message alone rarely says enough
/// (e.g. which certificate check failed).
fn describe(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    text
}

/// What must survive the round trip to authentik.
#[derive(Serialize, Deserialize)]
#[serde(crate = "rocket::serde")]
struct Flow {
    state: String,
    nonce: String,
    verifier: String,
    issued: u64,
}

/// Why a sign-in failed; the frontend turns the code into a message.
fn failed(code: &str) -> Redirect {
    Redirect::to(format!("/login?error={code}"))
}

#[get("/login")]
pub async fn login(config: &State<OidcConfig>, cookies: &CookieJar<'_>) -> Redirect {
    let metadata = match config.discover().await {
        Ok(metadata) => metadata,
        Err(e) => {
            eprintln!("sign-in: {e}");
            return failed("unavailable");
        }
    };
    let client = CoreClient::from_provider_metadata(
        metadata,
        config.client_id.clone(),
        Some(config.client_secret.clone()),
    )
    .set_redirect_uri(config.redirect_url.clone());

    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let (url, state, nonce) = client
        .authorize_url(
            CoreAuthenticationFlow::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        )
        .set_pkce_challenge(challenge)
        .url();

    let flow = Flow {
        state: state.secret().clone(),
        nonce: nonce.secret().clone(),
        verifier: verifier.secret().clone(),
        issued: auth::now_secs(),
    };
    let max_age = rocket::time::Duration::seconds(FLOW_MAX_AGE_SECS as i64);
    let cookie = Cookie::build((FLOW_COOKIE, json::to_string(&flow).expect("Flow serializes")))
        .http_only(true)
        // Lax, not Strict: the callback is a navigation coming from authentik.
        .same_site(SameSite::Lax)
        .secure(config.secure_cookie)
        .path(FLOW_PATH)
        .max_age(max_age)
        .expires(rocket::time::OffsetDateTime::now_utc() + max_age);
    cookies.add_private(cookie);

    Redirect::to(url.to_string())
}

#[get("/callback?<code>&<state>&<error>")]
pub async fn callback(
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    config: &State<OidcConfig>,
    cookies: &CookieJar<'_>,
) -> Redirect {
    let flow = cookies
        .get_private(FLOW_COOKIE)
        .and_then(|c| json::from_str::<Flow>(c.value()).ok())
        .filter(|f| auth::now_secs().saturating_sub(f.issued) < FLOW_MAX_AGE_SECS);
    // One attempt per flow, whatever happens next.
    cookies.remove_private(Cookie::build(FLOW_COOKIE).path(FLOW_PATH));

    let flow = match flow {
        Some(flow) if state.as_deref() == Some(flow.state.as_str()) => flow,
        _ => return failed("expired"),
    };
    if let Some(error) = error {
        eprintln!("sign-in: provider returned an error: {error:?}");
        return failed(if error == "access_denied" { "denied" } else { "failed" });
    }
    let Some(code) = code else {
        return failed("failed");
    };

    match verify(config, code, flow).await {
        Ok(()) => {
            auth::start_session(cookies, config.secure_cookie);
            Redirect::to("/bottles")
        }
        Err(e) => {
            eprintln!("sign-in: {e}");
            failed("failed")
        }
    }
}

/// Exchanges the code and validates the ID token (signature, issuer,
/// audience, expiry and nonce).
async fn verify(config: &OidcConfig, code: String, flow: Flow) -> Result<(), String> {
    let client = CoreClient::from_provider_metadata(
        config.discover().await?,
        config.client_id.clone(),
        Some(config.client_secret.clone()),
    )
    .set_redirect_uri(config.redirect_url.clone());

    let tokens = client
        .exchange_code(AuthorizationCode::new(code))
        .map_err(|e| format!("provider has no token endpoint: {}", describe(&e)))?
        .set_pkce_verifier(PkceCodeVerifier::new(flow.verifier))
        .request_async(&config.http)
        .await
        .map_err(|e| format!("code exchange failed: {}", describe(&e)))?;

    let id_token = tokens.id_token().ok_or("provider returned no ID token")?;
    id_token
        .claims(&client.id_token_verifier(), &Nonce::new(flow.nonce))
        .map_err(|e| format!("invalid ID token: {}", describe(&e)))?;
    Ok(())
}
