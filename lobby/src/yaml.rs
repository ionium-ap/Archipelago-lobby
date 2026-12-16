use crate::db::{
    self, Room, Yaml, YamlFile, YamlGame, YamlId, YamlValidationStatus, YamlWithoutContent,
};
use crate::error::{Error, Result, WithContext};
use crate::extractor::YamlFeatures;
use crate::generation::get_slots;
use crate::jobs::{YamlValidationParams, YamlValidationQueue};
use crate::session::LoggedInSession;

use crate::index_manager::IndexManager;
use anyhow::anyhow;
use apwm::{Manifest, World};
use chrono::Utc;
use counter::Counter;
use diesel_async::scoped_futures::ScopedFutureExt;
use diesel_async::{AsyncConnection, AsyncPgConnection};
use itertools::Itertools;

use rocket::State;
use saphyr::{LoadableYamlNode, YamlOwned as Value};
use semver::Version;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::BufReader;
use std::time::Duration;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use wq::JobStatus;

/// Reads one YAML document. Every read of a YAML in the lobby goes through here, so that they
/// all agree on what is valid.
pub fn read_yaml<'de, T: serde::Deserialize<'de>>(
    yaml: &'de str,
) -> std::result::Result<T, serde_saphyr::Error> {
    let mut options = serde_saphyr::Options::default();
    // `.inf` and `.nan` are valid YAML, and Archipelago reads them. By default they are
    // refused wherever the type to read isn't known, and for an upload that is everything but
    // its `name` and its `game`: a value the lobby never looks at would get the file refused.
    options.reject_non_finite_typeless_float = false;
    // The lobby reads no comments. Asked to hand them over, the parser keeps a run of them
    // until it knows what they belong to, and refuses a file with more than 32 in a row at
    // some places ("too many consecutive comments"), such as a block of options that was
    // commented out under a game. Not asking for them lifts that limit.
    options.emit_comments = false;

    serde_saphyr::from_str_with_options(yaml, options)
}

/// The games the YAMLs can roll, by name: the ones a generation of them needs the worlds of.
/// A YAML that weighs several games names each of them, even one weighed 0.
pub fn games_of_yamls<'a>(contents: impl IntoIterator<Item = &'a str>) -> Result<HashSet<String>> {
    let mut games = HashSet::new();
    for content in contents {
        let Ok(parsed) = read_yaml::<YamlFile>(content) else {
            Err(anyhow!(
                "Internal error, unable to reparse a YAML that was already parsed before"
            ))?
        };

        match parsed.game {
            YamlGame::Name(name) => {
                games.insert(name);
            }
            YamlGame::Map(names) => games.extend(names.into_keys()),
        }
    }

    Ok(games)
}

#[tracing::instrument(skip_all)]
pub fn parse_raw_yamls(yamls: &[&str]) -> Result<Vec<(String, YamlFile)>> {
    let yaml = yamls
        .iter()
        .map(|yaml| {
            yaml.trim()
                .trim_start_matches('\u{feff}')
                .trim_start_matches("---")
                .trim_end_matches("---")
        })
        .join("\n---\n");

    let reader = BufReader::new(yaml.as_bytes());
    let documents = yaml_split::DocumentIterator::new(reader);

    let documents = documents
        .into_iter()
        .map(|doc| {
            let Ok(doc) = doc else {
                anyhow::bail!("Invalid yaml file. Syntax error.")
            };

            let parsed: YamlFile = match read_yaml(&doc) {
                Ok(doc) => doc,
                Err(e) => {
                    let error_str = e.to_string();
                    if (error_str.contains("duplicate entry") || error_str.contains("duplicate mapping key"))
                        && (error_str.contains("name") || error_str.contains("game"))
                    {
                        anyhow::bail!("Your YAML contains duplicate keys. This usually means you forgot to add '---' to separate multiple YAML documents.");
                    }
                    if error_str.contains("missing field") {
                        anyhow::bail!(
                            "This does not look like an archipelago YAML. Check that it has both a `name` and a `game` field."
                        );
                    }
                    anyhow::bail!("Your YAML syntax is invalid: {}", e)
                },
            };
            Ok((doc.trim().trim_start_matches("---").trim().to_string(), parsed))
        })
        .collect::<anyhow::Result<Vec<(String, YamlFile)>>>()?;

    Ok(documents)
}

/// The YAMLs of an upload, and which of its files each came from
pub struct UploadedFiles {
    pub documents: Vec<(String, YamlFile)>,
    /// For each document, the index of its file, which is the bundle it belongs to
    pub file_of_document: Vec<usize>,
}

/// Reads the files of an upload, each on its own. A file that holds several YAMLs is a bundle,
/// and files uploaded together are not one.
pub fn parse_uploaded_files(files: &[&str]) -> Result<UploadedFiles> {
    let mut documents = Vec::new();
    let mut file_of_document = Vec::new();
    for (file, content) in files.iter().enumerate() {
        let parsed = parse_raw_yamls(&[content])?;
        file_of_document.extend(std::iter::repeat_n(file, parsed.len()));
        documents.extend(parsed);
    }

    Ok(UploadedFiles {
        documents,
        file_of_document,
    })
}

pub struct YamlValidationResult<'a> {
    pub game_name: String,
    pub document: &'a String,
    pub parsed: &'a YamlFile,
    pub features: YamlFeatures,
    pub validation_status: YamlValidationStatus,
    pub apworlds: Vec<(String, Version)>,
    pub error: Option<String>,
    pub unsupported_games: Vec<String>,
    pub disabled_games: Vec<String>,
    pub location_counts: Option<db::LocationCounts>,
}

