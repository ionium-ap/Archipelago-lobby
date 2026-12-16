//! A room's review tab, where filters flag YAMLs for its reviewers to look at.
//!
//! Who can see it is up to `Room::can_review`. The filters are those of the `review-filters`
//! crate: the builtin ones, which are on unless the room's reviewers turned them off, and the
//! ones the reviewers defined for the room. The filters are evaluated every time the tab is
//! loaded (`review_data`); after a mark or a comment the page reloads only `review_status`,
//! which doesn't run them. What's stored about a YAML is what reviewers make of it (a mark, see
//! `ReviewStatus`) and what they say about it (comments), none of which players see.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use apwm::{Index, Manifest, World};
use askama::Template;
use askama_web::WebTemplate;
use chrono::NaiveDateTime;
use http::header::CONTENT_DISPOSITION;
use rocket::data::{Data, ToByteUnit};
use rocket::http::{Header, Status};
use rocket::serde::json::Json;
use rocket::{delete, get, post, put, State};
use serde::{Deserialize, Serialize};

use review_filters::{
    builtin_rules, evaluate_prepared, prepare_yaml, ActiveFilter, Filter, FilterExport, FilterRef,
    GameOptions, OptionDefinitions, RoomYaml, YamlEvaluation,
};
use semver::Version;

use crate::db::{self, ReviewEditor, ReviewFilter, ReviewStatus, Room, RoomId, YamlId};
use crate::error::{refused, ApiError, ApiResult, RedirectTo, Result, WithContext, WithStatus};
use crate::index_manager::IndexManager;
use crate::jobs::OptionsGenQueue;
use crate::session::Session;
use crate::views::options_gen::{queue_options_def, GenerationStatus, OptionName, OptionsCache};
use crate::yaml::compute_ap_slot_names;
use crate::{Context, LobbyConfig, TplContext};

/// How many filters reviewers can define for a room
const MAX_FILTERS_PER_ROOM: usize = 500;

/// How big a filter can be, as the editor sends it
const MAX_FILTER_BODY_KIB: u64 = 64;

/// How big an import can be
const MAX_IMPORT_BODY_KIB: u64 = 1024;

#[derive(Template, WebTemplate)]
#[template(path = "room/review.html")]
struct ReviewTpl<'a> {
    base: TplContext<'a>,
    room: Room,
    is_my_room: bool,
    /// The games of the index for the room's base, that filters can be for
    games: Vec<String>,
}

#[get("/room/<room_id>/review")]
#[tracing::instrument(skip(redirect_to, session, ctx, lobby_config, index_manager))]
async fn review_page<'a>(
    room_id: RoomId,
    redirect_to: &RedirectTo,
    session: Session,
    ctx: &State<Context>,
    lobby_config: &State<LobbyConfig>,
    index_manager: &State<IndexManager>,
) -> Result<ReviewTpl<'a>> {
    redirect_to.set(&format!("/room/{room_id}"));

    let mut conn = ctx.db_pool.get().await?;
    let room = db::get_room(room_id, &mut conn).await?;

    if !session.is_logged_in && !session.is_admin {
        return Err(refused("Log in to review this room's YAMLs").into());
    }
    if !room.can_review(session.is_admin, session.user_id) {
        return Err(refused("You aren't a reviewer of this room").into());
    }

    let is_my_room = session.is_admin || session.user_id == Some(room.settings.author_id);

    // The page lists the room's games too, so a base the index no longer describes only
    // leaves these out. The page sorts them.
    let games = match index_manager.index_for(&room.ap_version).await {
        Ok(index) => index
            .worlds
            .values()
            .map(|world| world.name.clone())
            .collect(),
        Err(e) => {
            tracing::debug!(base = %room.ap_version.0, %e, "Couldn't list the index's games");
            vec![]
        }
    };

    Ok(ReviewTpl {
        base: TplContext::from_session(
            "room",
            session,
            ctx,
            lobby_config,
            Some(format!("{} - Review", room.settings.name)),
        )
        .await,
        room,
        is_my_room,
        games,
    })
}

/// The room, if the session can review it
async fn reviewable_room(
    room_id: RoomId,
    session: &Session,
    conn: &mut diesel_async::AsyncPgConnection,
) -> ApiResult<Room> {
    let room = db::get_room(room_id, conn)
        .await
        .context("Couldn't find the room")
        .status(Status::NotFound)?;

    if !room.can_review(session.is_admin, session.user_id) {
        return Err(ApiError {
            error: anyhow!("You aren't a reviewer of this room"),
            status: Status::Forbidden,
        });
    }

    Ok(room)
}

/// Who is changing filters. Admins logged in with the admin token have no Discord account.
async fn editor(
    session: &Session,
    conn: &mut diesel_async::AsyncPgConnection,
) -> ApiResult<(i64, String)> {
    match session.user_id {
        Some(user_id) => {
            let name = db::get_username(user_id, conn)
                .await?
                .unwrap_or_else(|| "unknown".to_string());
            Ok((user_id, name))
        }
        None => Ok((0, "Admin".to_string())),
    }
}

fn bad_request(error: impl Into<anyhow::Error>) -> ApiError {
    ApiError {
        error: error.into(),
        status: Status::BadRequest,
    }
}

fn not_found(what: &str) -> ApiError {
    ApiError {
        error: anyhow!("Couldn't find this {what} in this room"),
        status: Status::NotFound,
    }
}

async fn read_body(data: Data<'_>, limit_kib: u64) -> ApiResult<String> {
    let body = data
        .open(limit_kib.kibibytes())
        .into_string()
        .await
        .map_err(bad_request)?;
    if !body.is_complete() {
        return Err(bad_request(anyhow!(
            "That's too big, this can't take more than {limit_kib} KiB"
        )));
    }
    Ok(body.into_inner())
}

/// How big the other requests can be
const MAX_REQUEST_BODY_KIB: u64 = 64;

/// Reads a JSON request. Rocket's `Json` guard isn't used: what it refuses goes to the lobby's
/// catchers, which redirect, and `fetch` takes the page it's redirected to for a success.
async fn read_json<T: serde::de::DeserializeOwned>(data: Data<'_>) -> ApiResult<T> {
    let body = read_body(data, MAX_REQUEST_BODY_KIB).await?;
    serde_json::from_str(&body).map_err(|e| bad_request(anyhow!("Invalid request: {e}")))
}

/// Reads one filter, as the editor sends it or as a builtin file has it. Validating compiles
/// its regexes, which is kept off the async workers.
async fn read_filter(data: Data<'_>) -> ApiResult<Filter> {
    let body = read_body(data, MAX_FILTER_BODY_KIB).await?;
    tokio::task::spawn_blocking(move || {
        let mut filter: Filter =
            serde_json::from_str(&body).map_err(|e| bad_request(anyhow!("Invalid filter: {e}")))?;
        filter.normalize();
        filter.validate().map_err(|e| bad_request(anyhow!(e)))?;
        Ok(filter)
    })
    .await?
}

/// How many more filters fit in the room
async fn room_for_filters(
    room_id: RoomId,
    conn: &mut diesel_async::AsyncPgConnection,
) -> ApiResult<usize> {
    let existing = db::count_review_filters(room_id, conn).await? as usize;
    let room_for = MAX_FILTERS_PER_ROOM.saturating_sub(existing);
    if room_for == 0 {
        return Err(bad_request(anyhow!(
            "A room can't have more than {MAX_FILTERS_PER_ROOM} filters"
        )));
    }
    Ok(room_for)
}

