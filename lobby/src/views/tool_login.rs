//! Lets a tool on the user's computer, such as an app or a script, log in as the user. This is
//! OAuth 2.0's authorization code grant (RFC 6749) as native apps use it (RFC 8252), with PKCE
//! (RFC 7636), so a tool can use any OAuth client library:
//!
//! 1. The tool listens on a loopback address, such as `http://127.0.0.1:<port>/callback`, and
//!    opens `/auth/tool/authorize` in the browser with `response_type=code`, its `client_id`,
//!    that address as `redirect_uri`, a `state`, and a `code_challenge` with
//!    `code_challenge_method=S256`. It can also give the login a `label`, such as "Generator on
//!    laptop", to tell it apart from its logins on other computers. A user who isn't logged in
//!    goes through the Discord login first.
//! 2. The user allows or denies the login, on a page that names it. The lobby sends the browser
//!    back to the `redirect_uri` with a one-time `code`, kept for [`CODE_TTL`], or an `error`.
//! 3. The tool exchanges the code at `POST /auth/tool/token`, with its `client_id`,
//!    `redirect_uri` and `code_verifier`, for an access token.
//!
//! Tools aren't registered: any `client_id` is accepted, but only a `redirect_uri` on a loopback
//! IP, such as `127.0.0.1` or `[::1]` and not `localhost`, so a code only ever goes back to the
//! computer the user is on. The access token (see `db::api_token`) is sent as
//! `Authorization: Bearer` (RFC 6750). It can only read, and stops
//! working once it hasn't been used for 90 days. The tool revokes it at `POST /auth/tool/revoke`
//! (RFC 7009) when the user logs out, and the user can revoke it on `/auth/tokens`.
//! `GET /auth/tool/me` tells a tool who it's logged in as.

use std::io::Cursor;
use std::net::IpAddr;
use std::time::Duration;

use askama::Template;
use askama_web::WebTemplate;
use base64::Engine;
use deadpool_redis::Pool as RedisPool;
use redis::AsyncCommands;
use reqwest::Url;
use rocket::form::Form;
use rocket::http::{ContentType, Status};
use rocket::response::{self, Redirect, Responder};
use rocket::serde::json::Json;
use rocket::{get, post, Request, Response, State};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::config::DiscordConfig;
use crate::error::{for_client, refused, ApiResult, Result};
use crate::session::{is_banned, LoggedInSession, Session};
use crate::{Context, LobbyConfig, TplContext};

/// How long the tool has to exchange a code for a token
const CODE_TTL: Duration = Duration::from_secs(120);
const CODE_KEY_PREFIX: &str = "tool_login_code:";

/// The query of `/auth/tool/authorize`, and the form its page posts. Every field is optional so
/// that a missing one gets an OAuth error rather than Rocket's.
#[derive(rocket::FromForm, Debug, Default, Clone)]
struct AuthorizeParams {
    response_type: Option<String>,
    client_id: Option<String>,
    redirect_uri: Option<String>,
    state: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    label: Option<String>,
    /// From the page: "allow", or anything else to deny
    decision: Option<String>,
}

/// An authorization request that was checked, see [`AuthorizeParams::validate`]
#[derive(Debug, Clone, PartialEq)]
struct AuthorizeRequest {
    client_id: String,
    /// As the tool sent it: the token request has to send the same
    redirect_uri: String,
    state: String,
    code_challenge: String,
    /// How the login is listed on `/auth/tokens`: the tool's `label`, or else its `client_id`
    label: String,
}

/// Why an authorization request was refused
#[derive(Debug, PartialEq)]
enum AuthorizeError {
    /// The client or the redirect URI is missing or wrong, so the error can't go back to the tool
    /// and is shown to the user instead (RFC 6749 section 4.1.2.1)
    ToUser(String),
    /// An error for the tool, sent to its redirect URI
    ToTool {
        redirect_uri: String,
        state: Option<String>,
        error: &'static str,
        description: &'static str,
    },
}

/// A name a tool gave: its `client_id`, or the `label` of its login. Both are held to the
/// label's limit, since a login without a `label` is listed under its `client_id`.
fn is_valid_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.chars().count() <= crate::db::API_TOKEN_MAX_LABEL
        && !name.chars().any(char::is_control)
}

