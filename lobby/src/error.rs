use std::io::Cursor;
use std::sync::OnceLock;

use rocket::http::Status;
use rocket::request::{FromRequest, Outcome};
use rocket::response::{self, Responder};
use rocket::{Request, Response};

use crate::session::{is_api_token_request, Session};
use crate::Context;

pub type Result<T> = std::result::Result<T, Error>;
pub type ApiResult<T> = std::result::Result<T, ApiError>;

#[derive(Debug)]
pub struct Error(pub anyhow::Error);

#[derive(Debug)]
pub struct ApiError {
    pub error: anyhow::Error,
    pub status: Status,
}

impl<E> From<E> for Error
where
    E: Into<anyhow::Error>,
{
    fn from(error: E) -> Self {
        Error(error.into())
    }
}

impl ApiError {
    /// An error that reached the client through `?`, without a status from the route: a 404
    /// for something that isn't there, so the client doesn't retry it, and a 500 otherwise
    fn without_status(error: anyhow::Error) -> Self {
        let status = match cause_of(&error) {
            Cause::NotFound => Status::NotFound,
            Cause::Request | Cause::Internal => Status::InternalServerError,
        };
        Self { error, status }
    }
}

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        Self::without_status(error.0)
    }
}

impl<E> From<E> for ApiError
where
    E: Into<anyhow::Error>,
{
    fn from(error: E) -> Self {
        Self::without_status(error.into())
    }
}

pub trait WithStatus<T> {
    fn status(self, status: Status) -> ApiResult<T>;
}

impl<T> WithStatus<T> for Result<T> {
    fn status(self, status: Status) -> ApiResult<T> {
        self.map_err(|error| ApiError {
            error: error.0,
            status,
        })
    }
}

pub trait WithContext<T> {
    fn context(self, context: &'static str) -> Self;
}

impl<T> WithContext<T> for Result<T> {
    fn context(self, context: &'static str) -> Self {
        Ok(anyhow::Context::context(self.map_err(|s| s.0), context)?)
    }
}

impl<T> WithContext<T> for ApiResult<T> {
    fn context(self, context: &'static str) -> Self {
        Ok(anyhow::Context::context(
            self.map_err(|s| s.error),
            context,
        )?)
    }
}

#[derive(Debug)]
pub struct RedirectTo(pub OnceLock<String>);

impl RedirectTo {
    pub fn set(&self, value: &str) {
        let _ = self.0.set(value.to_string());
    }
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for &'r RedirectTo {
    type Error = crate::error::Error;

    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        Outcome::Success(request.local_cache(|| RedirectTo(OnceLock::new())))
    }
}

/// What a client is told when the lobby itself failed. The details are only logged.
const INTERNAL_ERROR_MESSAGE: &str = "The lobby ran into a problem: try again later";

/// A message for whoever sent the request, such as why it was refused. Build one with
/// [`for_client`]. Which messages need it depends on how the route answers:
///
/// - A route that returns [`Error`] shows a browser every message, on the page it redirects
///   to. A tool is only shown these, or one about a record or file that isn't there: anything
///   else is answered as a failure of the lobby, and only logged. A tool can only send GET
///   requests, so on these routes only the messages of the GET routes need it.
/// - A route that returns [`ApiError`] shows any message sent with a status below 500, to
///   whoever asked. With a 5xx, whether the route set it or `?` did, only these and a message
///   about something that isn't there are shown, to browsers as much as tools. On these
///   routes, a message meant for the user and sent with a 5xx needs it, whatever the method.
#[derive(Debug)]
pub struct ForClient(String);

impl std::fmt::Display for ForClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ForClient {}

/// An error with a message for whoever sent the request, see [`ForClient`]
pub fn for_client(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(ForClient(message.into()))
}

/// Where an error comes from, told by the types in its chain of causes
#[derive(Debug, PartialEq)]
enum Cause {
    /// A message for whoever sent the request, see [`ForClient`]
    Request,
    /// A record the database doesn't have, or a file that isn't there
    NotFound,
    /// Anything else: a failure of the lobby or of what it runs on, such as the database. The
    /// client should try again later rather than change its request, and isn't shown the
    /// details.
    Internal,
}

fn cause_of(error: &anyhow::Error) -> Cause {
    for cause in error.chain() {
        if let Some(error) = cause.downcast_ref::<diesel::result::Error>() {
            if matches!(error, diesel::result::Error::NotFound) {
                return Cause::NotFound;
            }
            return Cause::Internal;
        }
        if let Some(error) = cause.downcast_ref::<std::io::Error>() {
            if error.kind() == std::io::ErrorKind::NotFound {
                return Cause::NotFound;
            }
            return Cause::Internal;
        }
        if cause.is::<ForClient>() {
            return Cause::Request;
        }
    }
    Cause::Internal
}