fn filter_to_db(filter: &Filter) -> ApiResult<serde_json::Value> {
    Ok(serde_json::to_value(filter)?)
}

#[derive(Serialize)]
struct BuiltinFilterInfo {
    id: String,
    name: String,
    description: String,
    enabled: bool,
}

#[derive(Serialize)]
struct CustomFilterInfo {
    id: i32,
    enabled: bool,
    filter: serde_json::Value,
    /// Why the filter can't be read, when it can't. It's left out of the evaluation.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    last_edited_by_name: String,
    last_edited_at: NaiveDateTime,
}

impl CustomFilterInfo {
    /// Reads a stored filter once, for both what the page shows and what's evaluated: the
    /// filter comes back when it can be read, and `error` says why when it can't.
    fn parse(f: ReviewFilter) -> (Self, Option<Filter>) {
        let (parsed, error) = match Filter::deserialize(&f.filter) {
            Ok(filter) => (Some(filter), None),
            Err(e) => (None, Some(e.to_string())),
        };
        let info = Self {
            id: f.id,
            enabled: f.enabled,
            filter: f.filter,
            error,
            last_edited_by_name: f.last_edited_by_name,
            last_edited_at: f.last_edited_at,
        };
        (info, parsed)
    }
}

impl From<ReviewFilter> for CustomFilterInfo {
    fn from(f: ReviewFilter) -> Self {
        Self::parse(f).0
    }
}

#[derive(Serialize)]
struct YamlReview {
    id: YamlId,
    /// As written in the YAML
    player_name: String,
    /// What Archipelago will call the slot, see [`compute_ap_slot_names`]
    slot_name: String,
    owner_name: String,
    /// As a string, JavaScript can't hold Discord IDs as numbers
    owner_id: String,
    uploaded_at: NaiveDateTime,
    #[serde(flatten)]
    evaluation: YamlEvaluation,
    /// Of the content the YAML has now, for marks to say which version they're about
    content_sha256: String,
    /// What a reviewer made of it, if one did
    mark: Option<MarkInfo>,
    comment_count: i64,
    /// Whether its owner is in the room's Discord server, once the Discord bot checked. `None`
    /// when the room has no server too.
    membership: Option<MembershipInfo>,
    /// How many locations it has in each game it can roll, as validation counted them, if it
    /// did
    location_counts: Option<db::LocationCounts>,
}

#[derive(Serialize)]
struct MembershipInfo {
    status: db::GuildCheckStatus,
    checked_at: NaiveDateTime,
}

#[derive(Serialize)]
struct MarkInfo {
    status: ReviewStatus,
    marked_by_name: String,
    marked_at: NaiveDateTime,
    /// Whether the YAML's content changed since it was marked
    changed: bool,
}

impl MarkInfo {
    /// A stored mark, for the YAML's content now as `content_sha256` gives it. `None` for a
    /// status the lobby doesn't know.
    fn new(mark: db::ReviewMark, content_sha256: &str) -> Option<Self> {
        Some(Self {
            status: ReviewStatus::from_db(&mark.status)?,
            changed: mark.content_sha256 != content_sha256,
            marked_by_name: mark.marked_by_name,
            marked_at: mark.marked_at,
        })
    }
}

#[derive(Serialize)]
struct ReviewData {
    builtins: Vec<BuiltinFilterInfo>,
    filters: Vec<CustomFilterInfo>,
    yamls: Vec<YamlReview>,
    /// The games filters were evaluated on without their options, by why
    games_without_options: GamesWithoutOptions,
    /// Whether the room has a Discord server its YAMLs' owners are checked against
    checks_membership: bool,
}

/// The games of a room whose options aren't known, by why. Filters compare the named values of
/// these games as they're written, and expressions over options a YAML doesn't set don't hold,
/// as those have no default. A game is in a list once, and can be in several when the room's
/// YAMLs have it at different versions.
#[derive(Debug, Default, Serialize)]
struct GamesWithoutOptions {
    /// Their definitions are being generated, and a later load has them
    generating: Vec<String>,
    /// Generating their definitions failed lately, see `OptionsCache::mark_generation_failed`.
    /// It's tried again later.
    failed: Vec<String>,
    /// The cache of definitions couldn't be read
    unreadable: Vec<String>,
    /// No worker generates definitions for the room's base, or the index doesn't describe it
    unsupported_version: Vec<String>,
    /// The room's manifest has no version of them
    disabled: Vec<String>,
    /// The index has no world for them
    unknown: Vec<String>,
}

impl GamesWithoutOptions {
    /// Each list in order, without repeats
    fn sort(&mut self) {
        for games in [
            &mut self.generating,
            &mut self.failed,
            &mut self.unreadable,
            &mut self.unsupported_version,
            &mut self.disabled,
            &mut self.unknown,
        ] {
            games.sort();
            games.dedup();
        }
    }
}

/// How long a load of the review tab waits to queue the definitions it doesn't have
const QUEUE_DEFINITIONS_TIMEOUT: Duration = Duration::from_secs(2);

/// What `yaml_options` needs of a YAML
struct YamlGames<'a> {
    /// The games filters are evaluated for, see `PreparedYaml::games`
    games: &'a [String],
    /// The worlds it was validated with
    validated_with: &'a [(String, Version)],
}

/// The first world of each game of the index, as `Manifest::resolve_from_game_name` finds it
fn worlds_by_game(index: &Index) -> HashMap<&str, (&String, &World)> {
    let mut by_game = HashMap::new();
    for (apworld, world) in &index.worlds {
        by_game
            .entry(world.name.as_str())
            .or_insert((apworld, world));
    }

    by_game
}

