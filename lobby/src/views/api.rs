use std::collections::{HashMap, HashSet};

use anyhow::anyhow;
use chrono::{NaiveDateTime, Utc};
use once_cell::sync::Lazy;
use regex::Regex;
use rocket::{delete, get, http::Status, post, put, routes, serde::json::Json, State};
use serde::{Deserialize, Serialize};

use crate::{
    db::{self, ApVersion, BundleId, Json as DbJson, RoomId, Yaml, YamlId},
    error::{ApiError, ApiResult, WithContext, WithStatus},
    index_manager::IndexManager,
    jobs::{OptionsGenQueue, YamlValidationQueue},
    session::LoggedInSession,
    views::options_gen::OptionsCache,
    yaml::{queue_yaml_validation, YamlValidationJobResult},
};
use crate::{
    generation::get_slots, utils::attachment, views::YamlContent, yaml::compute_ap_slot_names,
};
use crate::{
    jobs::GenerationOutDir,
    session::{AdminSession, ChangesData, Session},
    Context,
};

#[derive(Serialize)]
pub struct YamlInfo {
    id: YamlId,
    /// The `name` of the YAML, as written
    player_name: String,
    /// The name Archipelago gives the slot when it generates the room as it stands: with
    /// `{number}` and the like filled in, and cut to 16 characters. Not a name a trigger in the
    /// YAML gives it instead.
    slot_name: String,
    discord_handle: String,
    discord_id: i64,
    game: String,
    slot_number: usize,
    has_patch: bool,
    created_at: NaiveDateTime,
    /// How many locations the YAML has in each game it can roll, as validation counted them.
    /// Null when it wasn't counted.
    location_counts: Option<db::LocationCounts>,
}

#[derive(Serialize)]
pub struct SlotPasswordInfo {
    slot_number: usize,
    player_name: String,
    password: Option<String>,
}

#[derive(Deserialize)]
pub struct SetPasswordRequest {
    password: Option<String>,
}

#[derive(Serialize)]
pub struct RoomServerInfo {
    host: String,
    port: i32,
}

#[derive(Serialize)]
pub struct RoomInfo {
    id: RoomId,
    name: String,
    close_date: NaiveDateTime,
    description: String,
    locked: bool,
    author_id: i64,
    /// The Archipelago version the room is on. `/api/games` takes it as its `base`.
    ap_version: ApVersion,
    yamls: Vec<YamlInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_info: Option<RoomServerInfo>,
    /// Omitted unless the caller may see it (admin token, the room's author, or a user with a YAML
    /// in the room), and omitted when the organizer hasn't set one.
    #[serde(skip_serializing_if = "Option::is_none")]
    room_url: Option<String>,
}

#[derive(Serialize)]
pub struct RoomListEntry {
    id: RoomId,
    name: String,
    description: String,
    close_date: i64,
    locked: bool,
    author_id: i64,
    ap_version: ApVersion,
    hashtags: Vec<String>,
    room_url: String,
}

#[derive(Serialize)]
pub struct RoomListResponse {
    rooms: Vec<RoomListEntry>,
}

fn extract_hashtags(text: &str) -> Vec<String> {
    static RE_HASHTAG: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"(?:^|[^A-Za-z0-9/])#(\w+)").unwrap());

    let mut seen = HashSet::new();
    RE_HASHTAG
        .captures_iter(text)
        .map(|captures| captures[1].to_lowercase())
        .filter(|tag| seen.insert(tag.clone()))
        .collect()
}

/// Upper bound on `?closed_within=`, in seconds. Client-supplied, so bound it: nobody should be
/// able to ask for the whole room history through this endpoint.
const MAX_CLOSED_WITHIN: u32 = 7 * 24 * 60 * 60;

