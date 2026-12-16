use crate::config::DiscordConfig;
use crate::error::Result;
use crate::Context;
use anyhow::anyhow;
use base64::Engine;
use redis::AsyncCommands;
use rocket::http::{Cookie, CookieJar, Method, SameSite, Status};
use rocket::request::{FromRequest, Outcome};
use rocket::time::ext::NumericalDuration;
use rocket::time::OffsetDateTime;
use rocket::Request;
use uuid::Uuid;

#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct Session {
    pub is_admin: bool,
    pub is_logged_in: bool,
    pub user_id: Option<i64>,
    pub redirect_on_login: Option<String>,
    pub uuid: uuid::Uuid,
    /// Logged in with a tool's token rather than the browser's cookie. Such a
    /// session can only read, and is never saved as a cookie.
    #[serde(skip)]
    pub api_token: bool,
}

#[derive(serde::Deserialize, Default, Debug)]
pub struct SessionRecovery {
    pub is_admin: bool,
    pub is_logged_in: bool,
    pub user_id: Option<i64>,
}

impl From<SessionRecovery> for Session {
    fn from(val: SessionRecovery) -> Self {
        Session {
            is_admin: val.is_admin,
            is_logged_in: val.is_logged_in,
            user_id: val.user_id,
            redirect_on_login: None,
            uuid: uuid::Uuid::new_v4(),
            api_token: false,
        }
    }
}

pub struct LoggedInSession(pub Session);
pub struct AdminSession(());
pub struct AdminToken(pub String);

impl LoggedInSession {
    pub fn user_id(&self) -> i64 {
        // Since we're taking from a logged in session, user_id can't be None here.
        self.0.user_id.unwrap()
    }

    pub fn is_admin(&self) -> bool {
        self.0.is_admin
    }
}

fn decode_basic_auth(value: &str) -> Option<(String, String)> {
    if !value.starts_with("Basic ") {
        return None;
    }
    let bytes = &value.as_bytes()["Basic ".len()..].trim_ascii_start();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(bytes)
        .ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    decoded
        .split_once(":")
        .map(|(u, p)| (u.to_string(), p.to_string()))
}

impl Session {
    #[tracing::instrument("parse_session", skip_all)]
    pub fn from_request_sync(request: &Request) -> Self {
        let session = Self::_from_request_sync(request);

        if let Some(user_id) = session.user_id {
            let discord_config = request.rocket().state::<DiscordConfig>().unwrap();
            if is_banned(user_id, discord_config) {
                log::warn!("Detected banned user");
                let cookies = request.cookies();

                // Log them out by resetting their session
                let default_session = Session {
                    is_admin: false,
                    is_logged_in: false,
                    uuid: Uuid::new_v4(),
                    user_id: None,
                    redirect_on_login: Some("/".to_string()),
                    api_token: false,
                };
                default_session.save(cookies).unwrap();

                let ctx = request.rocket().state::<Context>().unwrap();
                tokio::task::block_in_place(|| {
                    let future = default_session.push_error("You are not welcome here", ctx);
                    let _ = tokio::runtime::Runtime::new().unwrap().block_on(future);
                });

                return default_session;
            }
        }

        session
    }

    fn _from_request_sync(request: &Request) -> Self {
        let admin_token = request.rocket().state::<AdminToken>();
        let admin_token = admin_token.map(|t| t.0.as_str());

        let authorization = request.headers().get_one("Authorization");
        if let Some(authorization) = authorization {
            let creds = decode_basic_auth(authorization);
            if let Some((username, password)) = creds {
                if username == "admin" && Some(password.as_str()) == admin_token {
                    tracing::info!("Admin logged with authorization header");
                    return Session {
                        is_admin: true,
                        is_logged_in: true,
                        uuid: Uuid::new_v4(),
                        user_id: None,
                        redirect_on_login: None,
                        api_token: false,
                    };
                }
            }
        }

        let x_api_key = request.headers().get_one("X-Api-Key");
        if x_api_key == admin_token {
            tracing::info!("Admin logged with API key");
            return Session {
                is_admin: true,
                is_logged_in: true,
                uuid: Uuid::new_v4(),
                user_id: None,
                redirect_on_login: None,
                api_token: false,
            };
        }

        let cookies = request.cookies();
        if let Some(session_str) = cookies.get_private("session") {
            let session = serde_json::from_str::<Session>(session_str.value());
            if let Ok(mut session) = session {
                session.is_admin = is_admin(session.user_id, request);
                tracing::event!(
                    tracing::Level::INFO,
                    message = "Session already established",
                    session = session.user_id.map(|id| id.to_string())
                );
                return session;
            }
            let session_recovery = serde_json::from_str::<SessionRecovery>(session_str.value());
            if let Ok(session_recovery) = session_recovery {
                let mut session: Session = session_recovery.into();
                session.is_admin = is_admin(session.user_id, request);
                tracing::event!(
                    tracing::Level::INFO,
                    message = "Session recovered",
                    session = session.user_id.map(|id| id.to_string())
                );
                session.save(cookies).unwrap();
                return session;
            }
        }

        let new_session = Session {
            is_admin: false,
            is_logged_in: false,
            uuid: Uuid::new_v4(),
            user_id: None,
            redirect_on_login: None,
            api_token: false,
        };
        new_session.save(cookies).unwrap();

        new_session
    }