/// A redirect URI on a loopback address, as RFC 8252 section 7.3 has native apps use. Any port is
/// allowed, since the tool picks a free one when it starts listening. Only a loopback IP is,
/// not `localhost`: a name can resolve to an address that isn't the user's computer, and
/// section 8.3 advises against it.
fn loopback_redirect_uri(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    let host = url.host_str()?;
    let loopback = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    let ok = url.scheme() == "http"
        && loopback
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none();
    ok.then_some(url)
}

/// A PKCE code challenge or verifier: 43 to 128 of the characters RFC 7636 section 4.1 allows
fn is_pkce_value(value: &str) -> bool {
    (43..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
}

impl AuthorizeParams {
    fn validate(&self) -> std::result::Result<AuthorizeRequest, AuthorizeError> {
        let client_id = self.client_id.as_deref().unwrap_or_default();
        if !is_valid_name(client_id) {
            return Err(AuthorizeError::ToUser(
                "The tool's login is missing a valid client_id".to_string(),
            ));
        }
        let redirect_uri = self.redirect_uri.as_deref().unwrap_or_default();
        if loopback_redirect_uri(redirect_uri).is_none() {
            return Err(AuthorizeError::ToUser(
                "A tool's login can only send you back to your own computer, at an address such \
                 as http://127.0.0.1:<port>/callback"
                    .to_string(),
            ));
        }

        let to_tool = |error, description| AuthorizeError::ToTool {
            redirect_uri: redirect_uri.to_string(),
            state: self.state.clone(),
            error,
            description,
        };
        if self.response_type.as_deref() != Some("code") {
            return Err(to_tool(
                "unsupported_response_type",
                "Only response_type=code is supported",
            ));
        }
        let state = self.state.as_deref().unwrap_or_default();
        if state.is_empty() || state.len() > 512 || state.chars().any(char::is_control) {
            return Err(to_tool("invalid_request", "A state is required"));
        }
        if self.code_challenge_method.as_deref() != Some("S256") {
            return Err(to_tool(
                "invalid_request",
                "PKCE with code_challenge_method=S256 is required",
            ));
        }
        let code_challenge = self.code_challenge.as_deref().unwrap_or_default();
        if !is_pkce_value(code_challenge) {
            return Err(to_tool("invalid_request", "Invalid code_challenge"));
        }
        let label = match self.label.as_deref().map(str::trim) {
            None | Some("") => client_id.trim(),
            Some(label) if is_valid_name(label) => label,
            Some(_) => return Err(to_tool("invalid_request", "Invalid label")),
        };

        let request = AuthorizeRequest {
            client_id: client_id.to_string(),
            redirect_uri: redirect_uri.to_string(),
            state: state.to_string(),
            code_challenge: code_challenge.to_string(),
            label: label.to_string(),
        };
        let fits = request
            .return_path()
            .is_ok_and(|path| path.len() <= MAX_RETURN_PATH);
        if !fits {
            return Err(to_tool("invalid_request", "The request is too long"));
        }
        Ok(request)
    }
}

/// The longest [`AuthorizeRequest::return_path`]. It is kept in the session cookie while the
/// user logs in, and a browser drops a cookie over about 4 KB without a word, which would send
/// the user back to the login over and over. Encrypted and in base64, this leaves the cookie
/// near 3 KB.
const MAX_RETURN_PATH: usize = 2048;

impl AuthorizeRequest {
    /// Where the user comes back to after logging in, to see this request again
    fn return_path(&self) -> Result<String> {
        with_query("/auth/tool/authorize", &self.as_query())
    }

    /// The query that makes this request again, for coming back after logging in
    fn as_query(&self) -> Vec<(&'static str, &str)> {
        vec![
            ("response_type", "code"),
            ("client_id", &self.client_id),
            ("redirect_uri", &self.redirect_uri),
            ("state", &self.state),
            ("code_challenge", &self.code_challenge),
            ("code_challenge_method", "S256"),
            ("label", &self.label),
        ]
    }
}

impl AuthorizeError {
    fn respond(self) -> Result<Redirect> {
        match self {
            AuthorizeError::ToUser(message) => Err(for_client(message))?,
            AuthorizeError::ToTool {
                redirect_uri,
                state,
                error,
                description,
            } => {
                let mut params = vec![("error", error), ("error_description", description)];
                if let Some(state) = &state {
                    params.push(("state", state));
                }
                Ok(Redirect::to(with_params(&redirect_uri, &params)?))
            }
        }
    }
}

/// `uri` with `params` added to its query
fn with_params(uri: &str, params: &[(&str, &str)]) -> Result<String> {
    let mut url = Url::parse(uri)?;
    url.query_pairs_mut().extend_pairs(params);
    Ok(url.to_string())
}

/// Path and query of `path` on the lobby with `params` added to its query
fn with_query(path: &str, params: &[(&str, &str)]) -> Result<String> {
    let mut url = Url::parse("http://lobby.invalid")?.join(path)?;
    url.query_pairs_mut().extend_pairs(params);
    Ok(format!(
        "{}?{}",
        url.path(),
        url.query().unwrap_or_default()
    ))
}

/// Whether `code_verifier` is the one `code_challenge` was made from, with the S256 method
fn pkce_matches(code_verifier: &str, code_challenge: &str) -> bool {
    if !is_pkce_value(code_verifier) {
        return false;
    }

    let digest = Sha256::digest(code_verifier.as_bytes());
    let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    expected.as_bytes().ct_eq(code_challenge.as_bytes()).into()
}

/// What the lobby keeps between the user allowing a login and the tool asking for its token
#[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
struct StoredCode {
    user_id: i64,
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    label: String,
}

fn code_key(code: &str) -> String {
    let hash = Sha256::digest(code.as_bytes());
    format!(
        "{CODE_KEY_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash)
    )
}

/// Keeps `login` until the tool exchanges it, and returns the one-time code for it
async fn store_code(redis_pool: &RedisPool, login: &StoredCode, ttl: Duration) -> Result<String> {
    let (code, _) = crate::db::generate_api_token()?;
    let code = code
        .strip_prefix(crate::db::API_TOKEN_PREFIX)
        .unwrap_or(&code)
        .to_string();

    let mut redis = redis_pool.get().await?;
    let _: () = redis
        .pset_ex(
            code_key(&code),
            serde_json::to_string(login)?,
            ttl.as_millis().try_into()?,
        )
        .await?;

    Ok(code)
}

/// The login a code stands for, if it hasn't expired. A code can only be taken once.
async fn take_code(redis_pool: &RedisPool, code: &str) -> Result<Option<StoredCode>> {
    let mut redis = redis_pool.get().await?;
    let login: Option<String> = redis.get_del(code_key(code)).await?;
    Ok(login
        .map(|login| serde_json::from_str(&login))
        .transpose()?)
}

#[derive(Template, WebTemplate)]
#[template(path = "auth/tool_confirm.html")]
struct ToolConfirmTpl<'a> {
    base: TplContext<'a>,
    username: String,
    unused_days: i32,
    request: AuthorizeRequest,
}