/// Lists open rooms, and — with `?closed_within=<seconds>` — rooms that closed within that window.
/// The window is clamped to [`MAX_CLOSED_WITHIN`]; omitted or `0` means open rooms only.
#[get("/rooms?<closed_within>")]
#[tracing::instrument(skip(_session, ctx))]
pub(crate) async fn list_open_rooms(
    _session: AdminSession,
    closed_within: Option<u32>,
    ctx: &State<Context>,
) -> ApiResult<Json<RoomListResponse>> {
    let mut conn = ctx.db_pool.get().await?;

    let open_state = match closed_within.unwrap_or(0).min(MAX_CLOSED_WITHIN) {
        0 => db::OpenState::Open,
        secs => db::OpenState::OpenOrClosedWithin(secs.into()),
    };

    let (rooms, _) = db::list_rooms(
        db::RoomFilter::default().with_open_state(open_state),
        None,
        &mut conn,
    )
    .await?;

    let rooms = rooms
        .into_iter()
        .map(|room| RoomListEntry {
            id: room.id,
            name: room.settings.name,
            hashtags: extract_hashtags(&room.settings.description),
            description: room.settings.description,
            close_date: room.settings.close_date.and_utc().timestamp(),
            locked: room.settings.locked,
            author_id: room.settings.author_id,
            ap_version: room.ap_version,
            room_url: room.settings.room_url,
        })
        .collect();

    Ok(Json(RoomListResponse { rooms }))
}

/// How many YAMLs `GET /api/guild_checks` lists when not asked for a number
const DEFAULT_GUILD_CHECKS: i64 = 500;

/// How many YAMLs `GET /api/guild_checks` lists at most, and `POST /api/guild_checks` takes the
/// results of
const MAX_GUILD_CHECKS: i64 = 1000;

#[derive(Serialize)]
pub struct PendingGuildChecksResponse {
    checks: Vec<db::PendingGuildCheck>,
}

/// The YAMLs whose owners the Discord bot is asked to check against their room's Discord server,
/// see `db::get_pending_guild_checks`. The bot sends what it found to `POST /api/guild_checks`.
#[get("/guild_checks?<limit>")]
#[tracing::instrument(skip(_session, ctx))]
pub(crate) async fn pending_guild_checks(
    _session: AdminSession,
    limit: Option<i64>,
    ctx: &State<Context>,
) -> ApiResult<Json<PendingGuildChecksResponse>> {
    let limit = limit
        .unwrap_or(DEFAULT_GUILD_CHECKS)
        .clamp(1, MAX_GUILD_CHECKS);
    let mut conn = ctx.db_pool.get().await?;
    let checks = db::get_pending_guild_checks(limit, &mut conn).await?;

    Ok(Json(PendingGuildChecksResponse { checks }))
}

#[derive(Deserialize)]
pub struct GuildCheckResultsRequest {
    results: Vec<db::GuildCheckResult>,
}

#[derive(Serialize)]
pub struct GuildCheckResultsResponse {
    /// Results for YAMLs that were deleted since they were listed aren't stored
    stored: usize,
}

/// What the Discord bot found about the owners of YAMLs `GET /api/guild_checks` listed. Each
/// result repeats the `guild_id` and `owner_id` it was listed with: a result about a server
/// or an owner the YAML no longer has is stored, but doesn't count, and the YAML is listed
/// again.
#[post("/guild_checks", data = "<request>")]
#[tracing::instrument(skip(_session, request, ctx))]
pub(crate) async fn record_guild_checks(
    _session: AdminSession,
    request: Json<GuildCheckResultsRequest>,
    ctx: &State<Context>,
) -> ApiResult<Json<GuildCheckResultsResponse>> {
    if request.results.len() > MAX_GUILD_CHECKS as usize {
        return Err(ApiError {
            error: anyhow!("At most {MAX_GUILD_CHECKS} results can be sent at once"),
            status: Status::BadRequest,
        });
    }

    let mut conn = ctx.db_pool.get().await?;
    let stored = db::record_guild_checks(&request.results, &mut conn).await?;

    Ok(Json(GuildCheckResultsResponse { stored }))
}

