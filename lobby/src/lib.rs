#![allow(clippy::too_many_arguments)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use crate::config::DiscordConfig;
use crate::instrumentation::RoomMetrics;
use crate::session::{AdminSession, AdminToken, Session};
use anyhow::Context as _;
use deadpool::Runtime;
use deadpool_redis::{Config, Pool as RedisPool};
use diesel_async::pooled_connection::deadpool::Pool as DieselPool;
use diesel_async::AsyncPgConnection;
use diesel_migrations::{embed_migrations, EmbeddedMigrations};
use dotenvy::dotenv;
use instrumentation::QueueCounters;
use otlp::TracingFairing;
use rocket::config::ShutdownConfig;
use rocket::data::{Limits, ToByteUnit};
use rocket::either::Either;
use rocket::http::{Method, Status};
use rocket::response::Redirect;
use rocket::route::{Handler, Outcome};
use rocket::{catch, catchers, Request};
use rocket::{Data, Route};
use rocket_oauth2::OAuth2;
use rocket_prometheus::PrometheusMetrics;
use wq::rocket_routes::QueueTokens;

use crate::index_manager::{BaseConfig, IndexManager, IndexSource};
use crate::jobs::{
    get_generation_callback, get_options_gen_callback, get_yaml_validation_callback,
    GenerationOutDir, GenerationQueue, OptionsGenQueue, YamlValidationQueue,
};
use views::options_gen::{OptionsCache, OptionsPreloadFairing};

pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!("./migrations/");

pub mod base_switch;
pub mod config;
pub mod db;
pub mod error;
pub mod extractor;
pub mod generation;
pub mod index_manager;
pub mod instrumentation;
pub mod jobs;
pub mod otlp;
pub mod schema;
pub mod session;
#[cfg(test)]
pub(crate) mod test_utils;
pub mod utils;
pub mod views;
pub mod yaml;

pub struct Discord;

pub struct Context {
    db_pool: DieselPool<AsyncPgConnection>,
    redis_pool: RedisPool,
}

#[derive(Debug, Clone)]
pub struct LobbyConfig {
    admin_rooms_only: bool,
}

const CSS_VERSION: &str = std::env!("CSS_VERSION");
const JS_VERSION: &str = std::env!("JS_VERSION");

#[derive(Clone)]
pub struct TplContext<'a> {
    is_admin: bool,
    is_logged_in: bool,
    admin_rooms_only: bool,
    cur_module: &'a str,
    user_id: Option<i64>,
    err_msg: Vec<String>,
    warning_msg: Vec<String>,
    css_version: &'a str,
    js_version: &'a str,
    page_title: String,
}

impl<'a> TplContext<'a> {
    pub async fn from_session(
        module: &'a str,
        session: Session,
        ctx: &Context,
        lobby_config: &LobbyConfig,
        page_title: Option<String>,
    ) -> Self {
        Self {
            cur_module: module,
            is_admin: session.is_admin,
            is_logged_in: session.is_logged_in,
            user_id: session.user_id,
            err_msg: session.retrieve_errors(ctx).await.unwrap(),
            warning_msg: session.retrieve_warnings(ctx).await.unwrap(),
            css_version: CSS_VERSION,
            js_version: JS_VERSION,
            admin_rooms_only: lobby_config.admin_rooms_only,
            page_title: page_title.map_or_else(
                || "Archipelago Lobby".to_string(),
                |name| format!("Archipelago Lobby - {}", name),
            ),
        }
    }

    /// Whether this session may reach the room creation form.
    pub fn can_create_room(&self) -> bool {
        !self.admin_rooms_only || self.is_admin
    }
}

/// What a catcher answers: a redirect for the browser, or for a tool logged in with a token,
/// which has no page of the lobby to show a message on, the status and the message
type CaughtResponse = crate::error::Result<Either<Redirect, error::BearerError>>;

