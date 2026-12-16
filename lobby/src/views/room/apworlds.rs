use std::collections::BTreeMap;

use apwm::{Index, World};
use askama::Template;
use askama_web::WebTemplate;
use itertools::Itertools;
use rocket::State;
use semver::Version;

use crate::db::{self, Room, RoomId};
use crate::error::{conflict, RedirectTo, Result};
use crate::index_manager::IndexManager;
use crate::session::LoggedInSession;
use crate::session::Session;
use crate::utils::ZipFile;
use crate::views::filters;
use crate::views::options_gen::base_query;
use crate::yaml::games_of_yamls;
use crate::{Context, LobbyConfig, TplContext};

#[derive(Template, WebTemplate)]
#[template(path = "room/apworlds.html")]
pub struct RoomApworldsTpl<'a> {
    base: TplContext<'a>,
    is_my_room: bool,
    can_review: bool,
    apworlds: Vec<(String, (World, Version))>,
    room: Room,
    // Ends the links to the options pages, so that they are about the room's Archipelago version
    options_query: String,
}

#[rocket::get("/room/<room_id>/worlds")]
#[tracing::instrument(skip(redirect_to, ctx, index_manager, session))]
pub async fn room_worlds<'a>(
    room_id: RoomId,
    session: Session,
    index_manager: &State<IndexManager>,
    redirect_to: &RedirectTo,
    ctx: &State<Context>,
    lobby_config: &State<LobbyConfig>,
) -> Result<RoomApworldsTpl<'a>> {
    redirect_to.set(&format!("/room/{room_id}"));

    let mut conn = ctx.db_pool.get().await?;
    let room = db::get_room(room_id, &mut conn).await?;
    let is_my_room = session.is_admin || session.user_id == Some(room.settings.author_id);
    let can_review = room.can_review(session.is_admin, session.user_id);

    let index = index_manager.index_for(&room.ap_version).await?.clone();
    let mut apworlds = Vec::from_iter(resolve_room_worlds(&room, &index)?);
    apworlds.sort_by_key(|(_, (world, _))| world.display_name.to_lowercase());

    let options_query = base_query(index_manager, &room.ap_version).await;

    Ok(RoomApworldsTpl {
        base: TplContext::from_session(
            "room",
            session,
            ctx,
            lobby_config,
            Some(format!("{} - Apworlds", room.settings.name)),
        )
        .await,
        is_my_room,
        can_review,
        apworlds,
        room,
        options_query,
    })
}

#[rocket::get("/room/<room_id>/worlds/download_all")]
#[tracing::instrument(skip(ctx, _session, index_manager, redirect_to))]
pub async fn room_download_all_worlds<'a>(
    room_id: RoomId,
    _session: LoggedInSession,
    index_manager: &'a State<IndexManager>,
    redirect_to: &'a RedirectTo,
    ctx: &'a State<Context>,
) -> Result<ZipFile<'a>> {
    redirect_to.set(&format!("/room/{room_id}"));

    let mut conn = ctx.db_pool.get().await?;
    let room = db::get_room(room_id, &mut conn).await?;
    resolve_room_worlds(&room, &*index_manager.index_for(&room.ap_version).await?)?;

    Ok(index_manager
        .download_apworlds(&room.ap_version, &room.settings.manifest, None)
        .await?)
}

/// Only the worlds of the games the room's YAMLs can roll, the ones a generation of the room
/// would be given
#[rocket::get("/room/<room_id>/worlds/download_used")]
#[tracing::instrument(skip(ctx, _session, index_manager, redirect_to))]
pub async fn room_download_used_worlds<'a>(
    room_id: RoomId,
    _session: LoggedInSession,
    index_manager: &'a State<IndexManager>,
    redirect_to: &'a RedirectTo,
    ctx: &'a State<Context>,
) -> Result<ZipFile<'a>> {
    redirect_to.set(&format!("/room/{room_id}"));

    let mut conn = ctx.db_pool.get().await?;
    let room = db::get_room(room_id, &mut conn).await?;
    let yamls = db::get_yamls_for_room(room_id, &mut conn).await?;
    drop(conn);
    resolve_room_worlds(&room, &*index_manager.index_for(&room.ap_version).await?)?;
    let games = games_of_yamls(yamls.iter().map(db::Yaml::current_content))?;

    Ok(index_manager
        .download_apworlds(&room.ap_version, &room.settings.manifest, Some(&games))
        .await?)
}

/// The worlds the room's manifest enables, with their versions on the room's base. The editor
/// only saves a manifest that resolves, so one that doesn't is from an index changed since:
/// a 409, which the room's owner or an admin has to fix.
fn resolve_room_worlds(room: &Room, index: &Index) -> Result<BTreeMap<String, (World, Version)>> {
    let (apworlds, resolve_errors) = room.settings.manifest.resolve_with(index);
    if !resolve_errors.is_empty() {
        Err(conflict(format!(
            "Error while resolving apworlds for this room: {}",
            resolve_errors.iter().join("\n")
        )))?
    }
    Ok(apworlds)
}

pub fn routes() -> Vec<rocket::Route> {
    rocket::routes![
        room_worlds,
        room_download_all_worlds,
        room_download_used_worlds
    ]
}