#[get("/room/<room_id>")]
#[tracing::instrument(skip(session, ctx))]
pub(crate) async fn room_info(
    room_id: RoomId,
    session: LoggedInSession,
    ctx: &State<Context>,
) -> ApiResult<Json<RoomInfo>> {
    let mut conn = ctx.db_pool.get().await?;

    let (room, room_server_info) = db::get_room_with_info(room_id, &mut conn)
        .await
        .context("Couldn't find the room")
        .status(Status::NotFound)?;

    let yamls = db::get_yamls_for_room_with_author_names(room_id, &mut conn).await?;
    let names = Vec::from_iter(yamls.iter().map(|(y, _)| (y.id, y.player_name.as_str())));
    let slot_map: HashMap<YamlId, usize> = get_slots(&names)
        .iter()
        .enumerate()
        .map(|(index, (_, id))| (*id, index))
        .collect();
    let mut slot_names = compute_ap_slot_names(&names);

    // Same rule as the room page (`views/room/main.rs`): the room URL is visible to an admin (which
    // includes an `X-Api-Key` caller), to the room's author, and to anyone with a YAML in the room.
    // An admin-token session has no `user_id`, so don't go through `session.user_id()` here.
    let is_my_room = session.0.is_admin || session.0.user_id == Some(room.settings.author_id);
    let user_has_yaml = yamls
        .iter()
        .any(|(yaml, _)| Some(yaml.owner_id) == session.0.user_id);
    let can_see_room_url = is_my_room || user_has_yaml;

    Ok(Json(RoomInfo {
        id: room.id,
        name: room.settings.name,
        close_date: room.settings.close_date,
        description: room.settings.description,
        locked: room.settings.locked,
        author_id: room.settings.author_id,
        ap_version: room.ap_version,
        yamls: yamls
            .into_iter()
            .map(|(yaml, discord_handle)| YamlInfo {
                id: yaml.id,
                slot_name: slot_names.remove(&yaml.id).unwrap_or_default(),
                player_name: yaml.player_name,
                discord_id: yaml.owner_id,
                discord_handle,
                game: yaml.game,
                slot_number: *slot_map.get(&yaml.id).unwrap() + 1,
                has_patch: yaml.patch.is_some(),
                created_at: yaml.created_at,
                location_counts: yaml.location_counts.map(|counts| counts.0),
            })
            .collect(),
        server_info: room_server_info.map(|info| RoomServerInfo {
            host: info.host,
            port: info.port,
        }),
        room_url: Some(room.settings.room_url).filter(|url| can_see_room_url && !url.is_empty()),
    }))
}

#[get("/room/<room_id>/download/<yaml_id>")]
#[tracing::instrument(skip(ctx))]
pub(crate) async fn download_yaml<'a>(
    room_id: RoomId,
    yaml_id: YamlId,
    ctx: &State<Context>,
) -> ApiResult<YamlContent<'a>> {
    let mut conn = ctx.db_pool.get().await?;

    let yaml = db::get_yaml_in_room(room_id, yaml_id, &mut conn)
        .await
        .context("Couldn't find this YAML in this room")
        .status(Status::NotFound)?;

    Ok(YamlContent {
        content: yaml.current_content().to_string(),
        headers: attachment(&format!("{}.yaml", yaml.sanitized_name())),
    })
}

#[get("/room/<room_id>/download_bundle/<bundle_id>")]
#[tracing::instrument(skip(ctx))]
pub(crate) async fn download_bundle<'a>(
    room_id: RoomId,
    bundle_id: BundleId,
    ctx: &State<Context>,
) -> ApiResult<YamlContent<'a>> {
    let mut conn = ctx.db_pool.get().await?;

    let _room = db::get_room(room_id, &mut conn)
        .await
        .context("Couldn't find the room")
        .status(Status::NotFound)?;

    let bundle = db::get_bundle_by_id(bundle_id, &mut conn)
        .await
        .context("Couldn't find the YAML bundle")
        .status(Status::NotFound)?;

    Ok(YamlContent {
        content: bundle.as_yaml(),
        headers: attachment(&format!("{}.yaml", bundle.file_name())),
    })
}

#[derive(Serialize)]
pub(crate) struct YamlInfoResponse {
    #[serde(flatten)]
    yaml: Yaml,
    discord_username: Option<String>,
}

#[get("/room/<room_id>/info/<yaml_id>")]
#[tracing::instrument(skip(session, ctx))]
pub(crate) async fn yaml_info(
    room_id: RoomId,
    yaml_id: YamlId,
    session: Session,
    ctx: &State<Context>,
) -> ApiResult<Json<YamlInfoResponse>> {
    let mut conn = ctx.db_pool.get().await?;

    let (mut yaml, discord_username) =
        db::get_yaml_in_room_with_owner_name(room_id, yaml_id, &mut conn)
            .await
            .context("Couldn't find this YAML in this room")
            .status(Status::NotFound)?;

    if !session.is_logged_in {
        yaml.last_edited_by_name = yaml.last_edited_by_name.map(|_| "a helper".to_string());
    }

    Ok(Json(YamlInfoResponse {
        yaml,
        discord_username: if session.is_logged_in {
            Some(discord_username)
        } else {
            None
        },
    }))
}