/// The world of each game each YAML can roll, `(game, apworld, version)`, in the order of
/// `yamls`: at the version the YAML was validated with when the index still has it, and the
/// one the manifest has otherwise. A game the index doesn't have, or that the manifest has no
/// version of, is added to `without` instead.
fn yaml_worlds(
    index: &Index,
    manifest: &Manifest,
    yamls: &[YamlGames<'_>],
    without: &mut GamesWithoutOptions,
) -> Vec<Vec<(String, String, Version)>> {
    let by_game = worlds_by_game(index);

    let mut yaml_worlds = Vec::with_capacity(yamls.len());
    for yaml in yamls {
        let mut worlds = Vec::with_capacity(yaml.games.len());
        for game in yaml.games {
            let Some((apworld, world)) = by_game.get(game.as_str()) else {
                without.unknown.push(game.clone());
                continue;
            };
            let validated = yaml
                .validated_with
                .iter()
                .find(|(name, version)| name == *apworld && world.versions.contains_key(version));
            let version = match validated {
                Some((_, version)) => version.clone(),
                None => match manifest.resolve_from_game_name(game, index) {
                    Ok((_, version)) => version,
                    Err(_) => {
                        without.disabled.push(game.clone());
                        continue;
                    }
                },
            };
            worlds.push((game.clone(), (*apworld).clone(), version));
        }
        yaml_worlds.push(worlds);
    }

    yaml_worlds
}

/// The options of the games each YAML can roll, in the order of `yamls`, and the games without
/// them. Definitions that aren't cached get generated for a later load, this one does without.
async fn yaml_options(
    room: &Room,
    yamls: &[YamlGames<'_>],
    index_manager: &IndexManager,
    options_gen_queue: &OptionsGenQueue,
    options_cache: &OptionsCache,
) -> (Vec<OptionDefinitions>, GamesWithoutOptions) {
    let base = &room.ap_version.0;
    let mut per_yaml = vec![OptionDefinitions::new(); yamls.len()];
    let mut without = GamesWithoutOptions::default();

    // The world of each game a YAML can roll, at the version the YAML was validated with when
    // the room's base still has it, and the one the room's manifest has otherwise. The lock
    // on the index is let go of before the cache is read.
    let yaml_worlds = {
        let index = match index_manager.index_for(base).await {
            Ok(index) => index,
            Err(e) => {
                tracing::warn!(%base, %e, "Couldn't find the worlds of the room's YAMLs");
                without.unsupported_version = yamls
                    .iter()
                    .flat_map(|yaml| yaml.games.iter().cloned())
                    .collect();
                without.sort();
                return (per_yaml, without);
            }
        };
        yaml_worlds(&index, &room.settings.manifest, yamls, &mut without)
    };

    // Each world is looked up once, however many YAMLs it's in
    let mut values: HashMap<(String, Version), Arc<GameOptions>> = HashMap::new();
    let mut missing = Vec::new();
    let mut looked_up = HashSet::new();
    for (game, apworld, version) in yaml_worlds.iter().flatten() {
        let key = (apworld.clone(), version.clone());
        if !looked_up.insert(key.clone()) {
            continue;
        }
        match options_cache.get_values(base, apworld, version).await {
            Ok(Some(found)) => {
                values.insert(key, Arc::new(found));
            }
            Ok(None) => missing.push((game.clone(), key)),
            Err(e) => {
                tracing::warn!(%apworld, %version, %e, "Couldn't read option values");
                without.unreadable.push(game.clone());
            }
        }
    }

    queue_missing_definitions(
        base,
        index_manager.offered_bases().await.contains(base),
        &missing,
        options_gen_queue,
        options_cache,
        &mut without,
    )
    .await;
    without.sort();

    for (options, worlds) in per_yaml.iter_mut().zip(&yaml_worlds) {
        for (game, apworld, version) in worlds {
            if let Some(found) = values.get(&(apworld.clone(), version.clone())) {
                options.insert(game.clone(), found.clone());
            }
        }
    }

    (per_yaml, without)
}

/// Queues the generation of definitions that aren't cached, `(game, (apworld, version))`, for
/// a page that does without them until a later load, and adds each game to `without`:
/// generating when its definitions are coming (queued now, earlier, or not in time and queued
/// by a later load), failed when their generation failed lately, and unsupported when no
/// worker serves the base. `offered` is whether one does: only then are definitions generated.
async fn queue_missing_definitions(
    base: &Version,
    offered: bool,
    missing: &[(String, (String, Version))],
    options_gen_queue: &OptionsGenQueue,
    options_cache: &OptionsCache,
    without: &mut GamesWithoutOptions,
) {
    if missing.is_empty() {
        return;
    }
    if !offered {
        without
            .unsupported_version
            .extend(missing.iter().map(|(game, _)| game.clone()));
        return;
    }

    // The queue's connections can all be taken by workers waiting for jobs, and the page
    // doesn't wait on them. A world is only noted as queued once it is, so one that didn't
    // make it in time is queued by a later load.
    let deadline = tokio::time::Instant::now() + QUEUE_DEFINITIONS_TIMEOUT;
    let mut timed_out = false;
    for (game, (apworld, version)) in missing {
        match options_cache
            .generation_status(base, apworld, version)
            .await
        {
            Ok(GenerationStatus::NotQueued) => {}
            Ok(GenerationStatus::Queued) => {
                without.generating.push(game.clone());
                continue;
            }
            // Nothing is coming for it until it's queued again
            Ok(GenerationStatus::Failed) => {
                without.failed.push(game.clone());
                continue;
            }
            // Not known not to come, a later load checks again
            Err(e) => {
                tracing::warn!(%apworld, %version, %e, "Couldn't check queued definitions");
                without.generating.push(game.clone());
                continue;
            }
        }
        // It's queued by a later load
        without.generating.push(game.clone());
        if timed_out {
            continue;
        }
        let queued = tokio::time::timeout_at(
            deadline,
            queue_options_def(apworld, version, base, options_gen_queue),
        )
        .await;
        match queued {
            Ok(Ok(())) => {
                if let Err(e) = options_cache
                    .mark_generation_queued(base, apworld, version)
                    .await
                {
                    tracing::warn!(%apworld, %version, %e, "Couldn't note queued definitions");
                }
            }
            Ok(Err(e)) => {
                tracing::warn!(%apworld, %version, %e, "Couldn't queue option definitions");
            }
            Err(_) => {
                tracing::warn!("Timed out queueing option definitions");
                timed_out = true;
            }
        }
    }
}

/// How many games the filter editor can ask the options of at once
const MAX_OPTION_NAME_GAMES: usize = 500;

/// How big a request for the options of games can be: that many long game names
const MAX_OPTION_NAMES_BODY_KIB: u64 = 256;

#[derive(Deserialize)]
struct OptionNamesRequest {
    games: Vec<String>,
}

#[derive(Serialize)]
struct GameOptionNames {
    options: Vec<OptionName>,
    /// Whether the options can't be read yet, as their definitions are being generated or
    /// couldn't be read, and asking again later gets them
    pending: bool,
}

/// The world of each game the filter editor asks the options of, `(game, (apworld, version))`:
/// at the version most of the room's YAMLs were validated with, the newest of those that tie,
/// when the index still has it, and at the one the manifest has otherwise. `validated` are the
/// worlds each YAML was validated with. A game the index doesn't have, or that the manifest
/// has no version of, is left out.
fn editor_worlds(
    index: &Index,
    manifest: &Manifest,
    games: &[String],
    validated: &[Vec<(String, Version)>],
) -> Vec<(String, (String, Version))> {
    let by_game = worlds_by_game(index);
    let mut validated_counts: HashMap<(&String, &Version), usize> = HashMap::new();
    for (apworld, version) in validated.iter().flatten() {
        *validated_counts.entry((apworld, version)).or_default() += 1;
    }

    games
        .iter()
        .filter_map(|game| {
            let (apworld, world) = by_game.get(game.as_str())?;
            let most_validated = validated_counts
                .iter()
                .filter(|((name, version), _)| {
                    name == apworld && world.versions.contains_key(version)
                })
                .max_by_key(|((_, version), count)| (**count, (*version).clone()))
                .map(|((_, version), _)| (*version).clone());
            let version = match most_validated {
                Some(version) => version,
                None => manifest.resolve_from_game_name(game, index).ok()?.1,
            };
            Some((game.clone(), ((*apworld).clone(), version)))
        })
        .collect()
}

/// The options of games, for the filter editor to suggest, at the versions `editor_worlds`
/// finds. A game the lobby doesn't know has no options.
#[post("/api/room/<room_id>/review/options", data = "<data>")]
#[tracing::instrument(skip(session, ctx, data, index_manager, options_gen_queue, options_cache))]
async fn game_option_names(
    room_id: RoomId,
    data: Data<'_>,
    session: Session,
    ctx: &State<Context>,
    index_manager: &State<IndexManager>,
    options_gen_queue: &State<OptionsGenQueue>,
    options_cache: &State<OptionsCache>,
) -> ApiResult<Json<HashMap<String, GameOptionNames>>> {
    let mut conn = ctx.db_pool.get().await?;
    let room = reviewable_room(room_id, &session, &mut conn).await?;

    // Not with `read_json`, whose limit is too small for the games of a big room
    let body = read_body(data, MAX_OPTION_NAMES_BODY_KIB).await?;
    let request: OptionNamesRequest =
        serde_json::from_str(&body).map_err(|e| bad_request(anyhow!("Invalid request: {e}")))?;
    let mut games = request.games;
    if games.len() > MAX_OPTION_NAME_GAMES {
        return Err(bad_request(anyhow!(
            "Ask for at most {MAX_OPTION_NAME_GAMES} games at once"
        )));
    }
    games.sort();
    games.dedup();

    let validated = db::get_room_yaml_apworlds(room_id, &mut conn).await?;
    drop(conn);
    let base = &room.ap_version.0;

    let mut names = games
        .iter()
        .map(|game| {
            let none = GameOptionNames {
                options: vec![],
                pending: false,
            };
            (game.clone(), none)
        })
        .collect::<HashMap<_, _>>();

    // The world of each game, the lock on the index let go of before the cache is read
    let worlds = {
        let Ok(index) = index_manager.index_for(base).await else {
            return Ok(Json(names));
        };
        editor_worlds(&index, &room.settings.manifest, &games, &validated)
    };

    let mut missing = Vec::new();
    for (game, (apworld, version)) in worlds {
        match options_cache.get_names(base, &apworld, &version).await {
            Ok(Some(found)) => {
                names.insert(
                    game,
                    GameOptionNames {
                        options: found,
                        pending: false,
                    },
                );
            }
            Ok(None) => missing.push((game, (apworld, version))),
            Err(e) => {
                tracing::warn!(%apworld, %version, %e, "Couldn't read option names");
                if let Some(names) = names.get_mut(&game) {
                    names.pending = true;
                }
            }
        }
    }

    // Only what's coming is worth asking for again
    let mut without = GamesWithoutOptions::default();
    queue_missing_definitions(
        base,
        index_manager.offered_bases().await.contains(base),
        &missing,
        options_gen_queue,
        options_cache,
        &mut without,
    )
    .await;
    for game in without.generating {
        if let Some(names) = names.get_mut(&game) {
            names.pending = true;
        }
    }

    Ok(Json(names))
}

/// Everything the review tab shows: the filters, and what they flag in each YAML
#[get("/api/room/<room_id>/review")]
#[tracing::instrument(skip(session, ctx, index_manager, options_gen_queue, options_cache))]
async fn review_data(
    room_id: RoomId,
    session: Session,
    ctx: &State<Context>,
    index_manager: &State<IndexManager>,
    options_gen_queue: &State<OptionsGenQueue>,
    options_cache: &State<OptionsCache>,
) -> ApiResult<Json<ReviewData>> {
    let mut conn = ctx.db_pool.get().await?;
    let room = reviewable_room(room_id, &session, &mut conn).await?;

    let disabled_builtins = db::get_review_disabled_builtins(room_id, &mut conn).await?;
    let stored_filters = db::get_review_filters(room_id, &mut conn).await?;
    let yamls = db::get_yamls_for_room_with_owner_names(room_id, &mut conn).await?;
    let mut marks = db::get_review_marks(room_id, &mut conn)
        .await?
        .into_iter()
        .map(|mark| (mark.yaml_id, mark))
        .collect::<HashMap<_, _>>();
    let comment_counts = db::count_review_comments(room_id, &mut conn)
        .await?
        .into_iter()
        .collect::<HashMap<_, _>>();
    let guild_id = room.settings.discord_guild_id;
    let mut guild_checks = match guild_id {
        Some(_) => db::get_guild_checks(room_id, &mut conn)
            .await?
            .into_iter()
            .map(|check| (check.yaml_id, check))
            .collect::<HashMap<_, _>>(),
        None => HashMap::new(),
    };
    drop(conn);

    // Each YAML is read once, here, which tells the games filters are evaluated for and so the
    // options to look up, and is kept for the evaluation below. Reading them is too slow for
    // the async threads on a big room.
    let (yamls, prepared) = tokio::task::spawn_blocking(move || {
        let prepared = yamls
            .iter()
            .map(|(yaml, _)| prepare_yaml(yaml.current_content(), &yaml.game))
            .collect::<Vec<_>>();
        (yamls, prepared)
    })
    .await?;
    let worlds = prepared
        .iter()
        .zip(&yamls)
        .map(|(prepared, (yaml, _))| YamlGames {
            games: prepared.games(),
            validated_with: &yaml.apworlds,
        })
        .collect::<Vec<_>>();
    let (options, games_without_options) = yaml_options(
        &room,
        &worlds,
        index_manager,
        options_gen_queue,
        options_cache,
    )
    .await;
    drop(worlds);

    let builtins = builtin_rules()
        .iter()
        .map(|rule| BuiltinFilterInfo {
            id: rule.id().to_string(),
            name: rule.name().to_string(),
            description: rule.description().to_string(),
            enabled: !disabled_builtins.iter().any(|id| id == rule.id()),
        })
        .collect::<Vec<_>>();

    let (filters, parsed): (Vec<_>, Vec<_>) = stored_filters
        .into_iter()
        .map(CustomFilterInfo::parse)
        .unzip();

    let enabled_builtin_ids = builtins
        .iter()
        .filter(|b| b.enabled)
        .map(|b| b.id.clone())
        .collect::<Vec<_>>();
    // The ones that can't be read are left out, as their `error` tells the page
    let enabled_filters = filters
        .iter()
        .zip(parsed)
        .filter(|(info, _)| info.enabled)
        .filter_map(|(info, filter)| Some((info.id, filter?)))
        .collect::<Vec<_>>();

    let reviews = tokio::task::spawn_blocking(move || {
        let mut active = builtin_rules()
            .iter()
            .filter(|rule| enabled_builtin_ids.iter().any(|id| id == rule.id()))
            .map(|rule| ActiveFilter {
                id: rule.id().to_string(),
                builtin: true,
                filter: FilterRef::Builtin(rule.as_ref()),
            })
            .collect::<Vec<_>>();
        active.extend(enabled_filters.iter().map(|(id, filter)| ActiveFilter {
            id: id.to_string(),
            builtin: false,
            filter: FilterRef::Custom(filter),
        }));

        // Plando names other players by what Archipelago calls their slots
        let slot_names = compute_ap_slot_names(&Vec::from_iter(
            yamls
                .iter()
                .map(|(yaml, _)| (yaml.id, yaml.player_name.as_str())),
        ));
        let slot_name_of = |yaml: &db::Yaml| -> String {
            slot_names
                .get(&yaml.id)
                .cloned()
                .unwrap_or_else(|| yaml.player_name.clone())
        };
        let room_yamls = yamls
            .iter()
            .map(|(yaml, _)| RoomYaml {
                player_name: slot_name_of(yaml),
            })
            .collect::<Vec<_>>();

        // Each prepared YAML is let go of once it's evaluated
        yamls
            .iter()
            .zip(prepared)
            .zip(&options)
            .map(|(((yaml, owner_name), prepared), options)| {
                let sha256 = content_sha256(yaml.current_content());
                let mark = marks
                    .remove(&yaml.id)
                    .and_then(|mark| MarkInfo::new(mark, &sha256));
                let membership = guild_id.and_then(|guild_id| {
                    let check = guild_checks.remove(&yaml.id)?;
                    Some(MembershipInfo {
                        status: check.current_status(guild_id, yaml.owner_id)?,
                        checked_at: check.checked_at,
                    })
                });
                let slot_name = slot_name_of(yaml);
                YamlReview {
                    id: yaml.id,
                    player_name: yaml.player_name.clone(),
                    owner_name: owner_name.clone(),
                    owner_id: yaml.owner_id.to_string(),
                    uploaded_at: yaml.created_at,
                    evaluation: evaluate_prepared(
                        prepared,
                        &slot_name,
                        &active,
                        options,
                        yaml.location_counts.as_ref().map(|counts| &counts.0),
                        &room_yamls,
                    ),
                    slot_name,
                    content_sha256: sha256,
                    mark,
                    comment_count: comment_counts.get(&yaml.id).copied().unwrap_or(0),
                    membership,
                    location_counts: yaml.location_counts.as_ref().map(|counts| counts.0.clone()),
                }
            })
            .collect::<Vec<_>>()
    })
    .await?;

    Ok(Json(ReviewData {
        builtins,
        filters,
        yamls: reviews,
        games_without_options,
        checks_membership: guild_id.is_some(),
    }))
}

#[derive(Serialize)]
struct YamlStatus {
    id: YamlId,
    /// For the page to tell a YAML that was edited since it ran the filters on it
    content_sha256: String,
    mark: Option<MarkInfo>,
    comment_count: i64,
}

#[derive(Serialize)]
struct ReviewStatusData {
    yamls: Vec<YamlStatus>,
}

/// What reviewers made of each YAML and how much they said about it, without running the
/// filters: what the page reloads after a mark or a comment, which can't change what the
/// filters flag. The YAMLs are those of `review_data`, in the same order.
#[get("/api/room/<room_id>/review/status")]
#[tracing::instrument(skip(session, ctx))]
async fn review_status(
    room_id: RoomId,
    session: Session,
    ctx: &State<Context>,
) -> ApiResult<Json<ReviewStatusData>> {
    let mut conn = ctx.db_pool.get().await?;
    reviewable_room(room_id, &session, &mut conn).await?;

    let hashes = db::get_yaml_content_sha256s(room_id, &mut conn).await?;
    let mut marks = db::get_review_marks(room_id, &mut conn)
        .await?
        .into_iter()
        .map(|mark| (mark.yaml_id, mark))
        .collect::<HashMap<_, _>>();
    let comment_counts = db::count_review_comments(room_id, &mut conn)
        .await?
        .into_iter()
        .collect::<HashMap<_, _>>();

    let yamls = hashes
        .into_iter()
        .map(|(id, sha256)| YamlStatus {
            id,
            mark: marks
                .remove(&id)
                .and_then(|mark| MarkInfo::new(mark, &sha256)),
            content_sha256: sha256,
            comment_count: comment_counts.get(&id).copied().unwrap_or(0),
        })
        .collect();

    Ok(Json(ReviewStatusData { yamls }))
}

#[post("/api/room/<room_id>/review/filters", data = "<data>")]
#[tracing::instrument(skip(session, ctx, data))]
async fn create_filter(
    room_id: RoomId,
    session: Session,
    data: Data<'_>,
    ctx: &State<Context>,
) -> ApiResult<Json<CustomFilterInfo>> {
    let mut conn = ctx.db_pool.get().await?;
    reviewable_room(room_id, &session, &mut conn).await?;
    room_for_filters(room_id, &mut conn).await?;
    let filter = read_filter(data).await?;

    add_filters(room_id, vec![filter], &session, &mut conn)
        .await?
        .pop()
        .ok_or_else(|| anyhow!("The filter wasn't added").into())
        .map(Json)
}

async fn add_filters(
    room_id: RoomId,
    filters: Vec<Filter>,
    session: &Session,
    conn: &mut diesel_async::AsyncPgConnection,
) -> ApiResult<Vec<CustomFilterInfo>> {
    // Again, the room may have filled up in the meantime
    let room_for = room_for_filters(room_id, conn).await?;
    if filters.len() > room_for {
        return Err(bad_request(anyhow!(
            "Only {room_for} more filters fit in the room, a room can't have more than {MAX_FILTERS_PER_ROOM}"
        )));
    }

    let values = filters
        .iter()
        .map(filter_to_db)
        .collect::<ApiResult<Vec<_>>>()?;
    let (user_id, name) = editor(session, conn).await?;
    let editor = ReviewEditor {
        user_id,
        name: &name,
    };

    Ok(db::add_review_filters(room_id, values, &editor, conn)
        .await?
        .into_iter()
        .map(CustomFilterInfo::from)
        .collect())
}

#[put("/api/room/<room_id>/review/filters/<filter_id>", data = "<data>")]
#[tracing::instrument(skip(session, ctx, data))]
async fn update_filter(
    room_id: RoomId,
    filter_id: i32,
    session: Session,
    data: Data<'_>,
    ctx: &State<Context>,
) -> ApiResult<Json<CustomFilterInfo>> {
    let mut conn = ctx.db_pool.get().await?;
    reviewable_room(room_id, &session, &mut conn).await?;
    let filter = read_filter(data).await?;

    let (user_id, name) = editor(&session, &mut conn).await?;
    let editor = ReviewEditor {
        user_id,
        name: &name,
    };
    let updated = db::update_review_filter(
        room_id,
        filter_id,
        filter_to_db(&filter)?,
        &editor,
        &mut conn,
    )
    .await?
    .ok_or_else(|| not_found("filter"))?;

    Ok(Json(updated.into()))
}

#[derive(Deserialize)]
struct EnabledRequest {
    enabled: bool,
}

#[put(
    "/api/room/<room_id>/review/filters/<filter_id>/enabled",
    data = "<data>"
)]
#[tracing::instrument(skip(session, ctx, data))]
async fn set_filter_enabled(
    room_id: RoomId,
    filter_id: i32,
    session: Session,
    data: Data<'_>,
    ctx: &State<Context>,
) -> ApiResult<()> {
    let request: EnabledRequest = read_json(data).await?;
    let mut conn = ctx.db_pool.get().await?;
    reviewable_room(room_id, &session, &mut conn).await?;

    if !db::set_review_filter_enabled(room_id, filter_id, request.enabled, &mut conn).await? {
        return Err(not_found("filter"));
    }
    Ok(())
}