#[derive(rocket::Responder)]
enum AuthorizePage<'a> {
    Confirm(ToolConfirmTpl<'a>),
    Redirect(Redirect),
}

#[get("/authorize?<params..>")]
#[tracing::instrument(skip_all)]
async fn authorize_page<'a>(
    params: AuthorizeParams,
    session: Session,
    ctx: &'a State<Context>,
    lobby_config: &State<LobbyConfig>,
) -> Result<AuthorizePage<'a>> {
    let request = match params.validate() {
        Ok(request) => request,
        Err(e) => return Ok(AuthorizePage::Redirect(e.respond()?)),
    };

    let user_id = session.user_id.filter(|_| session.is_logged_in);
    let Some(user_id) = user_id.filter(|_| !session.api_token) else {
        let login = with_query("/auth/login", &[("redirect", &request.return_path()?)])?;
        return Ok(AuthorizePage::Redirect(Redirect::to(login)));
    };

    let mut conn = ctx.db_pool.get().await?;
    let username = crate::db::get_username(user_id, &mut conn)
        .await?
        .unwrap_or_else(|| user_id.to_string());

    Ok(AuthorizePage::Confirm(ToolConfirmTpl {
        base: TplContext::from_session(
            "tool-logins",
            session,
            ctx,
            lobby_config,
            Some("Tool login".to_string()),
        )
        .await,
        username,
        unused_days: crate::db::API_TOKEN_UNUSED_DAYS,
        request,
    }))
}