#[get("/room/<room_id>/retry/<yaml_id>")]
#[tracing::instrument(skip(session, _changes, index_manager, yaml_validation_queue, ctx))]
pub(crate) async fn retry_yaml(
    room_id: RoomId,
    yaml_id: YamlId,
    session: LoggedInSession,
    _changes: ChangesData,
    index_manager: &State<IndexManager>,
    yaml_validation_queue: &State<YamlValidationQueue>,
    ctx: &State<Context>,
) -> ApiResult<()> {
    let mut conn = ctx.db_pool.get().await?;

    let room = db::get_room(room_id, &mut conn)
        .await
        .context("Couldn't find the room")
        .status(Status::NotFound)?;

    let yaml = db::get_yaml_in_room(room_id, yaml_id, &mut conn)
        .await
        .context("Couldn't find this YAML in this room")
        .status(Status::NotFound)?;

    let is_allowed = session.0.is_admin
        || session.user_id() == room.settings.author_id
        || session.user_id() == yaml.owner_id;

    if !is_allowed {
        return Err(ApiError {
            error: anyhow!("You're not allowed to retry this validation job"),
            status: Status::Forbidden,
        });
    }

    let mut conn = ctx.db_pool.get().await?;
    queue_yaml_validation(
        &yaml,
        &room,
        index_manager,
        yaml_validation_queue,
        &mut conn,
    )
    .await?;

    Ok(())
}

#[get("/room/<room_id>/refresh_patches")]
#[tracing::instrument(skip(_session, _changes, gen_output_dir, ctx))]
pub(crate) async fn refresh_patches(
    _session: AdminSession,
    _changes: ChangesData,
    room_id: RoomId,
    gen_output_dir: &State<GenerationOutDir>,
    ctx: &State<Context>,
) -> ApiResult<()> {
    let mut conn = ctx.db_pool.get().await?;
    crate::jobs::refresh_gen_patches(room_id, &gen_output_dir.0, &mut conn).await?;

    Ok(())
}

#[get("/room/<room_id>/slots_passwords")]
#[tracing::instrument(skip(_session, ctx))]
pub(crate) async fn slots_passwords(
    _session: AdminSession,
    room_id: RoomId,
    ctx: &State<Context>,
) -> ApiResult<Json<Vec<SlotPasswordInfo>>> {
    let mut conn = ctx.db_pool.get().await?;

    let yamls = db::get_yamls_for_room_with_author_names(room_id, &mut conn).await?;
    let slots = get_slots(&Vec::from_iter(
        yamls.iter().map(|(y, _)| (y.id, y.player_name.as_str())),
    ));

    let slot_map: HashMap<YamlId, usize> = slots
        .iter()
        .enumerate()
        .map(|(index, (_, id))| (*id, index + 1))
        .collect();

    let mut result: Vec<SlotPasswordInfo> = yamls
        .into_iter()
        .map(|(yaml, _)| SlotPasswordInfo {
            slot_number: *slot_map.get(&yaml.id).unwrap(),
            player_name: yaml.player_name,
            password: yaml.password,
        })
        .collect();

    result.sort_by_key(|info| info.slot_number);

    Ok(Json(result))
}

#[post("/room/<room_id>/set_password/<yaml_id>", data = "<request>")]
#[tracing::instrument(skip(_session, request, ctx))]
pub(crate) async fn set_password(
    _session: AdminSession,
    room_id: RoomId,
    yaml_id: YamlId,
    request: Json<SetPasswordRequest>,
    ctx: &State<Context>,
) -> ApiResult<()> {
    let mut conn = ctx.db_pool.get().await?;

    let _yaml = db::get_yaml_in_room(room_id, yaml_id, &mut conn)
        .await
        .context("Couldn't find this YAML in this room")
        .status(Status::NotFound)?;

    db::update_yaml_password(yaml_id, request.password.clone(), &mut conn).await?;

    Ok(())
}

#[derive(Serialize)]
pub struct GameInfo {
    apworld_name: String,
    game_name: String,
}

/// `base` in the two routes below is an Archipelago version this lobby offers. Without it
/// they answer for the default one. A room's is in its `ap_version`.
async fn api_base(index_manager: &IndexManager, base: Option<&str>) -> ApiResult<semver::Version> {
    super::options_gen::requested_base(index_manager, base)
        .await
        .map_err(|error| ApiError {
            error,
            status: Status::NotFound,
        })
}