#[delete("/api/room/<room_id>/review/filters/<filter_id>")]
#[tracing::instrument(skip(session, ctx))]
async fn delete_filter(
    room_id: RoomId,
    filter_id: i32,
    session: Session,
    ctx: &State<Context>,
) -> ApiResult<()> {
    let mut conn = ctx.db_pool.get().await?;
    reviewable_room(room_id, &session, &mut conn).await?;

    if !db::delete_review_filter(room_id, filter_id, &mut conn).await? {
        return Err(not_found("filter"));
    }
    Ok(())
}

/// Takes the IDs of every one of the room's filters, in their new order
#[put("/api/room/<room_id>/review/filter-order", data = "<data>")]
#[tracing::instrument(skip(session, ctx, data))]
async fn reorder_filters(
    room_id: RoomId,
    session: Session,
    data: Data<'_>,
    ctx: &State<Context>,
) -> ApiResult<()> {
    let filter_ids: Vec<i32> = read_json(data).await?;
    let mut conn = ctx.db_pool.get().await?;
    reviewable_room(room_id, &session, &mut conn).await?;

    db::reorder_review_filters(room_id, filter_ids, &mut conn)
        .await
        .status(Status::Conflict)?;
    Ok(())
}

#[put(
    "/api/room/<room_id>/review/builtins/<builtin_id>/enabled",
    data = "<data>"
)]
#[tracing::instrument(skip(session, ctx, data))]
async fn set_builtin_enabled(
    room_id: RoomId,
    builtin_id: &str,
    session: Session,
    data: Data<'_>,
    ctx: &State<Context>,
) -> ApiResult<()> {
    let request: EnabledRequest = read_json(data).await?;
    if !builtin_rules().iter().any(|rule| rule.id() == builtin_id) {
        return Err(ApiError {
            error: anyhow!("There's no builtin filter called {builtin_id}"),
            status: Status::NotFound,
        });
    }

    let mut conn = ctx.db_pool.get().await?;
    reviewable_room(room_id, &session, &mut conn).await?;

    db::set_review_builtin_enabled(room_id, builtin_id, request.enabled, &mut conn).await?;
    Ok(())
}

