use std::fmt::Display;
use std::str::FromStr;

use crate::db::{
    self, ApVersion, NewRoom, Room, RoomId, RoomSettings, RoomTemplate, RoomTemplateId,
};
use crate::error::Result;
use anyhow::anyhow;
use apwm::{Index, Manifest};
use askama::Template;
use askama_web::WebTemplate;
use chrono::{DateTime, NaiveDateTime, TimeZone, Timelike, Utc};
use rocket::http;
use rocket::FromForm;
use saphyr::LoadableYamlNode;
use uuid::Uuid;

use crate::TplContext;

use super::manifest_editor::{manifest_from_form, ManifestForm, ManifestFormBuilder};
use super::utils::BaseOption;

#[derive(FromForm, Debug)]
pub struct CreateRoomForm<'a> {
    pub room: RoomSettingsForm<'a>,
}

#[derive(FromForm, Debug)]
pub struct RoomSettingsForm<'a> {
    pub room_name: &'a str,
    pub room_description: &'a str,
    pub close_date: &'a str,
    pub tz_offset: i32,
    pub room_url: &'a str,
    pub yaml_validation: bool,
    pub allow_unsupported: bool,
    pub allow_invalid_yamls: bool,
    pub yaml_limit_per_user: bool,
    pub yaml_limit_per_user_nb: i32,
    pub yaml_limit_bypass_list: &'a str,
    // A form from before there were reviewers doesn't have it
    #[field(default = "")]
    pub reviewer_list: &'a str,
    // Nor does one from before the review checked Discord membership
    #[field(default = "")]
    pub discord_guild_id: &'a str,
    pub show_apworlds: bool,
    pub me: ManifestForm<'a>,
    pub meta_file: String,
    pub is_bundle_room: bool,
    pub locked: bool,
}

impl<'a> RoomSettingsForm<'a> {
    pub fn to_new_room(
        &self,
        id: RoomId,
        index: &Index,
        ap_version: ApVersion,
        author_id: Option<i64>,
        from_template_id: Option<Option<RoomTemplateId>>,
    ) -> Result<NewRoom<'a>> {
        Ok(NewRoom {
            id,
            name: self.room_name.trim(),
            close_date: parse_date(self.close_date, self.tz_offset)?.naive_utc(),
            description: self.room_description.trim(),
            room_url: self.room_url,
            author_id,
            yaml_validation: self.yaml_validation,
            allow_unsupported: self.allow_unsupported,
            yaml_limit_per_user: self
                .yaml_limit_per_user
                .then_some(self.yaml_limit_per_user_nb),
            yaml_limit_bypass_list: self
                .yaml_limit_bypass_list
                .split(',')
                .filter_map(|id| i64::from_str(id).ok())
                .collect(),
            reviewer_list: parse_discord_ids(self.reviewer_list),
            discord_guild_id: parse_discord_guild_id(self.discord_guild_id)?,
            manifest: db::Json(manifest_from_form(&self.me, index)?),
            show_apworlds: self.show_apworlds,
            from_template_id,
            allow_invalid_yamls: self.allow_invalid_yamls,
            meta_file: self.meta_file.clone(),
            is_bundle_room: self.is_bundle_room,
            locked: self.locked,
            ap_version,
        })
    }
}

/// Reads a comma separated list of Discord IDs. Spaces and empty entries are allowed, and
/// anything that isn't an ID is left out: `validate_room_form` refuses those beforehand.
pub fn parse_discord_ids(ids: &str) -> Vec<i64> {
    let mut parsed = Vec::new();
    for id in ids
        .split(',')
        .filter_map(|id| i64::from_str(id.trim()).ok())
    {
        if !parsed.contains(&id) {
            parsed.push(id);
        }
    }
    parsed
}

/// Reads the ID of the Discord server a room's uploaders are checked against. Empty is none.
pub fn parse_discord_guild_id(id: &str) -> Result<Option<i64>> {
    let id = id.trim();
    if id.is_empty() {
        return Ok(None);
    }
    match i64::from_str(id) {
        Ok(id) if id > 0 => Ok(Some(id)),
        _ => Err(anyhow!(
            "The Discord server should be the server's ID, a number, \"{id}\" isn't one. Discord shows it with \"Copy Server ID\" when developer mode is on."
        )
        .into()),
    }
}