/// One result for each document, in the order of the documents, or the first error
#[tracing::instrument(skip_all)]
pub async fn parse_and_validate_yamls_for_room<'a>(
    room: &Room,
    documents: &'a [(String, YamlFile)],
    session: &mut LoggedInSession,
    yaml_validation_queue: &YamlValidationQueue,
    index_manager: &IndexManager,
    conn: &mut AsyncPgConnection,
) -> Result<Vec<YamlValidationResult<'a>>> {
    let yamls_in_room = db::get_yamls_for_room(room.id, conn)
        .await
        .context("Couldn't get room yamls")?;

    let mut own_games_nb = yamls_in_room
        .iter()
        .filter(|yaml| Some(yaml.owner_id) == session.0.user_id)
        .count() as i32;

    let mut player_counter = Counter::new();

    let mut players_in_room = yamls_in_room
        .iter()
        .map(|yaml| get_ap_player_name(&yaml.player_name, &mut player_counter).to_lowercase())
        .collect::<HashSet<String>>();

    let mut games = Vec::with_capacity(documents.len());

    for (document, parsed) in documents.iter() {
        if let Some(yaml_limit_per_user) = room.settings.yaml_limit_per_user {
            let allow_bypass = session.0.is_admin
                || room.settings.author_id == session.user_id()
                || room
                    .settings
                    .yaml_limit_bypass_list
                    .contains(&session.user_id());
            if own_games_nb >= yaml_limit_per_user && !allow_bypass {
                return Err(anyhow::anyhow!(format!(
                    "The room only allows {} game(s) per person. Cannot upload.",
                    yaml_limit_per_user
                ))
                .into());
            }
        }
        let player_name =
            validate_player_name(&parsed.name, &players_in_room, &mut player_counter)?;
        players_in_room.insert(player_name.to_lowercase());

        let game_name = validate_game(&parsed.game)?;

        let (apworlds, validation_status, error, unsupported_games, location_counts) =
            if room.settings.yaml_validation {
                let validation_result = validate_yaml(
                    document,
                    parsed,
                    &room.ap_version,
                    &room.settings.manifest,
                    index_manager,
                    yaml_validation_queue,
                )
                .await?;

                match validation_result {
                    YamlValidationJobResult::Success(apworlds, location_counts) => (
                        apworlds,
                        YamlValidationStatus::Validated,
                        None,
                        vec![],
                        location_counts,
                    ),
                    YamlValidationJobResult::Failure(apworlds, error) => {
                        if room.settings.allow_invalid_yamls {
                            (
                                apworlds,
                                YamlValidationStatus::Failed,
                                Some(error),
                                vec![],
                                None,
                            )
                        } else {
                            Err(anyhow::anyhow!(error))?
                        }
                    }
                    YamlValidationJobResult::Unsupported(unsupported_games) => {
                        let error =
                            format!("Unsupported apworlds: {}", unsupported_games.join(", "));
                        (
                            vec![],
                            YamlValidationStatus::Unsupported,
                            Some(error),
                            unsupported_games,
                            None,
                        )
                    }
                }
            } else {
                (vec![], YamlValidationStatus::Unknown, None, vec![], None)
            };

        let index = index_manager.index_for(&room.ap_version).await?;
        let features = crate::extractor::extract_features(&index, parsed, document)?;
        let (disabled_games, unsupported_games): (Vec<_>, Vec<_>) = unsupported_games
            .into_iter()
            .partition(|game| index.get_world_by_name(game).is_some());

        games.push(YamlValidationResult {
            game_name,
            document,
            parsed,
            features,
            validation_status,
            apworlds,
            error,
            unsupported_games,
            disabled_games,
            location_counts,
        });

        own_games_nb += 1;
    }

    Ok(games)
}

/// Capital letters that the lobby lowercases (Rust's tables, Unicode 17.0) or folds (the
/// `caseless` crate's, Unicode 16.0), but that the generator's Python 3.12 (Unicode 15.0)
/// doesn't know and leaves as they are. With one in a name, the lobby can't tell which slot
/// Archipelago gives it, nor whether Archipelago takes it for a duplicate. Found by comparing
/// `lower()` and `casefold()` of every code point in Python 3.12 against Rust: they agree on
/// all the others, Greek and its final sigma included. A letter refused that Archipelago would
/// read the same costs nothing, so the generator moving to a newer Python needs no change here.
const LETTERS_NEWER_THAN_THE_GENERATOR: &[std::ops::RangeInclusive<char>] = &[
    '\u{1C89}'..='\u{1C89}',
    '\u{A7CB}'..='\u{A7CC}',
    '\u{A7CE}'..='\u{A7CE}',
    '\u{A7D2}'..='\u{A7D2}',
    '\u{A7D4}'..='\u{A7D4}',
    '\u{A7DA}'..='\u{A7DA}',
    '\u{A7DC}'..='\u{A7DC}',
    '\u{10D50}'..='\u{10D65}',
    '\u{16EA0}'..='\u{16EB8}',
];

fn validate_player_name<'a>(
    original_player_name: &'a String,
    players_in_room: &HashSet<String>,
    player_counter: &'a mut Counter<String>,
) -> Result<String> {
    if let Some(letter) = original_player_name.chars().find(|c| {
        LETTERS_NEWER_THAN_THE_GENERATOR
            .iter()
            .any(|r| r.contains(c))
    }) {
        return Err(Error(anyhow::anyhow!(
            "Your YAML contains an invalid name: {original_player_name}. Its letter {letter} \
             is too new for Archipelago to read the way the lobby does"
        )));
    }

    if let Err(e) = parse_player_name(original_player_name) {
        let problem = match e {
            NameError::UnknownField(field) => format!(
                "The only things a name can have in curly braces are player, PLAYER, number \
                 and NUMBER. Found {field}"
            ),
            NameError::UnpairedBrace => "It has a curly brace that isn't part of a pair".into(),
        };
        return Err(Error(anyhow::anyhow!(
            "Your YAML contains an invalid name: {original_player_name}. {problem}. To have a \
             curly brace in the name itself, double it: {{{{ or }}}}"
        )));
    }

    let player_name = get_ap_player_name(original_player_name, player_counter);

    if is_reserved_name(&player_name) {
        return Err(Error(anyhow::anyhow!(format!(
            "{} is a reserved name",
            player_name
        ))));
    }

    if players_in_room.contains(&player_name.to_lowercase()) {
        return Err(Error(anyhow::anyhow!(format!(
            "Adding this yaml would duplicate a player name: {}",
            player_name
        ))));
    }

    Ok(player_name)
}

pub(crate) fn validate_game(game: &YamlGame) -> Result<String> {
    match game {
        YamlGame::Name(name) => Ok(name.clone()),
        YamlGame::Map(map) => {
            let weighted_map: HashMap<&String, &f64> =
                map.iter().filter(|(_, &weight)| weight >= 1.0).collect();

            match weighted_map.len() {
                1 => Ok(weighted_map.keys().next().unwrap().to_string()),
                n if n > 1 => Ok(format!("Random ({n})")),
                _ => Err(anyhow::anyhow!(
                    "Your YAML contains games but none of them has any chance of getting rolled"
                ))?,
            }
        }
    }
}

pub type ApworldsErrorsUnsupported = (Vec<(String, Version)>, Vec<String>, Vec<String>);

pub enum YamlValidationJobResult {
    /// With what the worker counted, if it counted
    Success(Vec<(String, Version)>, Option<db::LocationCounts>),
    Failure(Vec<(String, Version)>, String),
    Unsupported(Vec<String>),
}

