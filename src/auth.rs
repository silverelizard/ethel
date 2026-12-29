//! Session handling. Signing in happens through authentik (see [`crate::oidc`]).
//!
//! A successful sign-in sets a Rocket private cookie (encrypted +
//! authenticated with `secret_key`). Every write handler takes an
//! [`Authenticated`] guard, which rejects requests without a valid, unexpired
//! session cookie with a 401.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rocket::http::{Cookie, CookieJar, SameSite, Status};
use rocket::request::{FromRequest, Outcome, Request};
use rocket::serde::json::Json;

use crate::{ApiError, SameOrigin};

pub const SESSION_COOKIE: &str = "ethel_sso_session";
/// Short, because removing someone's access in authentik doesn't end a
/// session they already have.
pub const SESSION_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

pub(crate) fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Sets the session cookie. Only call this once the user's identity is verified.
pub fn start_session(cookies: &CookieJar<'_>, secure: bool) {
    // Set both: Rocket otherwise adds a default 1-week `Expires` to private cookies.
    let max_age = rocket::time::Duration::seconds(SESSION_MAX_AGE.as_secs() as i64);
    let cookie = Cookie::build((SESSION_COOKIE, now_secs().to_string()))
        .http_only(true)
        .same_site(SameSite::Strict)
        .secure(secure)
        .path("/")
        .max_age(max_age)
        .expires(rocket::time::OffsetDateTime::now_utc() + max_age);
    cookies.add_private(cookie);
}

/// Request guard: succeeds only with a valid, unexpired session cookie.
/// Put it before `Db` in handler arguments so unauthenticated requests are
/// rejected without taking a database connection.
pub struct Authenticated;

#[rocket::async_trait]
impl<'r> FromRequest<'r> for Authenticated {
    type Error = ();

    async fn from_request(req: &'r Request<'_>) -> Outcome<Self, ()> {
        let issued = req
            .cookies()
            .get_private(SESSION_COOKIE)
            .and_then(|c| c.value().parse::<u64>().ok());
        match issued {
            Some(t) if now_secs().saturating_sub(t) < SESSION_MAX_AGE.as_secs() => {
                Outcome::Success(Authenticated)
            }
            _ => Outcome::Error((Status::Unauthorized, ())),
        }
    }
}

/// Ends the Ethel session. The authentik session is left alone.
#[post("/logout")]
pub fn logout(_csrf: SameOrigin, cookies: &CookieJar<'_>) -> Status {
    cookies.remove_private(Cookie::build(SESSION_COOKIE).path("/"));
    Status::NoContent
}

/// Lets the frontend check whether it has a valid session.
#[get("/me")]
pub fn me(_auth: Authenticated) -> Status {
    Status::NoContent
}

#[catch(401)]
pub fn unauthorized() -> Json<ApiError> {
    Json(ApiError { details: "Unauthorized".into() })
}

#[catch(403)]
pub fn forbidden() -> Json<ApiError> {
    Json(ApiError { details: "Forbidden".into() })
}