pub fn parse_date(date: &str, tz_offset: i32) -> Result<DateTime<Utc>> {
    let offset = chrono::FixedOffset::west_opt(tz_offset * 60)
        .ok_or_else(|| crate::error::Error(anyhow::anyhow!("Wrong timezone offset")))?;
    let datetime = chrono::NaiveDateTime::parse_from_str(date, "%Y-%m-%dT%H:%M")?;
    let date = offset
        .from_local_datetime(&datetime)
        .single()
        .ok_or_else(|| crate::error::Error(anyhow::anyhow!("Cannot parse passed datetime")))?;

    Ok(date.into())
}

/// How many days ahead of now a room's closing time can be set to. About six months.
pub const MAX_DAYS_UNTIL_CLOSE: i64 = 183;

/// Refuses a closing time that is further ahead than `MAX_DAYS_UNTIL_CLOSE`.
///
/// `current` is the closing time the room has, when the room exists already. A room saved
/// with its closing time left where it is gets through whatever that time is: rooms from
/// before there was a limit can be far past it, and the rest of such a room can still be
/// edited. Moving the closing time is held to the limit, also when it moves closer.
pub fn validate_close_date(
    close_date: NaiveDateTime,
    current: Option<NaiveDateTime>,
    now: NaiveDateTime,
) -> Result<()> {
    // The form gives minutes, and a stored time can have seconds
    let to_the_minute =
        |date: NaiveDateTime| date.with_second(0).and_then(|d| d.with_nanosecond(0));
    if current.is_some_and(|current| to_the_minute(current) == to_the_minute(close_date)) {
        return Ok(());
    }

    if close_date > now + chrono::Duration::days(MAX_DAYS_UNTIL_CLOSE) {
        return Err(anyhow!(
            "The submission limit can't be more than {MAX_DAYS_UNTIL_CLOSE} days from now, which is about six months."
        )
        .into());
    }

    Ok(())
}

pub fn validate_room_form(room_form: &mut RoomSettingsForm<'_>) -> Result<()> {
    if room_form.room_name.trim().is_empty() {
        return Err(anyhow::anyhow!("The room name shouldn't be empty").into());
    }

    if room_form.room_name.len() > 200 {
        return Err(anyhow::anyhow!("The room name shouldn't exceed 200 characters. Seriously it doesn't need to be that long.").into());
    }

    let room_url = room_form.room_url.trim();
    if !room_url.is_empty() {
        if let Err(e) = http::uri::Uri::parse::<http::uri::Absolute>(room_url) {
            return Err(anyhow::anyhow!("Error while parsing room URL: {}", e).into());
        }
    }
    room_form.room_url = room_url;

    if room_form.yaml_limit_per_user && room_form.yaml_limit_per_user_nb <= 0 {
        return Err(
            anyhow::anyhow!("The per player YAML limit should be greater or equal to 1").into(),
        );
    }

    if !room_form.yaml_limit_bypass_list.is_empty() {
        let possible_ids = room_form.yaml_limit_bypass_list.split(',');
        for possible_id in possible_ids {
            if i64::from_str(possible_id).is_err() {
                return Err(anyhow::anyhow!(
                    "The YAML limit bypass list should be a comma delimited list of discord IDs."
                )
                .into());
            }
        }
    }

    let invalid_reviewer = room_form
        .reviewer_list
        .split(',')
        .map(str::trim)
        .find(|id| !id.is_empty() && i64::from_str(id).is_err());
    if let Some(invalid_reviewer) = invalid_reviewer {
        return Err(anyhow::anyhow!(
            "The reviewer list should be a comma delimited list of discord IDs, \"{invalid_reviewer}\" isn't one."
        )
        .into());
    }

    parse_discord_guild_id(room_form.discord_guild_id)?;

    room_form.meta_file = room_form.meta_file.trim().to_string();
    if !room_form.meta_file.is_empty() {
        let docs = saphyr::YamlOwned::load_from_str(&room_form.meta_file)
            .map_err(|e| anyhow!("Failed to parse meta file: {}", e))?;
        let meta = docs
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("Meta file is empty"))?;
        if meta.as_mapping_get("meta_description").is_none() {
            return Err(anyhow!("Meta file must include a `meta_description` field").into());
        }
    }

    Ok(())
}