#[tracing::instrument(skip_all)]
/// Validates a YAML for a room on Archipelago `ap_version`: with the releases that the room's
/// manifest gives on that version, by a worker running that version.
pub(crate) async fn validate_yaml(
    yaml: &str,
    parsed: &YamlFile,
    ap_version: &Version,
    manifest: &Manifest,
    index_manager: &IndexManager,
    yaml_validation_queue: &YamlValidationQueue,
) -> Result<YamlValidationJobResult> {
    let apworlds =
        match get_apworlds_for_games(index_manager, ap_version, manifest, &parsed.game).await {
            Ok(apworlds) => apworlds,
            Err(unsupported) => return Ok(YamlValidationJobResult::Unsupported(unsupported)),
        };

    let mut params = YamlValidationParams {
        apworlds,
        yaml: yaml.to_string(),
        otlp_context: HashMap::new(),
        yaml_id: None,
        ap_version: Some(ap_version.clone()),
    };

    let cx = tracing::Span::current().context();
    opentelemetry::global::get_text_map_propagator(|propagator| {
        propagator.inject_context(&cx, &mut params.otlp_context)
    });

    let job_id = yaml_validation_queue
        .enqueue_job_in(
            Some(&ap_version.to_string()),
            &params,
            wq::Priority::Normal,
            Duration::from_secs(30),
        )
        .await?;

    let Some(status) = yaml_validation_queue
        .wait_for_job(&job_id, Some(Duration::from_secs(30)))
        .await?
    else {
        tracing::error!(%job_id, "YAML validation job timed out");
        yaml_validation_queue.cancel_job(job_id).await?;
        Err(crate::error::unavailable("Timed out while validating this YAML. Either generation is very slow or the service is overloaded. Try again a bit later."))?
    };

    if matches!(status, JobStatus::InternalError) {
        tracing::error!(%job_id, "YAML validation job returned internal error");
        yaml_validation_queue.cancel_job(job_id).await?;
        Err(anyhow!("Internal error while validating this YAML. This should not happen, please report the bug."))?
    }

    if matches!(status, JobStatus::Failure) {
        let result = yaml_validation_queue.get_job_result(job_id).await?;
        yaml_validation_queue.delete_job_result(job_id).await?;
        let error = result
            .and_then(|r| r.error)
            .unwrap_or_else(|| "Internal Error".to_string());
        return Ok(YamlValidationJobResult::Failure(params.apworlds, error));
    }

    assert_eq!(status, JobStatus::Success);
    let result = yaml_validation_queue.get_job_result(job_id).await?;
    yaml_validation_queue.delete_job_result(job_id).await?;
    let location_counts = result.and_then(|r| r.location_counts);

    // TODO: Maybe show warnings from validation?

    Ok(YamlValidationJobResult::Success(
        params.apworlds,
        location_counts,
    ))
}

/// A piece of a player name, as Archipelago reads it
#[derive(Debug, PartialEq)]
enum NamePart {
    Text(String),
    /// `{number}`: how many players have this name so far, this one included
    Number,
    /// `{NUMBER}`: the same, but nothing for the first one
    NumberAfterFirst,
    /// `{player}`: the player's slot
    Player,
    /// `{PLAYER}`: the same, but nothing for slot 1
    PlayerAfterFirst,
}

#[derive(Debug, PartialEq)]
enum NameError {
    /// Curly braces around something other than a known field, braces included
    UnknownField(String),
    /// A `{` that is never closed, or a `}` that closes nothing
    UnpairedBrace,
}

/// Reads a player name the way Archipelago's `handle_name` does. `%number%` and `%player%`
/// stand for `{number}` and `{player}`, and `%%` for `%`. Then the name is a Python format
/// string, where `{{` and `}}` are a brace itself. Archipelago keeps a field it doesn't know
/// as it was written, but the lobby refuses one, as more likely a mistake than meant.
fn parse_player_name(name: &str) -> std::result::Result<Vec<NamePart>, NameError> {
    let name = name
        .split("%%")
        .map(|piece| {
            piece
                .replace("%number%", "{number}")
                .replace("%player%", "{player}")
        })
        .join("%");

    let mut parts = Vec::new();
    let mut text = String::new();
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' | '}' if chars.peek() == Some(&c) => {
                chars.next();
                text.push(c);
            }
            '}' => return Err(NameError::UnpairedBrace),
            '{' => {
                // A field ends at the brace that closes it, braces inside it counted, the way
                // Python finds its end
                let mut field = String::new();
                let mut depth = 1;
                loop {
                    let Some(c) = chars.next() else {
                        return Err(NameError::UnpairedBrace);
                    };
                    match c {
                        '{' => depth += 1,
                        '}' => depth -= 1,
                        _ => {}
                    }
                    if depth == 0 {
                        break;
                    }
                    field.push(c);
                }

                let part = match field.as_str() {
                    "number" => NamePart::Number,
                    "NUMBER" => NamePart::NumberAfterFirst,
                    "player" => NamePart::Player,
                    "PLAYER" => NamePart::PlayerAfterFirst,
                    _ => return Err(NameError::UnknownField(format!("{{{field}}}"))),
                };
                if !text.is_empty() {
                    parts.push(NamePart::Text(std::mem::take(&mut text)));
                }
                parts.push(part);
            }
            c => text.push(c),
        }
    }
    if !text.is_empty() {
        parts.push(NamePart::Text(text));
    }

    Ok(parts)
}

pub fn get_ap_player_name(original_name: &str, player_counter: &mut Counter<String>) -> String {
    cut_to_archipelagos_length(&expand_player_name(original_name, player_counter))
}

/// The name with `{number}` and the like filled in, before Archipelago cuts it to its length
fn expand_player_name(original_name: &str, player_counter: &mut Counter<String>) -> String {
    let lowercase_name = original_name.to_lowercase();
    player_counter[&lowercase_name] += 1;

    let number = player_counter[&lowercase_name];
    let player = player_counter.total::<usize>();

    // A name the lobby would refuse now, from before it did, is kept as it is
    let parts = parse_player_name(original_name)
        .unwrap_or_else(|_| vec![NamePart::Text(original_name.to_owned())]);
    let mut new_name = String::new();
    for part in parts {
        match part {
            NamePart::Text(text) => new_name.push_str(&text),
            NamePart::Number => new_name.push_str(&number.to_string()),
            NamePart::NumberAfterFirst if number > 1 => new_name.push_str(&number.to_string()),
            NamePart::Player => new_name.push_str(&player.to_string()),
            NamePart::PlayerAfterFirst if player > 1 => new_name.push_str(&player.to_string()),
            NamePart::NumberAfterFirst | NamePart::PlayerAfterFirst => {}
        }
    }

    new_name
}

/// The most characters Archipelago keeps of a name, which Python counts in code points, as
/// `chars` does
const MAX_NAME_LENGTH: usize = 16;

fn cut_to_archipelagos_length(name: &str) -> String {
    let name = String::from_iter(name.trim_start().chars().take(MAX_NAME_LENGTH));
    name.trim_end().to_string()
}

/// A warning for each name the YAML can give its player that Archipelago would cut short:
/// `name` as it's written, and any that a trigger or a linked option can set. A name is shown
/// as it would be for the first player of that name, which is how it is without `{number}`
/// and the like in it.
pub fn long_name_warnings(name: &str, document: &str) -> Vec<String> {
    let triggered = Value::load_from_str(document)
        .ok()
        .and_then(|docs| docs.into_iter().next())
        .map(|yaml| review_filters::triggers::possible_names(&yaml))
        .unwrap_or_default();

    let mut warnings = Vec::new();
    for candidate in std::iter::once(name).chain(triggered.iter().map(String::as_str)) {
        let expanded = expand_player_name(candidate, &mut Counter::new());
        let cut = cut_to_archipelagos_length(&expanded);
        if cut == expanded.trim() {
            continue;
        }
        if candidate == name {
            warnings.push(format!(
                "The name '{name}' is longer than the {MAX_NAME_LENGTH} characters Archipelago \
                 keeps: it will be '{cut}'."
            ));
        } else {
            warnings.push(format!(
                "A trigger in the YAML of '{name}' can change its name to '{candidate}', \
                 longer than the {MAX_NAME_LENGTH} characters Archipelago keeps: it would be \
                 '{cut}'."
            ));
        }
    }

    warnings
}