#[catch(401)]
async fn unauthorized<'r>(req: &'r Request<'r>) -> CaughtResponse {
    if session::is_api_token_request(req) {
        // Only a login that doesn't work is a 401, so that the tool knows to log in again
        let Some(session) = Session::from_request_async(req).await else {
            return Ok(Either::Right(error::BearerError::plain(
                Status::ServiceUnavailable,
                session::TOKEN_LOOKUP_FAILED,
            )));
        };
        return Ok(Either::Right(if session.is_logged_in {
            error::BearerError::insufficient_scope("Your account isn't allowed to do that")
        } else {
            error::BearerError::invalid_token("Your login has expired or was revoked: log in again")
        }));
    }

    let ctx = req.rocket().state::<Context>().unwrap();
    let session = Session::from_request_sync(req);
    if session.is_logged_in {
        session
            .push_error("You don't have the rights to see this page", ctx)
            .await?;
        return Ok(Either::Left(Redirect::to("/")));
    }

    Ok(Either::Left(Redirect::to(format!(
        "/auth/login?redirect={}",
        req.uri().path()
    ))))
}

#[catch(403)]
async fn forbidden<'r>(req: &'r Request<'r>) -> CaughtResponse {
    if session::is_api_token_request(req) {
        return Ok(Either::Right(error::BearerError::insufficient_scope(
            "A tool's login can only read: do this on the lobby in your browser",
        )));
    }

    let ctx = req.rocket().state::<Context>().unwrap();
    let session = Session::from_request_sync(req);
    session
        .push_error("You don't have the rights to do that", ctx)
        .await?;
    Ok(Either::Left(Redirect::to("/")))
}

/// For a tool, only a token that couldn't be looked up ends here: the lobby's own 503s are
/// answered by their routes. Not a 401, which would tell the tool to throw the token away. A
/// browser has no token, so it is told something more general, like on the other catchers.
#[catch(503)]
async fn service_unavailable<'r>(req: &'r Request<'r>) -> CaughtResponse {
    if session::is_api_token_request(req) {
        return Ok(Either::Right(error::BearerError::plain(
            Status::ServiceUnavailable,
            session::TOKEN_LOOKUP_FAILED,
        )));
    }

    let ctx = req.rocket().state::<Context>().unwrap();
    let session = Session::from_request_sync(req);
    session
        .push_error("The lobby can't do that right now: try again later", ctx)
        .await?;
    Ok(Either::Left(Redirect::to("/")))
}

#[catch(422)]
async fn unprocessable_entity<'r>(req: &'r Request<'r>) -> CaughtResponse {
    const MESSAGE: &str = "Invalid URL: the resource identifier is malformed";
    if session::is_api_token_request(req) {
        return Ok(Either::Right(error::BearerError::plain(
            Status::UnprocessableEntity,
            MESSAGE,
        )));
    }

    let ctx = req.rocket().state::<Context>().unwrap();
    let session = Session::from_request_sync(req);

    session.push_error(MESSAGE, ctx).await?;

    Ok(Either::Left(Redirect::to("/")))
}

#[derive(Clone)]
struct MetricsRoute(PrometheusMetrics, QueueCounters, RoomMetrics);

#[rocket::async_trait]
impl Handler for MetricsRoute {
    async fn handle<'r>(&self, req: &'r Request<'_>, data: Data<'r>) -> Outcome<'r> {
        match req.guard::<AdminSession>().await {
            rocket::outcome::Outcome::Success(_admin_session) => {}
            // A tool gets the same answers as on any other route: the catchers tell it
            // whether its login doesn't work or only lacks the rights
            rocket::outcome::Outcome::Error((status, _)) if session::is_api_token_request(req) => {
                return Outcome::Error(status)
            }
            // A scraper gets a plain 403, not the browser's redirect to a page
            // that would read as a successful scrape
            _ => return Outcome::from(req, (Status::Forbidden, "You need to be admin")),
        }

        let yaml_validation_queue = req.rocket().state::<YamlValidationQueue>().unwrap();
        let ctx = req.rocket().state::<Context>().unwrap();
        let stats = yaml_validation_queue.get_stats().await.unwrap();
        self.1.update_queue("yaml_validation", stats);
        let generation_queue = req.rocket().state::<GenerationQueue>().unwrap();
        let stats = generation_queue.get_stats().await.unwrap();
        self.1.update_queue("generation", stats);
        let options_gen_queue = req.rocket().state::<OptionsGenQueue>().unwrap();
        let stats = options_gen_queue.get_stats().await.unwrap();
        self.1.update_queue("options_gen", stats);

        let mut conn = ctx.db_pool.get().await.unwrap();
        self.2.refresh(&mut conn).await.unwrap();

        self.0.handle(req, data).await
    }
}

impl From<MetricsRoute> for Vec<Route> {
    fn from(val: MetricsRoute) -> Self {
        vec![Route::new(Method::Get, "/", val)]
    }
}