impl Error {
    /// The status and message a tool gets for this error, see [`Cause`]
    fn for_tool(&self) -> (Status, String) {
        match cause_of(&self.0) {
            Cause::Request => (Status::BadRequest, self.0.to_string()),
            Cause::NotFound => (Status::NotFound, self.0.to_string()),
            Cause::Internal => (Status::InternalServerError, INTERNAL_ERROR_MESSAGE.into()),
        }
    }
}

impl Responder<'_, 'static> for Error {
    fn respond_to(self, request: &Request<'_>) -> response::Result<'static> {
        if is_api_token_request(request) {
            // A tool has no page of the lobby to show the message on, so it gets it here
            let (status, message) = self.for_tool();
            if status.code >= 500 {
                tracing::error!(error = ?self.0, "Request from a tool failed");
            } else {
                tracing::warn!(error = %self.0, "Request from a tool failed");
            }
            return (status, message).respond_to(request);
        }

        let ctx = request.rocket().state::<Context>().unwrap();
        let redirect = request.local_cache(|| {
            let lock = OnceLock::new();
            lock.set("/".to_string()).unwrap();
            RedirectTo(lock)
        });
        let error_message = self.0.to_string();
        tracing::warn!(error = %self.0, "Request failed");

        let session = Session::from_request_sync(request);
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current()
                .block_on(session.push_error(&error_message, ctx))
                .expect("Failed to record error");
        });

        response::Redirect::to(redirect.0.get().unwrap().to_owned()).respond_to(request)
    }
}

/// A refused request from a tool logged in with a token: the status and a message, with the
/// `WWW-Authenticate` header of RFC 6750 section 3 for a token that doesn't work or isn't enough
pub struct BearerError {
    status: Status,
    error: Option<&'static str>,
    message: &'static str,
}

impl BearerError {
    pub fn invalid_token(message: &'static str) -> Self {
        BearerError {
            status: Status::Unauthorized,
            error: Some("invalid_token"),
            message,
        }
    }

    pub fn insufficient_scope(message: &'static str) -> Self {
        BearerError {
            status: Status::Forbidden,
            error: Some("insufficient_scope"),
            message,
        }
    }

    pub fn plain(status: Status, message: &'static str) -> Self {
        BearerError {
            status,
            error: None,
            message,
        }
    }
}