#[get("/games?<base>")]
#[tracing::instrument(skip(_session, index_manager))]
pub(crate) async fn list_games(
    _session: AdminSession,
    base: Option<&str>,
    index_manager: &State<IndexManager>,
) -> ApiResult<Json<Vec<GameInfo>>> {
    let base = api_base(index_manager, base).await?;
    let index = index_manager.index_for(&base).await?;
    let mut games: Vec<GameInfo> = index
        .worlds
        .iter()
        .map(|(apworld_name, world)| GameInfo {
            apworld_name: apworld_name.clone(),
            game_name: world.name.clone(),
        })
        .collect();
    games.sort_by(|a, b| a.game_name.to_lowercase().cmp(&b.game_name.to_lowercase()));
    Ok(Json(games))
}

#[derive(Serialize)]
pub struct OptionInfo {
    name: String,
    ty: String,
    choices: Option<Vec<String>>,
    suggestions: Option<Vec<String>>,
    valid_keys: Option<Vec<String>>,
}

#[get("/games/<apworld>/options?<base>")]
#[tracing::instrument(skip(_session, index_manager, options_gen_queue, options_cache))]
pub(crate) async fn game_options(
    _session: AdminSession,
    apworld: &str,
    base: Option<&str>,
    index_manager: &State<IndexManager>,
    options_gen_queue: &State<OptionsGenQueue>,
    options_cache: &State<OptionsCache>,
) -> ApiResult<Json<Vec<OptionInfo>>> {
    let base = api_base(index_manager, base).await?;
    let version = {
        let index = index_manager.index_for(&base).await?;
        let world = index.worlds.get(apworld).ok_or_else(|| ApiError {
            error: anyhow!("Unknown apworld"),
            status: Status::NotFound,
        })?;
        world
            .versions
            .keys()
            .max()
            .cloned()
            .ok_or_else(|| ApiError {
                error: anyhow!("No versions available"),
                status: Status::NotFound,
            })?
    };

    let options = super::options_gen::get_options_def(
        apworld,
        &version,
        &base,
        options_gen_queue,
        options_cache,
    )
    .await?;

    let result: Vec<OptionInfo> = options
        .iter()
        .flat_map(|(_, group)| group.iter())
        .map(|(name, def)| OptionInfo {
            name: name.clone(),
            ty: def.ty.clone(),
            choices: def.choices.clone(),
            suggestions: def.suggestions.clone(),
            valid_keys: def.valid_keys.clone(),
        })
        .collect();

    Ok(Json(result))
}

#[derive(Serialize)]
pub(crate) struct BulkYamlInfo {
    id: YamlId,
    player_name: String,
    discord_handle: String,
    game: String,
    content: String,
    created_at: NaiveDateTime,
    last_edited_by_name: Option<String>,
    last_edited_at: Option<NaiveDateTime>,
}

#[get("/room/<room_id>/yamls")]
#[tracing::instrument(skip(_session, ctx))]
pub(crate) async fn bulk_yamls(
    room_id: RoomId,
    _session: AdminSession,
    ctx: &State<Context>,
) -> ApiResult<Json<Vec<BulkYamlInfo>>> {
    use crate::schema::{discord_users, yamls};
    use diesel::dsl::sql;
    use diesel::prelude::*;
    use diesel::sql_types::Text;
    use diesel_async::RunQueryDsl;

    let mut conn = ctx.db_pool.get().await?;

    let _room = db::get_room(room_id, &mut conn)
        .await
        .context("Couldn't find the room")
        .status(Status::NotFound)?;

    let rows: Vec<(
        YamlId,
        String,
        String,
        String,
        String,
        NaiveDateTime,
        Option<String>,
        Option<NaiveDateTime>,
    )> = yamls::table
        .filter(yamls::room_id.eq(&room_id))
        .inner_join(discord_users::table)
        .select((
            yamls::id,
            yamls::player_name,
            discord_users::username,
            yamls::game,
            sql::<Text>("COALESCE(yamls.edited_content, yamls.content)"),
            yamls::created_at,
            yamls::last_edited_by_name,
            yamls::last_edited_at,
        ))
        .get_results(&mut conn)
        .await?;

    let result = rows
        .into_iter()
        .map(
            |(
                id,
                player_name,
                discord_handle,
                game,
                content,
                created_at,
                last_edited_by_name,
                last_edited_at,
            )| {
                BulkYamlInfo {
                    id,
                    player_name,
                    discord_handle,
                    game,
                    content,
                    created_at,
                    last_edited_by_name,
                    last_edited_at,
                }
            },
        )
        .collect();

    Ok(Json(result))
}