    pub fn save(&self, cookies: &CookieJar) -> Result<()> {
        if self.api_token {
            // A token must never turn into a browser session, which can do more than read
            return Ok(());
        }
        let serialized = serde_json::to_string(&self).unwrap();

        let cookie = Cookie::build(("session", serialized))
            .expires(OffsetDateTime::now_utc() + 31.days())
            .same_site(SameSite::Lax)
            .build();

        cookies.add_private(cookie);

        Ok(())
    }

    pub async fn push_warning(&self, warning: &str, ctx: &Context) -> Result<()> {
        let mut redis = ctx.redis_pool.get().await?;
        let key = format!("warnings:{}", self.uuid);

        redis.lpush::<_, _, ()>(&key, warning).await?;
        redis.expire::<_, ()>(key, 3600).await?;

        Ok(())
    }

    pub async fn push_error(&self, error: &str, ctx: &Context) -> Result<()> {
        let mut redis = ctx.redis_pool.get().await?;
        let key = format!("errors:{}", self.uuid);

        redis.rpush::<_, _, ()>(&key, error).await?;
        redis.expire::<_, ()>(key, 3600).await?;
        Ok(())
    }

    pub async fn retrieve_warnings(&self, ctx: &Context) -> Result<Vec<String>> {
        let mut redis = ctx.redis_pool.get().await?;
        let key = format!("warnings:{}", self.uuid);

        Ok(redis::pipe()
            .lrange(&key, 0, -1)
            .del(&key)
            .ignore()
            .query_async::<(Vec<String>,)>(&mut redis)
            .await?
            .0)
    }

    pub async fn retrieve_errors(&self, ctx: &Context) -> Result<Vec<String>> {
        let mut redis = ctx.redis_pool.get().await?;
        let key = format!("errors:{}", self.uuid);

        Ok(redis::pipe()
            .lrange(&key, 0, -1)
            .del(&key)
            .ignore()
            .query_async::<(Vec<String>,)>(&mut redis)
            .await?
            .0)
    }
}

/// The token a tool sent, as `Authorization: Bearer <token>` (RFC 6750 section 2.1, where the
/// scheme's case doesn't matter)
pub fn api_token_of<'r>(request: &'r Request<'_>) -> Option<&'r str> {
    let (scheme, token) = request
        .headers()
        .get_one("Authorization")?
        .split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
}

/// Whether the request comes from a tool logged in with a token. Such requests get
/// plain errors with a status, rather than a redirect and a message for the browser to show.
pub fn is_api_token_request(request: &Request<'_>) -> bool {
    api_token_of(request).is_some()
}

impl Session {
    /// The request's session: from its token if a tool sent one, otherwise from
    /// its cookie. The token is only looked up once per request.
    ///
    /// `None` when the token couldn't be looked up, such as while the database is down. That
    /// says nothing about whether the token works, so it must not be answered as a login that
    /// has expired: the tool would throw away a token that is still good.
    pub async fn from_request_async(request: &Request<'_>) -> Option<Session> {
        let Some(token) = api_token_of(request) else {
            return Some(Session::from_request_sync(request));
        };

        request
            .local_cache_async(async { Session::from_api_token(token, request).await })
            .await
            .clone()
    }

    async fn from_api_token(token: &str, request: &Request<'_>) -> Option<Session> {
        let ctx = request.rocket().state::<Context>().unwrap();
        let user_id = match ctx.db_pool.get().await {
            Ok(mut conn) => crate::db::use_api_token(token, &mut conn).await,
            Err(e) => Err(e.into()),
        };
        let user_id = match user_id {
            Ok(user_id) => user_id,
            Err(e) => {
                tracing::error!(error = %e.0, "Couldn't check an API token");
                return None;
            }
        };

        let config = request.rocket().state::<DiscordConfig>().unwrap();
        let user_id = user_id.filter(|&id| !is_banned(id, config));
        Some(Session {
            is_admin: is_admin(user_id, request),
            is_logged_in: user_id.is_some(),
            user_id,
            redirect_on_login: None,
            uuid: Uuid::new_v4(),
            api_token: true,
        })
    }

    /// Why a tool's token can't make this request, if it can't. A token that doesn't work is
    /// refused on every route that takes a [`Session`], [`LoggedInSession`] or
    /// [`AdminSession`], even one open to anyone: answered as a visitor instead, the tool would
    /// never learn it has to log in again. A route that takes none of them doesn't look at the
    /// token, and answers the request as it would a visitor's. It is checked before the method,
    /// so that the tool is told to log in again rather than that it can only read.
    fn token_refusal<T>(&self, method: Method) -> Option<Outcome<T, crate::error::Error>> {
        if !self.api_token {
            return None;
        }
        if !self.is_logged_in {
            return Some(token_not_working_error());
        }
        if !matches!(method, Method::Get | Method::Head) {
            return Some(read_only_token_error());
        }
        None
    }
}