impl Responder<'_, 'static> for BearerError {
    fn respond_to(self, _: &Request<'_>) -> response::Result<'static> {
        let mut response = Response::build();
        response
            .status(self.status)
            .sized_body(self.message.len(), Cursor::new(self.message));
        if let Some(error) = self.error {
            response.raw_header(
                "WWW-Authenticate",
                format!(
                    "Bearer error=\"{error}\", error_description=\"{}\"",
                    self.message
                ),
            );
        }
        response.ok()
    }
}

impl ApiError {
    /// The message sent with this error. A status below 500 is the route refusing the request,
    /// and its message is for the client. A 5xx, whether the route set it or `?` did, only
    /// shows a message marked [`ForClient`] or about something that isn't there: any other
    /// failure keeps its details to the log.
    fn message(&self) -> String {
        if self.status.code >= 500 && cause_of(&self.error) == Cause::Internal {
            tracing::error!(error = ?self.error, status = self.status.code, "Request failed");
            return INTERNAL_ERROR_MESSAGE.into();
        }
        self.error.to_string()
    }
}

impl Responder<'_, 'static> for ApiError {
    fn respond_to(self, _: &Request<'_>) -> response::Result<'static> {
        let error = self.message();
        Response::build()
            .status(self.status)
            .sized_body(error.len(), Cursor::new(error))
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    fn for_tool(result: Result<()>) -> (Status, String) {
        result.unwrap_err().for_tool()
    }

    #[test]
    fn the_lobbys_own_refusals_are_the_requests_fault() {
        let refused: Result<()> = Err(for_client("The room is closed").into());
        assert_eq!(
            for_tool(refused),
            (Status::BadRequest, "The room is closed".into())
        );

        let with_context: Result<()> = Err(for_client("Invalid YAML").into());
        assert_eq!(
            for_tool(with_context.context("Couldn't upload")),
            (Status::BadRequest, "Couldn't upload".into())
        );
    }

    #[test]
    fn a_missing_record_is_not_found() {
        let missing: Result<()> = Err(diesel::result::Error::NotFound.into());
        assert_eq!(for_tool(missing).0, Status::NotFound);

        let missing: Result<()> = Err(diesel::result::Error::NotFound.into());
        assert_eq!(
            for_tool(missing.context("Couldn't find the room")),
            (Status::NotFound, "Couldn't find the room".into())
        );

        let missing_file: Result<()> =
            Err(std::io::Error::from(std::io::ErrorKind::NotFound).into());
        assert_eq!(for_tool(missing_file).0, Status::NotFound);
    }

    #[test]
    fn an_unmarked_error_is_a_500_without_its_details() {
        let internal = (Status::InternalServerError, INTERNAL_ERROR_MESSAGE.into());

        // One of the lobby's messages meant for the log, not the client
        let message: Result<()> = Err(anyhow!("No randomness available: oops").into());
        assert_eq!(for_tool(message), internal);

        // An error type the lobby knows nothing about
        let json: Result<()> = Err(serde_json::from_str::<u32>("nope").unwrap_err().into());
        assert_eq!(for_tool(json.context("Couldn't read the room")), internal);
    }

    #[test]
    fn a_failure_of_the_lobby_is_a_500_without_its_details() {
        let internal = (Status::InternalServerError, INTERNAL_ERROR_MESSAGE.into());

        let database: Result<()> = Err(diesel::result::Error::BrokenTransactionManager.into());
        assert_eq!(
            for_tool(database.context("Couldn't save the room")),
            internal
        );

        let io: Result<()> = Err(std::io::Error::other("disk full").into());
        assert_eq!(for_tool(io), internal);

        // Found as the source of another error, not only under a context
        let queue: Result<()> = Err(wq::WorkQueueError::from(redis::RedisError::from(
            std::io::Error::other("connection reset"),
        ))
        .into());
        assert_eq!(for_tool(queue), internal);
    }

    fn api_message(result: ApiResult<()>) -> String {
        result.unwrap_err().message()
    }

    fn api_status(result: ApiResult<()>) -> Status {
        result.unwrap_err().status
    }

    #[test]
    fn an_api_error_through_question_mark_gets_its_status_from_its_cause() {
        let missing_file: ApiResult<()> =
            Err(std::io::Error::from(std::io::ErrorKind::NotFound).into());
        assert_eq!(api_status(missing_file), Status::NotFound);

        let missing: Result<()> = Err(diesel::result::Error::NotFound.into());
        let missing: ApiResult<()> = missing.map_err(ApiError::from);
        assert_eq!(api_status(missing), Status::NotFound);

        let database: ApiResult<()> = Err(diesel::result::Error::BrokenTransactionManager.into());
        assert_eq!(api_status(database), Status::InternalServerError);

        let refused: ApiResult<()> = Err(for_client("There's no output for this room").into());
        assert_eq!(api_status(refused), Status::InternalServerError);

        // A status the route chose wins over the cause
        let missing: Result<()> = Err(diesel::result::Error::NotFound.into());
        assert_eq!(
            api_status(missing.status(Status::BadRequest)),
            Status::BadRequest
        );
    }

    #[test]
    fn an_api_failure_of_the_lobby_hides_its_details() {
        // Through `?`, which makes it a 500
        let database: ApiResult<()> = Err(diesel::result::Error::BrokenTransactionManager.into());
        assert_eq!(api_message(database), INTERNAL_ERROR_MESSAGE);

        let queue: Result<()> = Err(redis::RedisError::from(std::io::Error::other("reset")).into());
        assert_eq!(
            api_message(queue.status(Status::ServiceUnavailable)),
            INTERNAL_ERROR_MESSAGE
        );

        // An error type the lobby knows nothing about
        let json: ApiResult<()> = Err(serde_json::from_str::<u32>("nope").unwrap_err().into());
        assert_eq!(api_message(json), INTERNAL_ERROR_MESSAGE);

        // A message not marked for the client
        let message: ApiResult<()> = Err(anyhow!("Options not found in cache").into());
        assert_eq!(api_message(message), INTERNAL_ERROR_MESSAGE);
    }

    #[test]
    fn an_api_message_the_lobby_meant_is_kept() {
        // A status the route chose: its message is for the client, whatever the cause
        let missing: Result<()> = Err(diesel::result::Error::NotFound.into());
        assert_eq!(
            api_message(
                missing
                    .context("Couldn't find the room")
                    .status(Status::NotFound)
            ),
            "Couldn't find the room"
        );

        // A message not marked for the client, under a status below 500
        let refused: Result<()> = Err(anyhow!("Invalid request: expected a map").into());
        assert_eq!(
            api_message(refused.status(Status::BadRequest)),
            "Invalid request: expected a map"
        );

        // A 500 with a message marked for the client
        let refused: ApiResult<()> = Err(for_client("The generation has no output").into());
        assert_eq!(api_message(refused), "The generation has no output");
    }
}