/// The page's form. The session cookie is `SameSite=Lax`, so another site can't post it for the
/// user.
#[post("/authorize", data = "<form>")]
#[tracing::instrument(skip_all)]
async fn authorize_decision(
    form: Form<AuthorizeParams>,
    session: LoggedInSession,
    ctx: &State<Context>,
) -> Result<Redirect> {
    let request = match form.validate() {
        Ok(request) => request,
        Err(e) => return e.respond(),
    };
    let Some(user_id) = session.0.user_id.filter(|_| !session.0.api_token) else {
        Err(anyhow::anyhow!(
            "Only a user logged in through Discord can log a tool in"
        ))?
    };

    if form.decision.as_deref() != Some("allow") {
        return AuthorizeError::ToTool {
            redirect_uri: request.redirect_uri,
            state: Some(request.state),
            error: "access_denied",
            description: "The login was denied",
        }
        .respond();
    }

    let login = StoredCode {
        user_id,
        client_id: request.client_id,
        redirect_uri: request.redirect_uri,
        code_challenge: request.code_challenge,
        label: request.label,
    };
    let code = store_code(&ctx.redis_pool, &login, CODE_TTL).await?;

    Ok(Redirect::to(with_params(
        &login.redirect_uri,
        &[("code", &code), ("state", &request.state)],
    )?))
}

/// A response of the token or revocation endpoint: JSON that is never cached (RFC 6749 section
/// 5.1)
struct OAuthResponse {
    status: Status,
    body: serde_json::Value,
}

impl OAuthResponse {
    /// An error of RFC 6749 section 5.2
    fn error(error: &str, description: &str) -> Self {
        OAuthResponse {
            status: Status::BadRequest,
            body: serde_json::json!({ "error": error, "error_description": description }),
        }
    }
}

impl<'r> Responder<'r, 'static> for OAuthResponse {
    fn respond_to(self, _: &'r Request<'_>) -> response::Result<'static> {
        let body = self.body.to_string();
        Response::build()
            .status(self.status)
            .header(ContentType::JSON)
            .raw_header("Cache-Control", "no-store")
            .raw_header("Pragma", "no-cache")
            .sized_body(body.len(), Cursor::new(body))
            .ok()
    }
}

#[derive(rocket::FromForm)]
struct TokenForm {
    grant_type: Option<String>,
    code: Option<String>,
    redirect_uri: Option<String>,
    client_id: Option<String>,
    code_verifier: Option<String>,
}

/// Whether a token request matches the authorization it exchanges a code for (RFC 6749 section
/// 4.1.3 and RFC 7636 section 4.6)
fn check_token_request(
    login: &StoredCode,
    client_id: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> std::result::Result<(), &'static str> {
    if client_id != login.client_id {
        return Err("This code was given to another client");
    }
    if redirect_uri != login.redirect_uri {
        return Err("The redirect_uri isn't the one the code was sent to");
    }
    if !pkce_matches(code_verifier, &login.code_challenge) {
        return Err("The code_verifier doesn't match the code_challenge");
    }
    Ok(())
}

#[post("/token", data = "<form>")]
#[tracing::instrument(skip_all)]
async fn token(
    form: Form<TokenForm>,
    ctx: &State<Context>,
    discord_config: &State<DiscordConfig>,
) -> ApiResult<OAuthResponse> {
    if form.grant_type.as_deref() != Some("authorization_code") {
        return Ok(OAuthResponse::error(
            "unsupported_grant_type",
            "Only grant_type=authorization_code is supported",
        ));
    }
    let (Some(code), Some(redirect_uri), Some(client_id), Some(code_verifier)) = (
        &form.code,
        &form.redirect_uri,
        &form.client_id,
        &form.code_verifier,
    ) else {
        return Ok(OAuthResponse::error(
            "invalid_request",
            "code, redirect_uri, client_id and code_verifier are required",
        ));
    };

    // Taken before anything is checked, so that a code can't be guessed at
    let Some(login) = take_code(&ctx.redis_pool, code).await? else {
        return Ok(OAuthResponse::error(
            "invalid_grant",
            "This login has expired or was already used: log in again",
        ));
    };
    if let Err(reason) = check_token_request(&login, client_id, redirect_uri, code_verifier) {
        return Ok(OAuthResponse::error("invalid_grant", reason));
    }
    if is_banned(login.user_id, discord_config) {
        return Ok(OAuthResponse::error(
            "invalid_grant",
            "You are not welcome here",
        ));
    }

    let mut conn = ctx.db_pool.get().await?;
    let token = crate::db::create_api_token(login.user_id, &login.label, &mut conn).await?;

    Ok(OAuthResponse {
        status: Status::Ok,
        body: serde_json::json!({ "access_token": token, "token_type": "Bearer" }),
    })
}