#[derive(rocket::Responder)]
#[response(content_type = "json")]
struct JsonDownload {
    body: String,
    disposition: Header<'static>,
}

impl JsonDownload {
    fn new(value: &impl Serialize, file_name: &str) -> ApiResult<Self> {
        Ok(Self {
            body: serde_json::to_string_pretty(value)?,
            disposition: Header::new(
                CONTENT_DISPOSITION.as_str(),
                format!("attachment; filename=\"{file_name}\""),
            ),
        })
    }
}

/// A file name made of a filter's name, which is also what a builtin file would be called
fn file_stem(name: &str) -> String {
    let mut stem = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            stem.push(c.to_ascii_lowercase());
        } else if !stem.is_empty() && !stem.ends_with('_') {
            stem.push('_');
        }
    }
    let stem = stem.trim_end_matches('_');
    if stem.is_empty() {
        "filter".to_string()
    } else {
        stem.to_string()
    }
}

/// The room's filters, in the format `import_filters` takes
#[get("/api/room/<room_id>/review/export")]
#[tracing::instrument(skip(session, ctx))]
async fn export_filters(
    room_id: RoomId,
    session: Session,
    ctx: &State<Context>,
) -> ApiResult<JsonDownload> {
    let mut conn = ctx.db_pool.get().await?;
    let room = reviewable_room(room_id, &session, &mut conn).await?;

    let filters = db::get_review_filters(room_id, &mut conn)
        .await?
        .into_iter()
        .filter_map(|f| serde_json::from_value::<Filter>(f.filter).ok())
        .collect::<Vec<_>>();

    JsonDownload::new(
        &FilterExport::new(filters),
        &format!("{}_review_filters.json", file_stem(&room.settings.name)),
    )
}