pub enum RoomSettingsType {
    Room,
    Template,
}

impl RoomSettingsType {
    pub fn as_route_base(&self) -> &str {
        match self {
            RoomSettingsType::Room => "/edit-room",
            RoomSettingsType::Template => "/room-templates",
        }
    }

    pub fn is_room(&self) -> bool {
        matches!(self, RoomSettingsType::Room)
    }
}

impl Display for RoomSettingsType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RoomSettingsType::Room => f.write_str("room"),
            RoomSettingsType::Template => f.write_str("template"),
        }
    }
}

/// The part of the form that says which Archipelago version the room or template is on, when
/// there is more than one to choose from.
///
/// The worlds of the form's "Apworlds" tab are those of one version, so choosing another one
/// can't be a field of the form like the others. For a room that exists it is a request of its
/// own, which has consequences for the YAMLs in the room: it has a tab of the edit page to
/// itself, with its own button, where the form's button is hidden. For a room or a template
/// being made, it is in the form's first tab and loads the form again for the chosen version.
pub struct BaseSelect {
    pub options: Vec<BaseOption>,
    /// Where choosing is posted to, for a room that exists
    pub switch_url: Option<String>,
    /// Why it can't be changed, when it can't
    pub locked: Option<String>,
}

#[derive(Template, WebTemplate)]
#[template(path = "shared/room_form.html")]
pub struct RoomSettingsBuilder<'a> {
    base: TplContext<'a>,
    room: RoomSettings,
    manifest_builder: ManifestFormBuilder,
    room_id: Option<Uuid>,
    ty: RoomSettingsType,
    read_only: bool,
    tpl: Option<RoomTemplateBuilder>,
    base_select: Option<BaseSelect>,
    // Ends the URL the form is posted to, for what isn't a field of it
    action_query: String,
}

pub struct RoomTemplateBuilder {
    pub name: String,
    pub global: bool,
}

impl RoomTemplateBuilder {
    fn from_template(tpl: &RoomTemplate) -> Self {
        Self {
            name: tpl.tpl_name.clone(),
            global: tpl.global,
        }
    }

    fn new() -> Self {
        Self {
            name: "".to_string(),
            global: false,
        }
    }
}