#[derive(rocket::FromForm)]
struct RevokeForm {
    token: Option<String>,
}

/// Revokes a token, for a tool logging out (RFC 7009). A token that doesn't work anyway is no
/// error, see its section 2.2.
#[post("/revoke", data = "<form>")]
#[tracing::instrument(skip_all)]
async fn revoke(form: Form<RevokeForm>, ctx: &State<Context>) -> ApiResult<OAuthResponse> {
    let Some(token) = &form.token else {
        return Ok(OAuthResponse::error("invalid_request", "token is required"));
    };

    let mut conn = ctx.db_pool.get().await?;
    crate::db::revoke_api_token_by_value(token, &mut conn).await?;

    Ok(OAuthResponse {
        status: Status::Ok,
        body: serde_json::json!({}),
    })
}

#[derive(serde::Serialize)]
struct MeResponse {
    username: String,
}

/// Who the request's login is, for a tool to check its token still works
#[get("/me")]
#[tracing::instrument(skip_all)]
async fn me(session: LoggedInSession, ctx: &State<Context>) -> Result<Json<MeResponse>> {
    let Some(user_id) = session.0.user_id else {
        Err(refused("Not logged in as a Discord user"))?
    };

    let mut conn = ctx.db_pool.get().await?;
    let username = crate::db::get_username(user_id, &mut conn)
        .await?
        .unwrap_or_else(|| user_id.to_string());

    Ok(Json(MeResponse { username }))
}