/// One filter, in the format of the builtin files
#[get("/api/room/<room_id>/review/filters/<filter_id>/export")]
#[tracing::instrument(skip(session, ctx))]
async fn export_filter(
    room_id: RoomId,
    filter_id: i32,
    session: Session,
    ctx: &State<Context>,
) -> ApiResult<JsonDownload> {
    let mut conn = ctx.db_pool.get().await?;
    reviewable_room(room_id, &session, &mut conn).await?;

    let stored = db::get_review_filter(room_id, filter_id, &mut conn)
        .await?
        .ok_or_else(|| not_found("filter"))?;
    let filter = serde_json::from_value::<Filter>(stored.filter)
        .map_err(|e| bad_request(anyhow!("This filter can't be read: {e}")))?;

    JsonDownload::new(&filter, &format!("{}.json", file_stem(&filter.rule.name)))
}

/// Adds filters after the room's own: an export, one filter, or a list of them. Nothing is
/// added unless every filter is valid.
#[post("/api/room/<room_id>/review/import", data = "<data>")]
#[tracing::instrument(skip(session, ctx, data))]
async fn import_filters(
    room_id: RoomId,
    session: Session,
    data: Data<'_>,
    ctx: &State<Context>,
) -> ApiResult<Json<Vec<CustomFilterInfo>>> {
    let mut conn = ctx.db_pool.get().await?;
    reviewable_room(room_id, &session, &mut conn).await?;
    let room_for = room_for_filters(room_id, &mut conn).await?;

    let body = read_body(data, MAX_IMPORT_BODY_KIB).await?;
    // Counted before they're validated, which compiles their regexes
    let filters = tokio::task::spawn_blocking(move || {
        review_filters::parse_import(&body, room_for).map_err(|e| bad_request(anyhow!(e)))
    })
    .await??;
    if filters.is_empty() {
        return Err(bad_request(anyhow!("There are no filters in this file")));
    }

    Ok(Json(
        add_filters(room_id, filters, &session, &mut conn).await?,
    ))
}