/// The name Archipelago will give each YAML's player, as it stands: filled in and cut short.
/// It counts `{number}` and the like over the YAMLs in the order of their slots, as Archipelago
/// does, so uploads can change it.
pub fn compute_ap_slot_names(room_yamls: &[YamlWithoutContent]) -> HashMap<YamlId, String> {
    let player_names: HashMap<YamlId, &str> = room_yamls
        .iter()
        .map(|yaml| (yaml.id, yaml.player_name.as_str()))
        .collect();

    let mut counter: Counter<String> = Counter::new();
    get_slots(room_yamls)
        .into_iter()
        .map(|(_, yaml_id)| {
            let name = get_ap_player_name(player_names[&yaml_id], &mut counter);
            (yaml_id, name)
        })
        .collect()
}

fn is_reserved_name(player_name: &str) -> bool {
    player_name.to_lowercase() == "meta" || player_name.to_lowercase() == "archipelago"
}

#[tracing::instrument(skip(index_manager, manifest))]
pub async fn get_apworlds_for_games(
    index_manager: &IndexManager,
    base: &Version,
    manifest: &Manifest,
    games: &YamlGame,
) -> std::result::Result<Vec<(String, Version)>, Vec<String>> {
    match games {
        YamlGame::Name(name) => {
            let Some(apworld_path) = index_manager
                .get_apworld_from_game_name(base, manifest, name)
                .await
            else {
                return Err(vec![name.to_string()]);
            };
            Ok(vec![apworld_path])
        }
        YamlGame::Map(map) => {
            let mut result = Vec::new();
            let mut errors = Vec::new();
            for (game, _) in map.iter().filter(|(_, probability)| **probability != 0.) {
                let resolved_game = index_manager
                    .get_apworld_from_game_name(base, manifest, game)
                    .await;

                match resolved_game {
                    Some(game) => result.push(game),
                    None => errors.push(game.clone()),
                }
            }

            if !errors.is_empty() {
                return Err(errors);
            }
            Ok(result)
        }
    }
}

#[tracing::instrument(skip(index_manager, yaml_validation_queue, conn), fields(room_id = %room.id))]
pub async fn revalidate_yamls_if_necessary(
    room: &Room,
    old_resolved_index: &BTreeMap<String, (World, Version)>,
    index_manager: &State<IndexManager>,
    yaml_validation_queue: &State<YamlValidationQueue>,
    conn: &mut AsyncPgConnection,
) -> Result<()> {
    if !room.settings.yaml_validation {
        return Ok(());
    }

    let yamls = db::get_yamls_for_room(room.id, conn).await?;

    let (resolved_index, _) = {
        let index = index_manager.index_for(&room.ap_version).await?;
        room.settings.manifest.resolve_with(&index)
    };

    let old_game_names: HashSet<&str> = old_resolved_index
        .values()
        .map(|(w, _)| w.name.as_str())
        .collect();
    let new_worlds_available = resolved_index
        .values()
        .any(|(w, _)| !old_game_names.contains(w.name.as_str()));

    conn.transaction::<(), Error, _>(|conn| {
        async move {
            for yaml in &yamls {
                if should_revalidate_yaml(yaml, &resolved_index, new_worlds_available) {
                    queue_yaml_validation(yaml, room, index_manager, yaml_validation_queue, conn)
                        .await?;
                }
            }

            Ok(())
        }
        .scope_boxed()
    })
    .await?;

    Ok(())
}

fn should_revalidate_yaml(
    yaml: &Yaml,
    resolved_index: &BTreeMap<String, (World, Version)>,
    new_worlds_available: bool,
) -> bool {
    if yaml.apworlds.is_empty() {
        if yaml.validation_status == YamlValidationStatus::Unsupported {
            return new_worlds_available;
        }
        return true;
    }

    for (apworld_name, apworld_version) in &yaml.apworlds {
        let new_apworld = resolved_index.get(apworld_name);

        match new_apworld {
            // An apworld that was used to validate the YAML is gone. Revalidate the YAML
            // to get it marked as unsupported.
            None => return true,

            // An apworld used for validation is still present in the manifest, if the resolved
            // version isn't the same as the one it was originally validated with then a
            // revalidation is necessaey
            Some((_, new_version)) => {
                if new_version != apworld_version {
                    return true;
                }
            }
        }
    }

    false
}

/// The names of the worlds a YAML can roll: the one it names, or each one it gives a weight.
/// None for a YAML that can't be read anymore.
pub fn games_of_yaml(yaml: &Yaml) -> Vec<String> {
    let Ok(parsed) = read_yaml::<YamlFile>(yaml.current_content()) else {
        return vec![];
    };

    match parsed.game {
        YamlGame::Name(name) => vec![name],
        YamlGame::Map(games) => games
            .into_iter()
            .filter(|(_, weight)| *weight != 0.)
            .map(|(game, _)| game)
            .collect(),
    }
}