#[derive(Deserialize)]
pub struct EditYamlRequest {
    content: String,
    edited_by: i64,
    edited_by_name: String,
}

#[derive(Serialize)]
pub struct EditYamlResponse {
    ok: bool,
    game: String,
    player_name: String,
}

#[put("/room/<room_id>/yaml/<yaml_id>/edit", data = "<request>")]
#[tracing::instrument(skip(_session, request, index_manager, yaml_validation_queue, ctx))]
pub(crate) async fn edit_yaml(
    _session: AdminSession,
    room_id: RoomId,
    yaml_id: YamlId,
    request: Json<EditYamlRequest>,
    index_manager: &State<IndexManager>,
    yaml_validation_queue: &State<YamlValidationQueue>,
    ctx: &State<Context>,
) -> ApiResult<Json<EditYamlResponse>> {
    let mut conn = ctx.db_pool.get().await?;

    let room = db::get_room(room_id, &mut conn)
        .await
        .context("Couldn't find the room")
        .status(Status::NotFound)?;

    if room.settings.locked {
        return Err(ApiError {
            error: anyhow!("This room is locked"),
            status: Status::BadRequest,
        });
    }

    let yaml = db::get_yaml_in_room(room_id, yaml_id, &mut conn)
        .await
        .context("Couldn't find this YAML in this room")
        .status(Status::NotFound)?;

    let originals =
        crate::yaml::parse_raw_yamls(&[&yaml.current_content()]).map_err(|e| ApiError {
            error: e.0,
            status: Status::InternalServerError,
        })?;
    let (_, original) = &originals[0];

    let req = request.into_inner();
    let documents = crate::yaml::parse_raw_yamls(&[&req.content]).map_err(|e| ApiError {
        error: e.0,
        status: Status::BadRequest,
    })?;

    if documents.len() != 1 {
        return Err(ApiError {
            error: anyhow!("Edited content must contain exactly one YAML document"),
            status: Status::BadRequest,
        });
    }

    let (document, parsed) = &documents[0];

    if parsed.game != original.game {
        return Err(ApiError {
            error: anyhow!("Cannot change the game in an edit"),
            status: Status::BadRequest,
        });
    }

    if parsed.name != original.name {
        return Err(ApiError {
            error: anyhow!("Cannot change the slot name in an edit"),
            status: Status::BadRequest,
        });
    }

    let game_name = crate::yaml::validate_game(&parsed.game).map_err(|e| ApiError {
        error: e.0,
        status: Status::BadRequest,
    })?;

    if room.settings.yaml_validation {
        let validation_result = crate::yaml::validate_yaml(
            document,
            parsed,
            &room.ap_version,
            &room.settings.manifest,
            index_manager,
            yaml_validation_queue,
        )
        .await?;

        let (apworlds, validation_status, last_error, location_counts) = match validation_result {
            YamlValidationJobResult::Success(apworlds, location_counts) => (
                apworlds,
                db::YamlValidationStatus::Validated,
                None,
                location_counts,
            ),
            YamlValidationJobResult::Failure(apworlds, error) => {
                if room.settings.allow_invalid_yamls {
                    (
                        apworlds,
                        db::YamlValidationStatus::Failed,
                        Some(error),
                        None,
                    )
                } else {
                    return Err(ApiError {
                        error: anyhow!("Validation failed: {}", error),
                        status: Status::BadRequest,
                    });
                }
            }
            YamlValidationJobResult::Unsupported(games) => {
                let error = format!("Unsupported apworlds: {}", games.join(", "));
                (
                    vec![],
                    db::YamlValidationStatus::Unsupported,
                    Some(error),
                    None,
                )
            }
        };

        let index = index_manager.index_for(&room.ap_version).await?;
        let features = crate::extractor::extract_features(&index, parsed, document)?;

        db::update_yaml_edited_content(
            yaml_id,
            &req.content,
            &game_name,
            &parsed.name,
            DbJson(features),
            validation_status,
            apworlds,
            last_error,
            location_counts,
            req.edited_by,
            &req.edited_by_name,
            Utc::now().naive_utc(),
            &mut conn,
        )
        .await?;
    } else {
        let index = index_manager.index_for(&room.ap_version).await?;
        let features = crate::extractor::extract_features(&index, parsed, document)?;

        db::update_yaml_edited_content(
            yaml_id,
            &req.content,
            &game_name,
            &parsed.name,
            DbJson(features),
            db::YamlValidationStatus::Unknown,
            vec![],
            None,
            None,
            req.edited_by,
            &req.edited_by_name,
            Utc::now().naive_utc(),
            &mut conn,
        )
        .await?;
    }

    Ok(Json(EditYamlResponse {
        ok: true,
        game: game_name,
        player_name: parsed.name.clone(),
    }))
}