/// What a mark remembers of the YAML's content, to tell whether it changed since.
/// `db::get_yaml_content_sha256s` works out the same hash in SQL, and the two must agree.
fn content_sha256(content: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(content.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The YAML, if it's in the room
async fn yaml_in_room(
    room_id: RoomId,
    yaml_id: YamlId,
    conn: &mut diesel_async::AsyncPgConnection,
) -> ApiResult<db::Yaml> {
    db::get_yaml_in_room(room_id, yaml_id, conn)
        .await
        .map_err(|_| not_found("YAML"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkRequest {
    /// `null` takes the mark away. It has to be there: a request that leaves it out by
    /// mistake shouldn't take a mark away.
    #[serde(deserialize_with = "Option::deserialize")]
    status: Option<ReviewStatus>,
    /// The `content_sha256` of the YAML as the page that marks it has it, so that what's
    /// marked is what the reviewer looked at. Needed to mark, not to take a mark away.
    #[serde(default)]
    content_sha256: Option<String>,
}

#[put("/api/room/<room_id>/review/yamls/<yaml_id>/mark", data = "<data>")]
#[tracing::instrument(skip(session, ctx, data))]
async fn set_mark(
    room_id: RoomId,
    yaml_id: YamlId,
    session: Session,
    data: Data<'_>,
    ctx: &State<Context>,
) -> ApiResult<()> {
    let request: MarkRequest = read_json(data).await?;
    let mut conn = ctx.db_pool.get().await?;
    reviewable_room(room_id, &session, &mut conn).await?;
    let yaml = yaml_in_room(room_id, yaml_id, &mut conn).await?;

    let current_sha256 = content_sha256(yaml.current_content());
    if request.status.is_some() {
        let Some(seen_sha256) = &request.content_sha256 else {
            return Err(bad_request(anyhow!(
                "Say which version of the YAML is marked, with content_sha256"
            )));
        };
        if *seen_sha256 != current_sha256 {
            return Err(ApiError {
                error: anyhow!(
                    "The YAML changed since the page was loaded. Have a look at it again before marking it."
                ),
                status: Status::Conflict,
            });
        }
    }

    let (user_id, name) = editor(&session, &mut conn).await?;
    let editor = ReviewEditor {
        user_id,
        name: &name,
    };
    db::set_review_mark(
        room_id,
        yaml_id,
        request.status,
        &current_sha256,
        &editor,
        &mut conn,
    )
    .await?;
    Ok(())
}

/// How long a comment can be, in characters
const MAX_COMMENT_LEN: usize = 5000;

/// How many comments a YAML can have
const MAX_COMMENTS_PER_YAML: usize = 200;

#[derive(Serialize)]
struct CommentInfo {
    id: i32,
    author_name: String,
    content: String,
    created_at: NaiveDateTime,
    edited_at: Option<NaiveDateTime>,
    can_edit: bool,
    can_delete: bool,
}

/// Who can do what with a comment: its author edits and deletes it, the room's owner and
/// admins can delete it too
struct CommentRights {
    user_id: i64,
    moderates: bool,
}

impl CommentRights {
    fn new(session: &Session, room: &Room, user_id: i64) -> Self {
        Self {
            user_id,
            moderates: session.is_admin || session.user_id == Some(room.settings.author_id),
        }
    }

    fn info(&self, comment: db::ReviewComment) -> CommentInfo {
        let can_edit = comment.author_id == self.user_id;
        CommentInfo {
            id: comment.id,
            author_name: comment.author_name,
            content: comment.content,
            created_at: comment.created_at,
            edited_at: comment.edited_at,
            can_edit,
            can_delete: can_edit || self.moderates,
        }
    }
}

#[derive(Deserialize)]
struct CommentRequest {
    content: String,
}

fn comment_content(request: &CommentRequest) -> ApiResult<&str> {
    let content = request.content.trim();
    if content.is_empty() {
        return Err(bad_request(anyhow!("A comment can't be empty")));
    }
    if content.chars().count() > MAX_COMMENT_LEN {
        return Err(bad_request(anyhow!(
            "A comment can't be longer than {MAX_COMMENT_LEN} characters"
        )));
    }
    Ok(content)
}

#[get("/api/room/<room_id>/review/yamls/<yaml_id>/comments")]
#[tracing::instrument(skip(session, ctx))]
async fn list_comments(
    room_id: RoomId,
    yaml_id: YamlId,
    session: Session,
    ctx: &State<Context>,
) -> ApiResult<Json<Vec<CommentInfo>>> {
    let mut conn = ctx.db_pool.get().await?;
    let room = reviewable_room(room_id, &session, &mut conn).await?;
    yaml_in_room(room_id, yaml_id, &mut conn).await?;

    let (user_id, _) = editor(&session, &mut conn).await?;
    let rights = CommentRights::new(&session, &room, user_id);
    Ok(Json(
        db::get_review_comments(room_id, yaml_id, &mut conn)
            .await?
            .into_iter()
            .map(|comment| rights.info(comment))
            .collect(),
    ))
}

#[post("/api/room/<room_id>/review/yamls/<yaml_id>/comments", data = "<data>")]
#[tracing::instrument(skip(session, ctx, data))]
async fn add_comment(
    room_id: RoomId,
    yaml_id: YamlId,
    session: Session,
    data: Data<'_>,
    ctx: &State<Context>,
) -> ApiResult<Json<CommentInfo>> {
    let request: CommentRequest = read_json(data).await?;
    let content = comment_content(&request)?;

    let mut conn = ctx.db_pool.get().await?;
    let room = reviewable_room(room_id, &session, &mut conn).await?;
    yaml_in_room(room_id, yaml_id, &mut conn).await?;

    let existing = db::count_yaml_review_comments(room_id, yaml_id, &mut conn).await? as usize;
    if existing >= MAX_COMMENTS_PER_YAML {
        return Err(bad_request(anyhow!(
            "A YAML can't have more than {MAX_COMMENTS_PER_YAML} comments"
        )));
    }

    let (user_id, name) = editor(&session, &mut conn).await?;
    let editor = ReviewEditor {
        user_id,
        name: &name,
    };
    let comment = db::add_review_comment(room_id, yaml_id, content, &editor, &mut conn).await?;
    Ok(Json(
        CommentRights::new(&session, &room, user_id).info(comment),
    ))
}

#[put("/api/room/<room_id>/review/comments/<comment_id>", data = "<data>")]
#[tracing::instrument(skip(session, ctx, data))]
async fn update_comment(
    room_id: RoomId,
    comment_id: i32,
    session: Session,
    data: Data<'_>,
    ctx: &State<Context>,
) -> ApiResult<Json<CommentInfo>> {
    let request: CommentRequest = read_json(data).await?;
    let content = comment_content(&request)?;

    let mut conn = ctx.db_pool.get().await?;
    let room = reviewable_room(room_id, &session, &mut conn).await?;
    let (user_id, _) = editor(&session, &mut conn).await?;
    let rights = CommentRights::new(&session, &room, user_id);

    let comment = db::get_review_comment(room_id, comment_id, &mut conn)
        .await?
        .ok_or_else(|| not_found("comment"))?;
    if !rights.info(comment).can_edit {
        return Err(ApiError {
            error: anyhow!("Only the author of a comment can edit it"),
            status: Status::Forbidden,
        });
    }

    let comment = db::update_review_comment(room_id, comment_id, content, &mut conn)
        .await?
        .ok_or_else(|| not_found("comment"))?;
    Ok(Json(rights.info(comment)))
}

#[delete("/api/room/<room_id>/review/comments/<comment_id>")]
#[tracing::instrument(skip(session, ctx))]
async fn delete_comment(
    room_id: RoomId,
    comment_id: i32,
    session: Session,
    ctx: &State<Context>,
) -> ApiResult<()> {
    let mut conn = ctx.db_pool.get().await?;
    let room = reviewable_room(room_id, &session, &mut conn).await?;
    let (user_id, _) = editor(&session, &mut conn).await?;

    let comment = db::get_review_comment(room_id, comment_id, &mut conn)
        .await?
        .ok_or_else(|| not_found("comment"))?;
    if !CommentRights::new(&session, &room, user_id)
        .info(comment)
        .can_delete
    {
        return Err(ApiError {
            error: anyhow!("Only the author of a comment, or the room's owner, can delete it"),
            status: Status::Forbidden,
        });
    }

    db::delete_review_comment(room_id, comment_id, &mut conn).await?;
    Ok(())
}

pub fn routes() -> Vec<rocket::Route> {
    rocket::routes![
        set_mark,
        list_comments,
        add_comment,
        update_comment,
        delete_comment,
        review_page,
        review_data,
        review_status,
        game_option_names,
        create_filter,
        update_filter,
        set_filter_enabled,
        delete_filter,
        reorder_filters,
        set_builtin_enabled,
        export_filters,
        export_filter,
        import_filters,
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use apwm::{Index, Manifest, VersionReq, World, WorldOrigin};
    use semver::Version;

    use super::{
        editor_worlds, file_stem, queue_missing_definitions, yaml_worlds, CustomFilterInfo,
        GamesWithoutOptions, YamlGames,
    };
    use crate::db::{ReviewFilter, RoomId};
    use crate::jobs::OptionsGenQueue;
    use crate::test_utils::{redis_pool, start_valkey};
    use crate::views::options_gen::OptionsCache;

    fn stored(filter: serde_json::Value) -> ReviewFilter {
        ReviewFilter {
            id: 1,
            room_id: RoomId::new_v4(),
            filter,
            position: 0,
            enabled: true,
            last_edited_by: 1,
            last_edited_by_name: "Reviewer".into(),
            last_edited_at: chrono::DateTime::UNIX_EPOCH.naive_utc(),
        }
    }

    #[test]
    fn test_custom_filter_info_parses_once_for_both() {
        let readable = serde_json::json!({
            "name": "Death link",
            "then": {"type": "check", "path": "death_link", "check": {"type": "exists"}},
            "severity": "info",
        });
        let (info, filter) = CustomFilterInfo::parse(stored(readable.clone()));
        assert!(info.error.is_none());
        assert_eq!(info.filter, readable);
        assert_eq!(filter.unwrap().rule.name, "Death link");

        let unreadable = serde_json::json!({"name": "Old shape", "rule": "gone"});
        let (info, filter) = CustomFilterInfo::parse(stored(unreadable.clone()));
        assert!(info.error.is_some());
        assert_eq!(info.filter, unreadable);
        assert!(filter.is_none());
    }

    #[test]
    fn test_file_stem() {
        assert_eq!(file_stem("Death link"), "death_link");
        assert_eq!(
            file_stem("  No cross-player plando! "),
            "no_cross_player_plando"
        );
        assert_eq!(file_stem("Héllo wörld"), "h_llo_w_rld");
        assert_eq!(file_stem("!!!"), "filter");
    }

    fn version(v: &str) -> Version {
        v.parse().unwrap()
    }

    /// Alpha at 1.0.0 and 2.0.0, Beta at 1.0.0, and Gamma at 1.0.0, which `manifest` disables
    fn index() -> Index {
        let world = |name: &str, versions: &[&str]| World {
            path: "index".into(),
            name: name.to_string(),
            display_name: name.to_string(),
            default_url: None,
            default_version: VersionReq::Latest,
            home: None,
            versions: versions
                .iter()
                .map(|v| (version(v), WorldOrigin::Default))
                .collect(),
            disabled: false,
            supported: true,
            tags: vec![],
        };
        Index {
            path: "index.toml".into(),
            archipelago_repo: "https://example.invalid".parse().unwrap(),
            archipelago_version: version("0.6.7"),
            index_homepage: String::new(),
            index_dir: "index".into(),
            worlds: BTreeMap::from([
                ("alpha".to_string(), world("Alpha", &["1.0.0", "2.0.0"])),
                ("beta".to_string(), world("Beta", &["1.0.0"])),
                ("gamma".to_string(), world("Gamma", &["1.0.0"])),
            ]),
        }
    }

    fn manifest() -> Manifest {
        let mut manifest = Manifest::new();
        manifest.add_version_req("gamma", VersionReq::Disabled);
        manifest
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn test_yaml_worlds_prefer_the_validated_version() {
        let games = [
            strings(&["Alpha", "Beta"]),
            strings(&["Alpha"]),
            strings(&["Gamma", "Unknown"]),
        ];
        let validated = [
            vec![("alpha".to_string(), version("1.0.0"))],
            // A version the index no longer has
            vec![("alpha".to_string(), version("0.5.0"))],
            vec![],
        ];
        let yamls = games
            .iter()
            .zip(&validated)
            .map(|(games, validated)| YamlGames {
                games,
                validated_with: validated,
            })
            .collect::<Vec<_>>();

        let mut without = GamesWithoutOptions::default();
        let worlds = yaml_worlds(&index(), &manifest(), &yamls, &mut without);

        let world = |game: &str, apworld: &str, v: &str| {
            (game.to_string(), apworld.to_string(), version(v))
        };
        assert_eq!(
            worlds,
            vec![
                // Validated with Alpha 1.0.0, and Beta at the manifest's version, the latest
                vec![
                    world("Alpha", "alpha", "1.0.0"),
                    world("Beta", "beta", "1.0.0")
                ],
                // At the manifest's version, as the index no longer has the validated one
                vec![world("Alpha", "alpha", "2.0.0")],
                vec![],
            ]
        );
        assert_eq!(without.disabled, strings(&["Gamma"]));
        assert_eq!(without.unknown, strings(&["Unknown"]));
    }

    #[test]
    fn test_editor_worlds_take_the_version_most_yamls_were_validated_with() {
        let validated = |versions: &[&str]| {
            versions
                .iter()
                .map(|v| vec![("alpha".to_string(), version(v))])
                .collect::<Vec<_>>()
        };
        let games = strings(&["Alpha", "Beta", "Gamma", "Unknown"]);
        let alpha_at = |versions: &[&str]| {
            editor_worlds(&index(), &manifest(), &games, &validated(versions))
                .into_iter()
                .find(|(game, _)| game == "Alpha")
                .map(|(_, (_, version))| version)
        };

        // The most, and of those the newest
        assert_eq!(
            alpha_at(&["1.0.0", "1.0.0", "2.0.0"]),
            Some(version("1.0.0"))
        );
        assert_eq!(alpha_at(&["1.0.0", "2.0.0"]), Some(version("2.0.0")));
        // Not a version the index no longer has, however many there are of it
        assert_eq!(
            alpha_at(&["0.5.0", "0.5.0", "0.5.0", "1.0.0"]),
            Some(version("1.0.0"))
        );
        // The manifest's without any
        assert_eq!(alpha_at(&[]), Some(version("2.0.0")));

        // A game the index doesn't have, or the manifest disables, is left out
        let worlds = editor_worlds(&index(), &manifest(), &games, &[]);
        let found: Vec<_> = worlds.iter().map(|(game, _)| game.as_str()).collect();
        assert_eq!(found, ["Alpha", "Beta"]);
    }

    #[rocket::async_test]
    async fn test_queue_missing_definitions() {
        let valkey = start_valkey();
        let base = version("0.6.7");
        let cache = OptionsCache::new(redis_pool(&valkey), base.clone());
        let queue = OptionsGenQueue::builder("options_gen")
            .with_default_partition("0.6.7")
            .build(&valkey.url())
            .await
            .unwrap();
        let scheduled = || async { queue.get_stats().await.unwrap().jobs_scheduled };
        let alpha = ("Alpha".to_string(), ("alpha".to_string(), version("1.0.0")));
        let beta = ("Beta".to_string(), ("beta".to_string(), version("1.0.0")));
        let missing = [alpha.clone(), beta.clone()];

        // No worker serves the base: nothing is queued
        let mut without = GamesWithoutOptions::default();
        queue_missing_definitions(&base, false, &missing, &queue, &cache, &mut without).await;
        assert_eq!(without.unsupported_version, strings(&["Alpha", "Beta"]));
        assert!(without.generating.is_empty());
        assert_eq!(scheduled().await, 0);

        // Beta's generation failed lately, Alpha's gets queued
        cache
            .mark_generation_failed(&base, "beta", &version("1.0.0"))
            .await
            .unwrap();
        let mut without = GamesWithoutOptions::default();
        queue_missing_definitions(&base, true, &missing, &queue, &cache, &mut without).await;
        assert_eq!(without.generating, strings(&["Alpha"]));
        assert_eq!(without.failed, strings(&["Beta"]));
        assert_eq!(scheduled().await, 1);

        // A later load finds Alpha queued, and doesn't queue it again
        let mut without = GamesWithoutOptions::default();
        queue_missing_definitions(&base, true, &[alpha], &queue, &cache, &mut without).await;
        assert_eq!(without.generating, strings(&["Alpha"]));
        assert_eq!(scheduled().await, 1);
    }
}