pub fn routes() -> Vec<rocket::Route> {
    rocket::routes![authorize_page, authorize_decision, token, revoke, me]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::API_TOKEN_MAX_LABEL;
    use crate::test_utils::{redis_pool, start_valkey};

    const STATE: &str = "abcDEF0123456789_-xyz";
    const REDIRECT_URI: &str = "http://127.0.0.1:49152/callback";
    // The example of RFC 7636's appendix B
    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

    fn params() -> AuthorizeParams {
        AuthorizeParams {
            response_type: Some("code".into()),
            client_id: Some("generator".into()),
            redirect_uri: Some(REDIRECT_URI.into()),
            state: Some(STATE.into()),
            code_challenge: Some(CHALLENGE.into()),
            code_challenge_method: Some("S256".into()),
            label: Some("Generator on my-laptop".into()),
            decision: None,
        }
    }

    fn with(change: impl FnOnce(&mut AuthorizeParams)) -> AuthorizeParams {
        let mut params = params();
        change(&mut params);
        params
    }

    fn to_tool(error: &str) -> impl Fn(AuthorizeParams) -> bool + '_ {
        move |p| matches!(p.validate(), Err(AuthorizeError::ToTool { error: e, .. }) if e == error)
    }

    fn to_user(p: AuthorizeParams) -> bool {
        matches!(p.validate(), Err(AuthorizeError::ToUser(_)))
    }

    #[test]
    fn test_a_valid_request() {
        assert_eq!(
            params().validate(),
            Ok(AuthorizeRequest {
                client_id: "generator".into(),
                redirect_uri: REDIRECT_URI.into(),
                state: STATE.into(),
                code_challenge: CHALLENGE.into(),
                label: "Generator on my-laptop".into(),
            })
        );
        assert_eq!(
            with(|p| p.label = None).validate().unwrap().label,
            "generator"
        );
        assert_eq!(
            with(|p| p.label = Some("  ".into()))
                .validate()
                .unwrap()
                .label,
            "generator"
        );
        // The limit counts characters, not bytes
        assert!(with(|p| p.label = Some("é".repeat(API_TOKEN_MAX_LABEL)))
            .validate()
            .is_ok());
    }

    #[test]
    fn test_redirect_uris_are_loopback_only() {
        for ok in [
            "http://127.0.0.1:49152/callback",
            "http://127.0.0.1/",
            "http://127.0.0.2:5000/x?keep=1",
            "http://[::1]:49152/callback",
        ] {
            assert!(
                with(|p| p.redirect_uri = Some(ok.into()))
                    .validate()
                    .is_ok(),
                "{ok}"
            );
        }
        for bad in [
            "https://127.0.0.1:49152/callback",
            "http://example.com/callback",
            "http://127.0.0.1.example.com/callback",
            "http://localhost:49152/callback",
            "http://LOCALHOST:49152/callback",
            "http://localhost.example.com/callback",
            "http://user@127.0.0.1:49152/callback",
            "http://127.0.0.1:49152/callback#fragment",
            "http://10.0.0.1/callback",
            "/callback",
            "",
        ] {
            assert!(
                to_user(with(|p| p.redirect_uri = Some(bad.into()))),
                "{bad}"
            );
        }
        assert!(to_user(with(|p| p.redirect_uri = None)));
    }

    #[test]
    fn test_a_bad_client_is_told_to_the_user() {
        assert!(to_user(with(|p| p.client_id = None)));
        assert!(to_user(with(|p| p.client_id = Some("".into()))));
        assert!(to_user(with(
            |p| p.client_id = Some("a".repeat(API_TOKEN_MAX_LABEL + 1))
        )));
        assert!(to_user(with(|p| p.client_id = Some("gen\nerator".into()))));
    }

    #[test]
    fn test_other_errors_go_back_to_the_tool() {
        assert!(to_tool("unsupported_response_type")(with(|p| p
            .response_type =
            Some("token".into()))));
        assert!(to_tool("unsupported_response_type")(with(|p| p
            .response_type =
            None)));
        assert!(to_tool("invalid_request")(with(|p| p.state = None)));
        assert!(to_tool("invalid_request")(with(|p| p
            .code_challenge_method =
            None)));
        assert!(to_tool("invalid_request")(with(|p| p
            .code_challenge_method =
            Some("plain".into()))));
        assert!(to_tool("invalid_request")(
            with(|p| p.code_challenge = None)
        ));
        assert!(to_tool("invalid_request")(with(
            |p| p.code_challenge = Some(CHALLENGE[1..].into())
        )));
        assert!(to_tool("invalid_request")(with(
            |p| p.code_challenge = Some(format!("{CHALLENGE}="))
        )));
        assert!(to_tool("invalid_request")(with(
            |p| p.label = Some("a".repeat(API_TOKEN_MAX_LABEL + 1))
        )));
        assert!(to_tool("invalid_request")(with(
            |p| p.label = Some("Gen\non laptop".into())
        )));
    }

    #[test]
    fn test_errors_and_codes_keep_the_redirect_uris_query() {
        let url = with_params(
            "http://127.0.0.1:5000/cb?keep=1",
            &[("code", "abc"), ("state", STATE)],
        )
        .unwrap();
        assert_eq!(
            url,
            format!("http://127.0.0.1:5000/cb?keep=1&code=abc&state={STATE}")
        );

        let url = with_params(
            REDIRECT_URI,
            &[
                ("error", "access_denied"),
                ("error_description", "The login was denied"),
            ],
        )
        .unwrap();
        assert_eq!(
            url,
            format!("{REDIRECT_URI}?error=access_denied&error_description=The+login+was+denied")
        );
    }

    #[test]
    fn test_login_redirect_comes_back() {
        let request = params().validate().unwrap();
        let back_here = request.return_path().unwrap();
        let login = with_query("/auth/login", &[("redirect", &back_here)]).unwrap();
        assert!(login.starts_with("/auth/login?redirect=%2Fauth%2Ftool%2Fauthorize%3F"));

        let url = Url::parse(&format!("http://lobby.invalid{login}")).unwrap();
        let redirect = url.query_pairs().next().unwrap().1.into_owned();
        assert_eq!(redirect, back_here);

        let back = Url::parse(&format!("http://lobby.invalid{back_here}")).unwrap();
        let again: AuthorizeParams = AuthorizeParams {
            response_type: query_value(&back, "response_type"),
            client_id: query_value(&back, "client_id"),
            redirect_uri: query_value(&back, "redirect_uri"),
            state: query_value(&back, "state"),
            code_challenge: query_value(&back, "code_challenge"),
            code_challenge_method: query_value(&back, "code_challenge_method"),
            label: query_value(&back, "label"),
            decision: None,
        };
        assert_eq!(again.validate(), Ok(request));
    }

    #[test]
    fn test_a_request_too_long_to_come_back_to_is_refused() {
        // Each field within its own limit, but too long together once percent-encoded
        let long = with(|p| {
            p.redirect_uri = Some(format!("{REDIRECT_URI}?{}", "é".repeat(300)));
            p.state = Some("ü".repeat(250));
            p.label = Some("あ".repeat(API_TOKEN_MAX_LABEL));
        });
        assert!(to_tool("invalid_request")(long));

        // The longest ASCII values each field allows still fit
        let longest_ascii = with(|p| {
            p.client_id = Some("c".repeat(API_TOKEN_MAX_LABEL));
            p.redirect_uri = Some(format!("{REDIRECT_URI}?{}", "q".repeat(400)));
            p.state = Some("s".repeat(512));
            p.code_challenge = Some("x".repeat(128));
            p.label = Some("l".repeat(API_TOKEN_MAX_LABEL));
        });
        let request = longest_ascii.validate().unwrap();
        assert!(request.return_path().unwrap().len() <= MAX_RETURN_PATH);
    }

    fn query_value(url: &Url, key: &str) -> Option<String> {
        url.query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
    }

    #[test]
    fn test_pkce() {
        assert!(pkce_matches(VERIFIER, CHALLENGE));

        assert!(!pkce_matches(&VERIFIER[1..], CHALLENGE));
        assert!(!pkce_matches(&VERIFIER.replace('d', "e"), CHALLENGE));
        assert!(!pkce_matches(VERIFIER, &CHALLENGE[1..]));
        assert!(!pkce_matches(VERIFIER, ""));
        assert!(!pkce_matches("", ""));

        let challenge_of = |verifier: &str| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(Sha256::digest(verifier.as_bytes()))
        };
        // A verifier that is too short or long, or has other characters, is refused outright
        let short = "a".repeat(42);
        assert!(!pkce_matches(&short, &challenge_of(&short)));
        let spaced = format!("{VERIFIER} ");
        assert!(!pkce_matches(&spaced, &challenge_of(&spaced)));
        let long = "a".repeat(129);
        assert!(!pkce_matches(&long, &challenge_of(&long)));
        let longest = "a~._-".repeat(25) + "abc";
        assert!(pkce_matches(&longest, &challenge_of(&longest)));
    }

    fn stored() -> StoredCode {
        StoredCode {
            user_id: 1234,
            client_id: "generator".into(),
            redirect_uri: REDIRECT_URI.into(),
            code_challenge: CHALLENGE.into(),
            label: "Generator on my-laptop".into(),
        }
    }

    #[test]
    fn test_check_token_request() {
        let login = stored();
        assert!(check_token_request(&login, "generator", REDIRECT_URI, VERIFIER).is_ok());

        assert!(check_token_request(&login, "other", REDIRECT_URI, VERIFIER).is_err());
        assert!(
            check_token_request(&login, "generator", "http://127.0.0.1:1/x", VERIFIER).is_err()
        );
        // The redirect URI has to be the same as sent, not just equivalent
        assert!(check_token_request(
            &login,
            "generator",
            "http://127.0.0.1:49152/callback/",
            VERIFIER
        )
        .is_err());
        assert!(check_token_request(
            &login,
            "generator",
            REDIRECT_URI,
            &VERIFIER.replace('d', "e")
        )
        .is_err());
    }

    // These need a `valkey-server` binary in the PATH
    #[rocket::async_test]
    async fn test_a_code_can_only_be_taken_once() {
        let valkey = start_valkey();
        let pool = redis_pool(&valkey);

        let code = store_code(&pool, &stored(), CODE_TTL).await.unwrap();
        assert_eq!(code.len(), 43);

        assert!(take_code(&pool, "not-the-code").await.unwrap().is_none());
        assert_eq!(take_code(&pool, &code).await.unwrap(), Some(stored()));
        assert!(take_code(&pool, &code).await.unwrap().is_none());
    }

    #[rocket::async_test]
    async fn test_a_code_expires() {
        let valkey = start_valkey();
        let pool = redis_pool(&valkey);

        let code = store_code(&pool, &stored(), Duration::from_millis(50))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(take_code(&pool, &code).await.unwrap().is_none());
    }

    #[rocket::async_test]
    async fn test_only_a_hash_of_the_code_is_kept() {
        let valkey = start_valkey();
        let pool = redis_pool(&valkey);

        let code = store_code(&pool, &stored(), CODE_TTL).await.unwrap();
        let mut redis = pool.get().await.unwrap();
        let keys: Vec<String> = redis.keys("*").await.unwrap();
        assert_eq!(keys, vec![code_key(&code)]);
        assert!(!keys[0].contains(&code));
    }
}