impl<'a> RoomSettingsBuilder<'a> {
    pub fn new_with_room(
        base: TplContext<'a>,
        index: apwm::Index,
        room: Room,
    ) -> RoomSettingsBuilder<'a> {
        Self {
            base,
            manifest_builder: ManifestFormBuilder::new(index, room.settings.manifest.0.clone()),
            room: room.settings,
            room_id: Some(room.id.as_generic_id()),
            ty: RoomSettingsType::Room,
            read_only: false,
            base_select: None,
            action_query: String::new(),
            tpl: None,
        }
    }

    pub fn room_from_template(
        base: TplContext<'a>,
        index: apwm::Index,
        mut tpl: RoomTemplate,
    ) -> Result<RoomSettingsBuilder<'a>> {
        // Override the close date as to not use the one from the template.
        // The template close data is just there because we reuse the room settings struct and
        // actually corresponds to the template creation date.
        //
        // XXX: In the future we might want to use the time part of the tpl close date, set to the
        // current day.
        tpl.settings.close_date = RoomSettings::default_close_date()?;
        let new_manifest = tpl.settings.manifest.0.updated_with_index(&index)?;

        Ok(Self {
            base,
            manifest_builder: ManifestFormBuilder::new(index, new_manifest),
            room: tpl.settings.into(),
            room_id: None,
            ty: RoomSettingsType::Room,
            read_only: false,
            base_select: None,
            action_query: String::new(),
            tpl: None,
        })
    }

    pub fn new_with_template(
        base: TplContext<'a>,
        index: apwm::Index,
        tpl: RoomTemplate,
    ) -> RoomSettingsBuilder<'a> {
        Self {
            base,
            manifest_builder: ManifestFormBuilder::new(index, tpl.settings.manifest.0.clone()),
            tpl: Some(RoomTemplateBuilder::from_template(&tpl)),
            room: tpl.settings.into(),
            room_id: Some(tpl.id.as_generic_id()),
            ty: RoomSettingsType::Template,
            read_only: false,
            base_select: None,
            action_query: String::new(),
        }
    }

    pub fn new(
        base: TplContext<'a>,
        index: &apwm::Index,
        ty: RoomSettingsType,
    ) -> Result<RoomSettingsBuilder<'a>> {
        let tpl = if ty.is_room() {
            None
        } else {
            Some(RoomTemplateBuilder::new())
        };

        let default_manifest = Manifest::from_index_with_default_versions(index)?;

        Ok(Self {
            base,
            manifest_builder: ManifestFormBuilder::new(index.clone(), default_manifest),
            room_id: None,
            room: RoomSettings::default(index)?,
            ty,
            read_only: false,
            base_select: None,
            action_query: String::new(),
            tpl,
        })
    }

    pub fn read_only(mut self, ro: bool) -> Self {
        self.read_only = ro;
        self
    }

    pub fn with_base_select(mut self, base_select: Option<BaseSelect>) -> Self {
        self.base_select = base_select;
        self
    }

    pub fn with_action_query(mut self, action_query: String) -> Self {
        self.action_query = action_query;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn now() -> NaiveDateTime {
        "2026-10-06T12:00:00".parse().unwrap()
    }

    fn limit() -> NaiveDateTime {
        now() + Duration::days(MAX_DAYS_UNTIL_CLOSE)
    }

    #[test]
    fn test_parse_discord_ids() {
        assert_eq!(parse_discord_ids(""), Vec::<i64>::new());
        assert_eq!(parse_discord_ids("1,2"), vec![1, 2]);
        assert_eq!(parse_discord_ids(" 1 , 2, ,1,"), vec![1, 2]);
    }

    #[test]
    fn test_parse_discord_guild_id() {
        assert_eq!(parse_discord_guild_id("").unwrap(), None);
        assert_eq!(parse_discord_guild_id("  ").unwrap(), None);
        assert_eq!(
            parse_discord_guild_id(" 1179125430237827114 ").unwrap(),
            Some(1179125430237827114)
        );
        assert!(parse_discord_guild_id("my server").is_err());
        assert!(parse_discord_guild_id("0").is_err());
        assert!(parse_discord_guild_id("-5").is_err());
        assert!(parse_discord_guild_id("1,2").is_err());
    }

    #[test]
    fn test_new_room_closes_within_the_limit() {
        assert!(validate_close_date(now() + Duration::days(30), None, now()).is_ok());
        assert!(validate_close_date(limit(), None, now()).is_ok());
        // A room can be made closed already
        assert!(validate_close_date(now() - Duration::days(400), None, now()).is_ok());

        let error = validate_close_date(limit() + Duration::minutes(1), None, now()).unwrap_err();
        assert_eq!(
            error.0.to_string(),
            "The submission limit can't be more than 183 days from now, which is about six months."
        );
        assert!(validate_close_date(now() + Duration::days(3650), None, now()).is_err());
    }

    #[test]
    fn test_closing_time_past_the_limit_stays_until_it_is_moved() {
        let far = now() + Duration::days(3650);

        // Saved as it is, with the rest of the room
        assert!(validate_close_date(far, Some(far), now()).is_ok());
        // The form gives minutes, a stored time can have seconds
        let stored = far + Duration::seconds(42);
        assert!(validate_close_date(far, Some(stored), now()).is_ok());

        // Moved: further, closer but still past the limit, and by a single minute
        assert!(validate_close_date(far + Duration::days(1), Some(far), now()).is_err());
        assert!(validate_close_date(far - Duration::days(3000), Some(far), now()).is_err());
        assert!(validate_close_date(far + Duration::minutes(1), Some(far), now()).is_err());

        // Moved to within the limit
        assert!(validate_close_date(limit(), Some(far), now()).is_ok());
        assert!(validate_close_date(now() - Duration::days(1), Some(far), now()).is_ok());
    }

    #[test]
    fn test_closing_time_within_the_limit_can_move_up_to_it() {
        let current = now() + Duration::days(10);

        assert!(validate_close_date(limit(), Some(current), now()).is_ok());
        assert!(validate_close_date(limit() + Duration::minutes(1), Some(current), now()).is_err());
    }
}
