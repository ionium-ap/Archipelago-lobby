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

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        Self {
            error: error.0,
            status: Status::InternalServerError,
        }
    }
}

impl<E> From<E> for ApiError
where
    E: Into<anyhow::Error>,
{
    fn from(error: E) -> Self {
        Self {
            error: error.into(),
            status: Status::InternalServerError,
        }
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

/// What a tool is told when the lobby itself failed. The details are only logged.
const INTERNAL_ERROR_FOR_TOOL: &str = "The lobby ran into a problem: try again later";

impl Error {
    /// The status and message a tool gets for this error. The lobby's own refusals are plain
    /// messages, from `anyhow!` or `bail!`, and are the request's fault. A failure of what the
    /// lobby runs on, such as the database, is the lobby's: the tool should try again later
    /// rather than change its request, and isn't shown the details.
    fn for_tool(&self) -> (Status, String) {
        for cause in self.0.chain() {
            if let Some(error) = cause.downcast_ref::<diesel::result::Error>() {
                if matches!(error, diesel::result::Error::NotFound) {
                    return (Status::NotFound, self.0.to_string());
                }
                return (Status::InternalServerError, INTERNAL_ERROR_FOR_TOOL.into());
            }
            if cause.is::<diesel_async::pooled_connection::deadpool::PoolError>()
                || cause.is::<deadpool_redis::PoolError>()
                || cause.is::<redis::RedisError>()
                || cause.is::<std::io::Error>()
                || cause.is::<reqwest::Error>()
                || cause.is::<git2::Error>()
                || cause.is::<tokio::task::JoinError>()
            {
                return (Status::InternalServerError, INTERNAL_ERROR_FOR_TOOL.into());
            }
        }
        (Status::BadRequest, self.0.to_string())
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

impl Responder<'_, 'static> for ApiError {
    fn respond_to(self, _: &Request<'_>) -> response::Result<'static> {
        let error = self.error.to_string();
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
        let refused: Result<()> = Err(anyhow!("The room is closed").into());
        assert_eq!(
            for_tool(refused),
            (Status::BadRequest, "The room is closed".into())
        );

        let with_context: Result<()> = Err(anyhow!("Invalid YAML").into());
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
    }

    #[test]
    fn a_failure_of_the_lobby_is_a_500_without_its_details() {
        let internal = (Status::InternalServerError, INTERNAL_ERROR_FOR_TOOL.into());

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
}