#[tracing::instrument(skip(index_manager, yaml_validation_queue, conn), fields(yaml_id = %yaml.id, room_id = %room.id))]
pub async fn queue_yaml_validation(
    yaml: &Yaml,
    room: &Room,
    index_manager: &State<IndexManager>,
    yaml_validation_queue: &State<YamlValidationQueue>,
    conn: &mut AsyncPgConnection,
) -> Result<()> {
    let current = yaml.current_content();
    let Ok(parsed) = read_yaml::<YamlFile>(current) else {
        log::error!(
            "Internal error, unable to reparse YAML {} that was already parsed before",
            yaml.id
        );
        db::update_yaml_status(
            yaml.id,
            db::YamlValidationStatus::Failed,
            Some("Internal error: YAML content could not be reparsed".to_string()),
            vec![],
            None,
            Utc::now(),
            conn,
        )
        .await?;
        return Ok(());
    };

    let apworlds = match get_apworlds_for_games(
        index_manager,
        &room.ap_version,
        &room.settings.manifest,
        &parsed.game,
    )
    .await
    {
        Ok(apworlds) => apworlds,
        Err(unsupported) => {
            // If the apworld was already unsupported, nothing has changed
            if yaml.validation_status == YamlValidationStatus::Unsupported {
                return Ok(());
            }

            let error = format!("Unsupported apworlds: {}", unsupported.join(", "));

            db::update_yaml_status(
                yaml.id,
                db::YamlValidationStatus::Unsupported,
                Some(error),
                vec![],
                None,
                Utc::now(),
                conn,
            )
            .await?;
            return Ok(());
        }
    };

    db::reset_yaml_validation_status(yaml.id, conn).await?;

    let mut params = YamlValidationParams {
        apworlds,
        yaml: current.to_string(),
        otlp_context: HashMap::new(),
        yaml_id: Some(yaml.id),
        ap_version: Some(room.ap_version.0.clone()),
    };

    let cx = tracing::Span::current().context();
    opentelemetry::global::get_text_map_propagator(|propagator| {
        propagator.inject_context(&cx, &mut params.otlp_context)
    });

    yaml_validation_queue
        .enqueue_job_in(
            Some(&room.ap_version.to_string()),
            &params,
            wq::Priority::Low,
            Duration::from_secs(600),
        )
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use counter::Counter;

    use crate::yaml::{games_of_yamls, get_ap_player_name};

    #[test]
    fn test_games_of_yamls_names_every_game_a_yaml_can_roll() {
        let single = "name: a\ngame: Clique\n";
        let weighed = "name: b\ngame:\n  Clique: 1\n  APQuest: 2\n  Hylics 2: 0\n";
        let games = games_of_yamls([single, weighed]).unwrap();
        let mut games = Vec::from_iter(games);
        games.sort();
        assert_eq!(games, ["APQuest", "Clique", "Hylics 2"]);
    }

    #[test]
    fn test_games_of_yamls_refuses_a_yaml_it_cannot_read() {
        assert!(games_of_yamls(["name: a\n"]).is_err());
    }

    #[test]
    fn test_simple_ap_name() {
        let mut counter = Counter::new();
        assert_eq!(get_ap_player_name("foo", &mut counter), "foo");
        assert_eq!(get_ap_player_name("foo", &mut counter), "foo");
        assert_eq!(counter.get("foo"), Some(&2));
        assert_eq!(get_ap_player_name("bar", &mut counter), "bar");
        assert_eq!(counter.get("bar"), Some(&1));
    }

    #[test]
    #[allow(non_snake_case)]
    fn test_ap_name_with_NUMBER() {
        let mut counter = Counter::new();
        assert_eq!(get_ap_player_name("foo{NUMBER}", &mut counter), "foo");
        assert_eq!(get_ap_player_name("foo{NUMBER}", &mut counter), "foo2");
        assert_eq!(get_ap_player_name("foo{NUMBER}", &mut counter), "foo3");
        assert_eq!(get_ap_player_name("foo{NUMBER}", &mut counter), "foo4");
        assert_eq!(get_ap_player_name("bar{NUMBER}", &mut counter), "bar");
        assert_eq!(get_ap_player_name("bar{NUMBER}", &mut counter), "bar2");
        assert_eq!(get_ap_player_name("baz", &mut counter), "baz");
    }

    #[test]
    fn test_ap_name_with_number() {
        let mut counter = Counter::new();
        assert_eq!(get_ap_player_name("foo{number}", &mut counter), "foo1");
        assert_eq!(get_ap_player_name("foo{number}", &mut counter), "foo2");
        assert_eq!(get_ap_player_name("foo{number}", &mut counter), "foo3");
        assert_eq!(get_ap_player_name("foo{number}", &mut counter), "foo4");
        assert_eq!(get_ap_player_name("bar{number}", &mut counter), "bar1");
        assert_eq!(get_ap_player_name("bar{number}", &mut counter), "bar2");
        assert_eq!(get_ap_player_name("baz", &mut counter), "baz");
    }

    #[test]
    #[allow(non_snake_case)]
    fn test_ap_name_with_PLAYER() {
        let mut counter = Counter::new();
        assert_eq!(get_ap_player_name("foo{PLAYER}", &mut counter), "foo");
        assert_eq!(get_ap_player_name("foo{PLAYER}", &mut counter), "foo2");
        assert_eq!(get_ap_player_name("foo{PLAYER}", &mut counter), "foo3");
        assert_eq!(get_ap_player_name("foo{PLAYER}", &mut counter), "foo4");
        assert_eq!(get_ap_player_name("bar{PLAYER}", &mut counter), "bar5");
        assert_eq!(get_ap_player_name("bar{PLAYER}", &mut counter), "bar6");
        assert_eq!(get_ap_player_name("baz", &mut counter), "baz");
    }

    #[test]
    fn test_ap_name_with_player() {
        let mut counter = Counter::new();
        assert_eq!(get_ap_player_name("foo{player}", &mut counter), "foo1");
        assert_eq!(get_ap_player_name("foo{player}", &mut counter), "foo2");
        assert_eq!(get_ap_player_name("foo{player}", &mut counter), "foo3");
        assert_eq!(get_ap_player_name("foo{player}", &mut counter), "foo4");
        assert_eq!(get_ap_player_name("bar{player}", &mut counter), "bar5");
        assert_eq!(get_ap_player_name("bar{player}", &mut counter), "bar6");
        assert_eq!(get_ap_player_name("baz", &mut counter), "baz");
    }

    #[test]
    fn test_ap_name_with_mix_number_player() {
        let mut counter = Counter::new();
        assert_eq!(get_ap_player_name("foo{number}", &mut counter), "foo1");
        assert_eq!(get_ap_player_name("foo{player}", &mut counter), "foo2");
        assert_eq!(get_ap_player_name("foo{number}", &mut counter), "foo2");
        assert_eq!(get_ap_player_name("foo{player}", &mut counter), "foo4");
    }

    #[test]
    fn test_ap_name_case_insensitive() {
        let mut counter = Counter::new();
        assert_eq!(get_ap_player_name("fOO", &mut counter), "fOO");
        assert_eq!(get_ap_player_name("FOO{number}", &mut counter), "FOO1");
        assert_eq!(get_ap_player_name("foo{number}", &mut counter), "foo2");
        assert_eq!(get_ap_player_name("foo{NUMBER}", &mut counter), "foo3");
        assert_eq!(get_ap_player_name("FOO{NUMBER}", &mut counter), "FOO4");
        assert_eq!(get_ap_player_name("foo{player}", &mut counter), "foo6");
        assert_eq!(get_ap_player_name("FoO{NUMBER}", &mut counter), "FoO5");
        assert_eq!(get_ap_player_name("foo{player}", &mut counter), "foo8");
        assert_eq!(get_ap_player_name("foo{NUMBER}", &mut counter), "foo6");
    }

    #[test]
    fn test_ap_name_trim_length() {
        let mut counter = Counter::new();
        assert_eq!(
            get_ap_player_name(&format!("{ :<13}", "abc"), &mut counter),
            "abc"
        );
        assert_eq!(
            get_ap_player_name(&format!("{ :>13}", "abc"), &mut counter),
            "abc"
        );

        // Yes that is AP's behavior
        assert_eq!(
            get_ap_player_name(&format!("{ :>32}", "abc{NUMBER}"), &mut counter),
            "abc"
        );
        assert_eq!(
            get_ap_player_name(&format!("{ :<32}", "abc{NUMBER}"), &mut counter),
            "abc"
        );
        assert_eq!(
            get_ap_player_name(&format!("{ :<33}", "abc{number}"), &mut counter),
            "abc1"
        );
        assert_eq!(
            get_ap_player_name(&format!("{ :>33}", "abc{number}"), &mut counter),
            "abc1"
        );
        assert_eq!(
            get_ap_player_name(&format!("{ :>32}", "abc{NUMBER}"), &mut counter),
            "abc2"
        );
        assert_eq!(
            get_ap_player_name(&format!("{ :<32}", "abc{NUMBER}"), &mut counter),
            "abc2"
        );
        assert_eq!(
            get_ap_player_name(&format!("{ :<33}", "abc{number}"), &mut counter),
            "abc2"
        );
        assert_eq!(
            get_ap_player_name(&format!("{ :>33}", "abc{number}"), &mut counter),
            "abc2"
        );
    }

    #[test]
    fn test_ap_name_overflow_with_number() {
        let mut counter = Counter::new();
        assert_eq!(
            get_ap_player_name(&format!("{ :<16}{{NUMBER}}", "abc"), &mut counter),
            "abc"
        );
        assert_eq!(
            get_ap_player_name(&format!("{ :<16}{{NUMBER}}", "abc"), &mut counter),
            "abc"
        );
        assert_eq!(
            get_ap_player_name(&format!("{ :>16}{{NUMBER}}", "abc"), &mut counter),
            "abc"
        );
        assert_eq!(
            get_ap_player_name(&format!("{ :>16}{{NUMBER}}", "abc"), &mut counter),
            "abc2"
        );
        assert_eq!(
            get_ap_player_name(&format!("{:f>16}{{NUMBER}}", "abc"), &mut counter),
            "fffffffffffffabc"
        );
        assert_eq!(
            get_ap_player_name(&format!("{:f>16}{{NUMBER}}", "abc"), &mut counter),
            "fffffffffffffabc"
        );
        assert_eq!(
            get_ap_player_name(&format!("{:f>17}{{NUMBER}}", "abc"), &mut counter),
            "ffffffffffffffab"
        );
        assert_eq!(
            get_ap_player_name(&format!("{:f>17}{{NUMBER}}", "abc"), &mut counter),
            "ffffffffffffffab"
        );
        assert_eq!(
            get_ap_player_name(&format!("{:f>15}{{NUMBER}}", "abc"), &mut counter),
            "ffffffffffffabc"
        );
        assert_eq!(
            get_ap_player_name(&format!("{:f>15}{{NUMBER}}", "abc"), &mut counter),
            "ffffffffffffabc2"
        );
    }

    #[test]
    fn test_validate_player_name_valid() {
        use crate::yaml::validate_player_name;
        use counter::Counter;
        use std::collections::HashSet;

        let players_in_room = HashSet::new();
        let mut player_counter = Counter::new();

        assert!(
            validate_player_name(&"player".to_string(), &players_in_room, &mut player_counter)
                .is_ok()
        );
        assert!(validate_player_name(
            &"player{NUMBER}".to_string(),
            &players_in_room,
            &mut player_counter
        )
        .is_ok());
        assert!(validate_player_name(
            &"player{number}".to_string(),
            &players_in_room,
            &mut player_counter
        )
        .is_ok());
        assert!(validate_player_name(
            &"player{PLAYER}".to_string(),
            &players_in_room,
            &mut player_counter
        )
        .is_ok());
        assert!(validate_player_name(
            &"player{player}".to_string(),
            &players_in_room,
            &mut player_counter
        )
        .is_ok());
    }

    #[test]
    fn test_validate_player_name_unmatched_braces() {
        use crate::yaml::validate_player_name;
        use counter::Counter;
        use std::collections::HashSet;

        let players_in_room = HashSet::new();
        let mut player_counter = Counter::new();

        assert!(validate_player_name(
            &"player{NUMBER".to_string(),
            &players_in_room,
            &mut player_counter
        )
        .is_err());
        assert!(validate_player_name(
            &"playerNUMBER}".to_string(),
            &players_in_room,
            &mut player_counter
        )
        .is_err());
        assert!(validate_player_name(
            &"player{".to_string(),
            &players_in_room,
            &mut player_counter
        )
        .is_err());
        assert!(validate_player_name(
            &"player}".to_string(),
            &players_in_room,
            &mut player_counter
        )
        .is_err());
        assert!(validate_player_name(
            &"player{NUMBER)".to_string(),
            &players_in_room,
            &mut player_counter
        )
        .is_err());
        assert!(validate_player_name(
            &"player(NUMBER}".to_string(),
            &players_in_room,
            &mut player_counter
        )
        .is_err());
    }

    #[test]
    fn test_validate_player_name_invalid_braces_content() {
        use crate::yaml::validate_player_name;
        use counter::Counter;
        use std::collections::HashSet;

        let players_in_room = HashSet::new();
        let mut player_counter = Counter::new();

        assert!(validate_player_name(
            &"player{INVALID}".to_string(),
            &players_in_room,
            &mut player_counter
        )
        .is_err());
        assert!(validate_player_name(
            &"player{123}".to_string(),
            &players_in_room,
            &mut player_counter
        )
        .is_err());
        assert!(validate_player_name(
            &"player{Player}".to_string(),
            &players_in_room,
            &mut player_counter
        )
        .is_err());
        assert!(validate_player_name(
            &"player{Number}".to_string(),
            &players_in_room,
            &mut player_counter
        )
        .is_err());
    }

    #[test]
    fn test_validate_player_name_doubled_braces_are_braces() {
        use crate::yaml::validate_player_name;
        use counter::Counter;
        use std::collections::HashSet;

        let players_in_room = HashSet::new();
        let validate = |name: &str| {
            validate_player_name(&name.to_string(), &players_in_room, &mut Counter::new())
        };

        assert_eq!(validate("ploki{{player}}").unwrap(), "ploki{player}");
        assert_eq!(validate("ploki{{maxima}}").unwrap(), "ploki{maxima}");
        assert_eq!(
            validate("ploki{player}{{player}}").unwrap(),
            "ploki1{player}"
        );
        assert_eq!(validate("{{{player}}}").unwrap(), "{1}");
        assert_eq!(validate("a{{").unwrap(), "a{");
        assert_eq!(validate("a}}b").unwrap(), "a}b");

        // `{{` is a brace, and the `}` after it closes nothing
        assert!(validate("ploki{{player}").is_err());
        assert!(validate("ploki{player}}").is_err());
        assert!(validate("ploki{{{maxima}}}").is_err());
    }

    #[test]
    fn test_validate_player_name_says_how_to_write_a_brace() {
        use crate::yaml::validate_player_name;
        use counter::Counter;
        use std::collections::HashSet;

        let error = validate_player_name(
            &"ploki{maxima}".to_string(),
            &HashSet::new(),
            &mut Counter::new(),
        )
        .unwrap_err()
        .0
        .to_string();
        assert!(error.contains("Found {maxima}"), "{error}");
        assert!(error.contains("double it: {{ or }}"), "{error}");
    }

    #[test]
    fn test_ap_name_with_percent_signs() {
        let mut counter = Counter::new();
        assert_eq!(get_ap_player_name("foo%number%", &mut counter), "foo1");
        assert_eq!(get_ap_player_name("foo%number%", &mut counter), "foo2");
        assert_eq!(get_ap_player_name("bar%player%", &mut counter), "bar3");
        assert_eq!(get_ap_player_name("100%%", &mut counter), "100%");
        assert_eq!(get_ap_player_name("a%%number%%", &mut counter), "a%number%");
    }

    /// What Archipelago's `handle_name` gives for each, checked against it
    #[test]
    fn test_ap_name_percent_signs_are_not_every_field() {
        let mut counter = Counter::new();
        // Only `{number}` and `{player}` have a spelling with percent signs, in lowercase
        assert_eq!(get_ap_player_name("a%NUMBER%", &mut counter), "a%NUMBER%");
        assert_eq!(get_ap_player_name("a%PLAYER%", &mut counter), "a%PLAYER%");
        assert_eq!(get_ap_player_name("a%Number%", &mut counter), "a%Number%");
        // `%%` is a percent sign, read before the fields
        assert_eq!(get_ap_player_name("a%%player%", &mut counter), "a%player%");
        assert_eq!(get_ap_player_name("a%player%%", &mut counter), "a%player%");
        // `{%number%}` becomes `{{number}}`, which is the text `{number}`
        assert_eq!(get_ap_player_name("a{%number%}", &mut counter), "a{number}");
    }

    #[test]
    fn test_validate_player_name_takes_a_field_spelled_with_percent_signs_in_braces() {
        use crate::yaml::validate_player_name;
        use std::collections::HashSet;

        let name = validate_player_name(
            &"a{%number%}".to_string(),
            &HashSet::new(),
            &mut Counter::new(),
        );
        assert_eq!(name.unwrap(), "a{number}");
    }

    #[test]
    fn test_ap_name_doubled_braces_are_not_numbered() {
        use crate::yaml::validate_player_name;
        use std::collections::HashSet;

        let mut players_in_room = HashSet::new();
        let mut player_counter = Counter::new();
        let name = validate_player_name(
            &"p{{number}}".to_string(),
            &players_in_room,
            &mut player_counter,
        )
        .unwrap();
        assert_eq!(name, "p{number}");
        players_in_room.insert(name.to_lowercase());

        assert!(validate_player_name(
            &"p{{number}}".to_string(),
            &players_in_room,
            &mut player_counter
        )
        .is_err());
    }

    #[test]
    fn test_validate_player_name_takes_letters_beyond_ascii() {
        use crate::yaml::validate_player_name;
        use std::collections::HashSet;

        for name in ["Zoë", "Straße", "ΟΔΟΣ", "日本語", "Ꭰ", "🦀"] {
            let validated =
                validate_player_name(&name.to_string(), &HashSet::new(), &mut Counter::new());
            assert_eq!(validated.unwrap(), name);
        }
    }

    #[test]
    fn test_validate_player_name_refuses_letters_newer_than_the_generator() {
        use crate::yaml::validate_player_name;
        use std::collections::HashSet;

        // A Latin letter of Unicode 16, one of Garay (16) and one of Beria Erfe (17)
        for name in ["a\u{A7CB}", "\u{10D50}", "x\u{16EB8}"] {
            let validated =
                validate_player_name(&name.to_string(), &HashSet::new(), &mut Counter::new());
            assert!(validated.is_err(), "{name:?}");
        }
    }

    /// The letters refused were found with these tables: newer ones can lowercase or fold more
    /// letters than the generator's Python does. If this fails, compare `lower()` and
    /// `casefold()` of every code point in the generator's Python against Rust's
    /// `to_lowercase()` and `caseless::default_case_fold_str` again, and update
    /// `LETTERS_NEWER_THAN_THE_GENERATOR`.
    #[test]
    fn test_unicode_tables_are_the_ones_the_refused_letters_were_found_with() {
        assert_eq!(char::UNICODE_VERSION, (17, 0, 0));
        assert_eq!(caseless::UNICODE_VERSION, (16, 0, 0));
    }

    #[test]
    fn test_long_name_warnings_for_a_name_archipelago_cuts() {
        use crate::yaml::long_name_warnings;

        let document = "name: x\ngame: Clique\nClique: {}\n";
        assert!(long_name_warnings("Sixteen Letters!", document).is_empty());
        // 16 once `{number}` is filled in
        assert!(long_name_warnings("Fifteen Letters{number}", document).is_empty());

        let warnings = long_name_warnings("Seventeen letters", document);
        assert_eq!(
            warnings,
            [
                "The name 'Seventeen letters' is longer than the 16 characters Archipelago keeps: \
              it will be 'Seventeen letter'."
            ]
        );
    }

    #[test]
    fn test_long_name_warnings_for_a_name_a_trigger_sets() {
        use crate::yaml::long_name_warnings;

        let document = r#"
name: Short
game: Clique
triggers:
  - option_category: Clique
    option_name: hard_mode
    option_result: true
    options:
      null:
        name: A name much too long
Clique:
  hard_mode: true
"#;
        assert_eq!(
            long_name_warnings("Short", document),
            [
                "A trigger in the YAML of 'Short' can change its name to 'A name much too long', \
              longer than the 16 characters Archipelago keeps: it would be 'A name much too'."
            ]
        );
    }

    #[test]
    fn test_slot_names_are_counted_in_slot_order_for_each_yaml() {
        use crate::db::{BundleId, Json, YamlId, YamlValidationStatus, YamlWithoutContent};
        use crate::yaml::compute_ap_slot_names;

        let yaml = |name: &str| YamlWithoutContent {
            id: YamlId::new_v4(),
            player_name: name.to_string(),
            game: "Clique".into(),
            owner_id: 1,
            features: Json(Default::default()),
            validation_status: YamlValidationStatus::Unknown,
            patch: None,
            bundle_id: BundleId::new_v4(),
            password: None,
            created_at: chrono::DateTime::UNIX_EPOCH.naive_utc(),
            last_edited_by_name: None,
            location_counts: None,
        };
        // In slot order: `b.yaml`, `Player{number}.yaml`, `Player{number}_0.yaml`
        let yamls = [yaml("Player{number}"), yaml("Player{number}"), yaml("b")];
        let names = compute_ap_slot_names(&yamls);

        // Two YAMLs of the same name each get their own
        assert_eq!(names[&yamls[2].id], "b");
        assert_eq!(names[&yamls[0].id], "Player1");
        assert_eq!(names[&yamls[1].id], "Player2");
    }

    #[test]
    fn test_ap_name_is_cut_at_16_characters_not_bytes() {
        let mut counter = Counter::new();
        let name = "é".repeat(20);
        assert_eq!(get_ap_player_name(&name, &mut counter), "é".repeat(16));
        assert_eq!(
            get_ap_player_name("  日本語日本語日本語日本語日本語日本語", &mut counter),
            "日本語日本語日本語日本語日本語日"
        );
    }

    #[test]
    fn test_validate_player_name_duplicates_are_found_as_archipelago_lowercases() {
        use crate::yaml::validate_player_name;
        use std::collections::HashSet;

        let mut players_in_room = HashSet::new();
        let mut player_counter = Counter::new();
        for name in ["ΟΔΟΣ", "Straße"] {
            let name =
                validate_player_name(&name.to_string(), &players_in_room, &mut player_counter)
                    .unwrap();
            players_in_room.insert(name.to_lowercase());
        }

        // Python's `lower()` makes both `οδος`, with a final sigma
        assert!(
            validate_player_name(&"οδος".to_string(), &players_in_room, &mut player_counter)
                .is_err()
        );
        // But not `straße` and `strasse`: Archipelago takes the two
        assert!(validate_player_name(
            &"Strasse".to_string(),
            &players_in_room,
            &mut player_counter
        )
        .is_ok());
    }

    #[test]
    fn test_validate_player_name_case_insensitive_duplicate() {
        use crate::yaml::validate_player_name;
        use counter::Counter;
        use std::collections::HashSet;

        let mut players_in_room = HashSet::new();
        let mut player_counter = Counter::new();

        let name = validate_player_name(
            &"player{NUMBER}".to_string(),
            &players_in_room,
            &mut player_counter,
        );
        assert!(name.is_ok());
        assert_eq!(name.as_ref().unwrap(), "player");
        players_in_room.insert(name.unwrap().to_lowercase());

        assert!(
            validate_player_name(&"Player".to_string(), &players_in_room, &mut player_counter)
                .is_err()
        );
    }

    #[test]
    fn test_parse_raw_yamls_valid() {
        use crate::yaml::parse_raw_yamls;

        let valid_single = r#"
name: Player1
game: A Link to the Past
"#;
        assert!(parse_raw_yamls(&[valid_single]).is_ok());

        let valid_multiple = r#"
name: Player1
game: A Link to the Past
---
name: Player2
game: Super Metroid
"#;
        assert!(parse_raw_yamls(&[valid_multiple]).is_ok());
    }

    #[test]
    fn test_parse_uploaded_files_keeps_each_file_a_bundle_of_its_own() {
        use crate::yaml::parse_uploaded_files;

        let alone = "name: Player1\ngame: A Link to the Past\n";
        let together = "name: Player2\ngame: Super Metroid\n---\nname: Player3\ngame: Clique\n";
        let also_alone = "---\nname: Player4\ngame: APQuest\n---\n";
        let upload = parse_uploaded_files(&[alone, together, also_alone]).unwrap();

        let names = Vec::from_iter(
            upload
                .documents
                .iter()
                .map(|(_, parsed)| parsed.name.as_str()),
        );
        assert_eq!(names, ["Player1", "Player2", "Player3", "Player4"]);
        assert_eq!(upload.file_of_document, [0, 1, 1, 2]);
    }

    #[test]
    fn test_parse_uploaded_files_refuses_the_upload_if_a_file_is_invalid() {
        use crate::yaml::parse_uploaded_files;

        let valid = "name: Player1\ngame: A Link to the Past\n";
        let invalid = "name: Player2\n";
        assert!(parse_uploaded_files(&[valid, invalid]).is_err());
    }

    #[test]
    fn test_parse_raw_yamls_takes_values_the_lobby_doesnt_read() {
        use crate::yaml::parse_raw_yamls;

        // Valid YAML that Archipelago reads, in options the lobby never looks at
        let non_finite = r#"
name: Player1
game: A Link to the Past
A Link to the Past:
  a: .inf
  b: -.inf
  c: .nan
"#;
        assert!(parse_raw_yamls(&[non_finite]).is_ok());
    }

    #[test]
    fn test_parse_raw_yamls_takes_any_number_of_comments_in_a_row() {
        use crate::yaml::parse_raw_yamls;

        // A long run of comment lines, in each place a YAML can have one. People comment out
        // whole blocks of options, and a template explains its options at length.
        let comments = |indent: &str| format!("{indent}# a comment\n").repeat(500);
        let places = [
            ("before everything", "{c0}name: Player1\ngame: A Link to the Past\n"),
            (
                "between two keys",
                "name: Player1\n{c0}game: A Link to the Past\n",
            ),
            (
                "before the first option of a game",
                "name: Player1\ngame: A Link to the Past\nA Link to the Past:\n{c2}  goal: ganon\n",
            ),
            (
                "between two options",
                "name: Player1\ngame: A Link to the Past\nA Link to the Past:\n  goal: ganon\n{c2}  mode: open\n",
            ),
            (
                "between two items of a list",
                "name: Player1\ngame: A Link to the Past\nA Link to the Past:\n  start_inventory:\n    - Bow\n{c4}    - Hookshot\n",
            ),
            (
                "inside the weights of an option",
                "name: Player1\ngame: A Link to the Past\nA Link to the Past:\n  goal:\n{c4}    ganon: 50\n{c4}    pedestal: 50\n",
            ),
            ("after everything", "name: Player1\ngame: A Link to the Past\n{c0}"),
        ];

        for (place, yaml) in places {
            let yaml = yaml
                .replace("{c0}", &comments(""))
                .replace("{c2}", &comments("  "))
                .replace("{c4}", &comments("    "));
            let result = parse_raw_yamls(&[&yaml]);
            assert!(
                result.is_ok(),
                "comments {place}: {}",
                result.unwrap_err().0
            );
        }
    }

    #[test]
    fn test_parse_raw_yamls_duplicate_name_keys() {
        use crate::yaml::parse_raw_yamls;

        let duplicate_name = r#"
name: Player1
game: A Link to the Past
name: Player2
game: Super Metroid
"#;
        let result = parse_raw_yamls(&[duplicate_name]);
        assert!(result.is_err());
        let error_msg = result.unwrap_err().0.to_string();
        assert!(error_msg.contains("forgot to add '---'"));
    }

    #[test]
    fn test_parse_raw_yamls_duplicate_game_keys() {
        use crate::yaml::parse_raw_yamls;

        let duplicate_game = r#"
name: Player1
game: A Link to the Past
game: Super Metroid
"#;
        let result = parse_raw_yamls(&[duplicate_game]);
        assert!(result.is_err());
        let error_msg = result.unwrap_err().0.to_string();
        assert!(error_msg.contains("forgot to add '---'"));
    }

    #[test]
    fn test_parse_raw_yamls_both_duplicate_keys() {
        use crate::yaml::parse_raw_yamls;

        let both_duplicate = r#"
name: Player1
game: A Link to the Past
name: Player2
game: Super Metroid
"#;
        let result = parse_raw_yamls(&[both_duplicate]);
        assert!(result.is_err());
        let error_msg = result.unwrap_err().0.to_string();
        assert!(error_msg.contains("forgot to add '---'"));
    }
}