#[delete("/room/<room_id>/yaml/<yaml_id>")]
#[tracing::instrument(skip(_session, ctx))]
pub(crate) async fn delete_yaml_api(
    _session: AdminSession,
    room_id: RoomId,
    yaml_id: YamlId,
    ctx: &State<Context>,
) -> ApiResult<Json<serde_json::Value>> {
    let mut conn = ctx.db_pool.get().await?;

    let room = db::get_room(room_id, &mut conn)
        .await
        .context("Couldn't find the room")
        .status(Status::NotFound)?;

    if room.settings.locked {
        return Err(ApiError {
            error: anyhow!("This room is locked"),
            status: Status::BadRequest,
        });
    }

    if db::get_generation_for_room(room_id, &mut conn)
        .await?
        .is_some()
    {
        return Err(ApiError {
            error: anyhow!("Cannot delete YAMLs while a generation exists for this room"),
            status: Status::BadRequest,
        });
    }

    let _yaml = db::get_yaml_in_room(room_id, yaml_id, &mut conn)
        .await
        .context("Couldn't find this YAML in this room")
        .status(Status::NotFound)?;

    db::remove_yaml(yaml_id, &mut conn).await?;

    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct ChangeYamlOwnerRequest {
    new_owner_id: i64,
    new_password: Option<String>,
}

#[put("/room/<room_id>/yaml/<yaml_id>", data = "<request>")]
#[tracing::instrument(skip(_session, request, ctx))]
async fn change_yaml_owner(
    _session: AdminSession,
    room_id: RoomId,
    yaml_id: YamlId,
    request: Json<ChangeYamlOwnerRequest>,
    ctx: &State<Context>,
) -> ApiResult<()> {
    let mut conn = ctx.db_pool.get().await?;

    let _yaml = db::get_yaml_in_room(room_id, yaml_id, &mut conn)
        .await
        .context("Couldn't find this YAML in this room")
        .status(Status::NotFound)?;

    db::ensure_user_exists(request.new_owner_id, &mut conn).await?;

    db::update_yaml_owner(
        yaml_id,
        request.new_owner_id,
        request.new_password.clone(),
        &mut conn,
    )
    .await?;

    Ok(())
}

pub fn routes() -> Vec<rocket::Route> {
    routes![
        download_bundle,
        download_yaml,
        retry_yaml,
        yaml_info,
        room_info,
        list_open_rooms,
        pending_guild_checks,
        record_guild_checks,
        bulk_yamls,
        refresh_patches,
        slots_passwords,
        set_password,
        list_games,
        game_options,
        edit_yaml,
        delete_yaml_api,
        change_yaml_owner,
    ]
}

#[cfg(test)]
mod tests {
    use super::extract_hashtags;

    #[test]
    fn test_extract_hashtags() {
        assert_eq!(
            extract_hashtags("sign up here #mclabsync #weekly"),
            vec!["mclabsync", "weekly"]
        );
        assert_eq!(
            extract_hashtags("#MCLabSync and #mclabsync"),
            vec!["mclabsync"]
        );
        assert_eq!(extract_hashtags("no tags here"), Vec::<String>::new());
        assert_eq!(extract_hashtags(""), Vec::<String>::new());
        assert_eq!(extract_hashtags("#b comes #a first"), vec!["b", "a"]);
        assert_eq!(
            extract_hashtags("see https://example.com/#faq for info"),
            Vec::<String>::new()
        );
        assert_eq!(extract_hashtags("mid#word"), Vec::<String>::new());
        assert_eq!(extract_hashtags("#start of string"), vec!["start"]);
        assert_eq!(
            extract_hashtags("tab\t#tag and\n#newline"),
            vec!["tag", "newline"]
        );
        assert_eq!(
            extract_hashtags("(#parens) and text.#dot"),
            vec!["parens", "dot"]
        );
    }
}