/// The 401 catcher tells the tool that its login expired or was revoked
fn token_not_working_error<T>() -> Outcome<T, crate::error::Error> {
    Outcome::Error((
        Status::Unauthorized,
        anyhow!("The tool's login has expired or was revoked").into(),
    ))
}

fn read_only_token_error<T>() -> Outcome<T, crate::error::Error> {
    Outcome::Error((
        Status::Forbidden,
        anyhow!("A tool's login can only read").into(),
    ))
}

/// What a tool is told when its token couldn't be looked up
pub const TOKEN_LOOKUP_FAILED: &str = "The lobby couldn't check your login right now: try again";

fn token_lookup_failed<T>() -> Outcome<T, crate::error::Error> {
    Outcome::Error((
        Status::ServiceUnavailable,
        anyhow!(TOKEN_LOOKUP_FAILED).into(),
    ))
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for Session {
    type Error = crate::error::Error;

    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        let Some(new_session) = Session::from_request_async(request).await else {
            return token_lookup_failed();
        };
        if let Some(refusal) = new_session.token_refusal(request.method()) {
            return refusal;
        }
        Outcome::Success(new_session)
    }
}

/// Marks a GET route that changes something, such as a delete link, and refuses it to a tool's
/// token, which can only read. The session guards already refuse a token every method but GET
/// and HEAD, so only the GET routes that write need this. Add it to any new one.
pub struct ChangesData(());

#[rocket::async_trait]
impl<'r> FromRequest<'r> for ChangesData {
    type Error = crate::error::Error;

    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        match Session::from_request_async(request).await {
            None => token_lookup_failed(),
            // A token that doesn't work is let through, for the session guard to tell the
            // tool to log in again rather than that it can only read
            Some(session) if session.api_token && session.is_logged_in => read_only_token_error(),
            Some(_) => Outcome::Success(ChangesData(())),
        }
    }
}

/// Whether a user is an admin, from the config as it is now rather than as it was when they
/// logged in: removing someone from `admins` takes effect on their next request.
fn is_admin(user_id: Option<i64>, request: &Request) -> bool {
    let config = request.rocket().state::<DiscordConfig>().unwrap();
    user_id.is_some_and(|id| config.admins.contains(&id))
}

pub fn is_banned(user_id: i64, config: &DiscordConfig) -> bool {
    config.banned_users.contains(&user_id)
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for LoggedInSession {
    type Error = crate::error::Error;

    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        let Some(new_session) = Session::from_request_async(request).await else {
            return token_lookup_failed();
        };
        if let Some(refusal) = new_session.token_refusal(request.method()) {
            return refusal;
        }

        if new_session.is_admin {
            return Outcome::Success(LoggedInSession(new_session));
        }

        match new_session.user_id {
            Some(_) => Outcome::Success(LoggedInSession(new_session)),
            None => Outcome::Error((Status::new(401), anyhow!("Not logged in").into())),
        }
    }
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for AdminSession {
    type Error = crate::error::Error;

    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        let session = Session::from_request(request).await;
        let session = match session {
            Outcome::Success(session) => session,
            Outcome::Error((status @ (Status::Forbidden | Status::ServiceUnavailable), e)) => {
                return Outcome::Error((status, e))
            }
            _ => {
                return Outcome::Error((
                    Status::Unauthorized,
                    crate::error::Error(anyhow!("You need to be admin")),
                ))
            }
        };

        if session.is_admin {
            return Outcome::Success(AdminSession(()));
        }

        Outcome::Error((
            Status::Unauthorized,
            crate::error::Error(anyhow!("You need to be admin")),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(api_token: bool, user_id: Option<i64>) -> Session {
        Session {
            is_admin: false,
            is_logged_in: user_id.is_some(),
            user_id,
            redirect_on_login: None,
            uuid: Uuid::new_v4(),
            api_token,
        }
    }

    fn refusal(session: &Session, method: Method) -> Option<Status> {
        match session.token_refusal::<()>(method)? {
            Outcome::Error((status, _)) => Some(status),
            _ => panic!("A refusal must be an error"),
        }
    }

    #[test]
    fn a_working_token_can_only_read() {
        let session = session(true, Some(1));
        assert_eq!(refusal(&session, Method::Get), None);
        assert_eq!(refusal(&session, Method::Head), None);
        assert_eq!(refusal(&session, Method::Post), Some(Status::Forbidden));
    }

    #[test]
    fn a_token_that_doesnt_work_is_told_to_log_in_again() {
        let session = session(true, None);
        assert_eq!(refusal(&session, Method::Get), Some(Status::Unauthorized));
        assert_eq!(refusal(&session, Method::Post), Some(Status::Unauthorized));
    }

    #[test]
    fn a_browser_is_never_refused_here() {
        for user_id in [None, Some(1)] {
            let session = session(false, user_id);
            assert_eq!(refusal(&session, Method::Get), None);
            assert_eq!(refusal(&session, Method::Post), None);
        }
    }
}