/// Reads a boolean config option from the environment, falling back to `default`
/// when it is unset or empty.
fn env_bool(name: &str, default: bool) -> bool {
    let value = match std::env::var(name) {
        Err(std::env::VarError::NotPresent) => return default,
        Err(std::env::VarError::NotUnicode(_)) => {
            panic!("{name} must be valid UTF-8, got a value that is not")
        }
        Ok(value) => value,
    };

    parse_bool(name, &value, default)
}

/// The value half of [`env_bool`], split out so it is testable without mutating
/// process-wide environment state.
fn parse_bool(name: &str, value: &str, default: bool) -> bool {
    match value.trim().to_ascii_lowercase().as_str() {
        "" => default,
        "true" | "1" | "yes" | "on" => true,
        "false" | "0" | "no" | "off" => false,
        other => panic!("{name} must be a boolean (true/false/1/0/yes/no/on/off), got {other:?}"),
    }
}

fn get_lobby_config() -> LobbyConfig {
    LobbyConfig {
        admin_rooms_only: env_bool("ADMIN_ROOMS_ONLY", false),
    }
}

#[rocket::main]
pub async fn main() -> crate::error::Result<()> {
    dotenv().ok();
    if std::env::var("RUST_LOG").is_err() {
        std::env::set_var("RUST_LOG", "debug");
    }

    let _sentry_guard = if let Ok(sentry_dsn) = std::env::var("SENTRY_DSN") {
        Some(sentry::init((
            sentry_dsn,
            sentry::ClientOptions {
                release: Some(format!("{}@{}", env!("CARGO_PKG_NAME"), env!("GIT_VERSION")).into()),
                environment: Some(
                    std::env::var("ROCKET_PROFILE")
                        .unwrap_or_else(|_| "dev".to_string())
                        .into(),
                ),
                traces_sample_rate: 1.0,
                ..Default::default()
            },
        )))
    } else {
        None
    };

    let otlp_endpoint = std::env::var("OTLP_ENDPOINT").ok();
    let _guard = otlp::init_tracing_subscriber(otlp_endpoint);

    let db_url = std::env::var("DATABASE_URL").expect("Provide a DATABASE_URL env variable");
    let valkey_url = std::env::var("VALKEY_URL").expect("Provide a VALKEY_URL env variable");
    let admin_token =
        AdminToken(std::env::var("ADMIN_TOKEN").expect("Provide a ADMIN_TOKEN env variable"));
    let generation_out_dir = GenerationOutDir(PathBuf::from(
        std::env::var("GENERATION_OUTPUT_DIR")
            .expect("Provide a GENERATION_OUTPUT_DIR env variable"),
    ));

    let db_pool = common::db::get_database_pool(&db_url, MIGRATIONS).await?;

    let redis_cfg = Config::from_url(&valkey_url);
    let redis_pool = redis_cfg.create_pool(Some(Runtime::Tokio1))?;

    let limits = Limits::default()
        .limit("string", 2.megabytes())
        .limit("form", 256.kilobytes())
        .limit("json", 10.megabytes());
    let shutdown_config = ShutdownConfig {
        grace: 0,
        mercy: 0,
        ..Default::default()
    };

    let figment = rocket::Config::figment()
        .merge(("limits", limits))
        .merge(("shutdown", shutdown_config));

    let discord_config = DiscordConfig::from_figment(&figment)?;
    let prometheus = PrometheusMetrics::new().with_request_filter(|request| {
        let path = request.uri().path();
        path != "/metrics" && path != "/health" && path.segments().last() != Some("claim_job")
    });
    prometheus
        .registry()
        .register(Box::new(common::db::QUERY_HISTOGRAM.clone()))
        .expect("Failed to register query histogram");

    let index_manager = IndexManager::new(
        IndexSource::from_env(),
        BaseConfig::from_env()?,
        redis_pool.clone(),
        &valkey_url,
    )?;
    if std::env::var("SKIP_APWORLDS_UPDATE").is_err() {
        index_manager.update().await?;
    }
    // Every lobby process has its own copy of the index. From here on this one stays on the
    // same commit of it as the others.
    index_manager.join_other_processes().await?;
    index_manager.start_following();

    // A worker names the Archipelago version it runs when it asks for a job, and only gets the
    // jobs of that partition. A job is enqueued in the partition of the room's version. The
    // index's own version is the default partition: it keeps the keys the queues always had,
    // so the jobs that are in flight during an upgrade, and the workers that name no version,
    // carry on as before.
    let legacy_base = index_manager.legacy_base().await.to_string();

    let yaml_validation_queue = YamlValidationQueue::builder("yaml_validation")
        .with_default_partition(&legacy_base)
        .with_callback(get_yaml_validation_callback(db_pool.clone()))
        .with_reclaim_timeout(Duration::from_secs(10))
        .build(&valkey_url)
        .await
        .expect("Failed to create job queue for yaml validation");
    yaml_validation_queue.start_reclaim_checker();

    let generation_queue = GenerationQueue::builder("generation_queue")
        .with_default_partition(&legacy_base)
        .with_callback(get_generation_callback(
            db_pool.clone(),
            generation_out_dir.0.clone(),
        ))
        .with_reclaim_timeout(Duration::from_secs(10))
        .build(&valkey_url)
        .await
        .expect("Failed to create job queue for generation");
    generation_queue.start_reclaim_checker();

    let lobby_config = get_lobby_config();

    let options_cache = OptionsCache::new(redis_pool.clone(), index_manager.legacy_base().await);

    let options_gen_queue = OptionsGenQueue::builder("options_gen")
        .with_default_partition(&legacy_base)
        .with_callback(get_options_gen_callback(options_cache.clone()))
        .with_reclaim_timeout(Duration::from_secs(10))
        .build(&valkey_url)
        .await
        .expect("Failed to create job queue for options gen");

    let queue_tokens = QueueTokens(HashMap::from([
        (
            "yaml_validation",
            std::env::var("YAML_VALIDATION_QUEUE_TOKEN").context("YAML_VALIDATION_QUEUE_TOKEN")?,
        ),
        (
            "generation",
            std::env::var("GENERATION_QUEUE_TOKEN").context("GENERATION_QUEUE_TOKEN")?,
        ),
        (
            "options_gen",
            std::env::var("OPTIONS_GEN_QUEUE_TOKEN").context("OPTIONS_GEN_QUEUE_TOKEN")?,
        ),
    ]));
    let queue_counters = QueueCounters::new(prometheus.registry())?;
    let room_counters = RoomMetrics::new(prometheus.registry())?;

    let ctx = Context {
        db_pool,
        redis_pool,
    };

    rocket::custom(figment.clone())
        .attach(TracingFairing)
        .attach(prometheus.clone())
        .mount("/", views::routes())
        .mount("/", views::room_templates::routes())
        .mount("/", views::apworlds::routes())
        .mount("/", views::options_gen::routes())
        .mount("/auth/", views::auth::routes())
        .mount("/auth/tool/", views::tool_login::routes())
        .mount("/api/", views::api::routes())
        .mount(
            "/metrics",
            MetricsRoute(prometheus, queue_counters, room_counters),
        )
        .mount("/queues", views::queues::routes())
        .register(
            "/",
            catchers![
                unauthorized,
                forbidden,
                service_unavailable,
                unprocessable_entity
            ],
        )
        .manage(ctx)
        .manage(discord_config)
        .manage(figment)
        .manage(admin_token)
        .manage(generation_out_dir)
        .manage(index_manager)
        .manage(yaml_validation_queue)
        .manage(generation_queue)
        .manage(options_gen_queue)
        .manage(options_cache)
        .manage(queue_tokens)
        .manage(lobby_config)
        .attach(OAuth2::<Discord>::fairing("discord"))
        .attach(OptionsPreloadFairing)
        .launch()
        .await
        .unwrap();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_bool;

    #[test]
    fn parses_the_documented_spellings() {
        for value in ["true", "TRUE", "True", "1", "yes", "on", " true "] {
            assert!(parse_bool("TEST", value, false), "{value:?} should be true");
        }
        for value in ["false", "FALSE", "0", "no", "off", " false "] {
            assert!(
                !parse_bool("TEST", value, true),
                "{value:?} should be false"
            );
        }
    }

    #[test]
    fn empty_falls_back_to_the_default() {
        assert!(parse_bool("TEST", "", true));
        assert!(!parse_bool("TEST", "  ", false));
    }

    #[test]
    #[should_panic(expected = "TEST must be a boolean")]
    fn an_unrecognized_value_aborts_rather_than_defaulting() {
        parse_bool("TEST", "ture", false);
    }
}
