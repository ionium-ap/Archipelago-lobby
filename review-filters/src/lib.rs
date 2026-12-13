//! Filters that flag the YAMLs of a room for its reviewers.
//!
//! A filter is a rule from [`rules`] with a description. Some are builtin, either written in
//! code or as JSON files in `review-filters/builtins/`, and the others are defined by a room's
//! reviewers. Filters are exported and imported as [`FilterExport`].

use std::collections::BTreeMap;

use saphyr::{LoadableYamlNode, YamlOwned as Value};
use serde::{Deserialize, Serialize};

pub mod builtin;
pub mod expr;
pub mod options;
pub mod rules;
pub mod triggers;

pub use builtin::{BuiltinRule, RoomYaml, builtin_rules};
pub use options::{GameOptions, OptionDefault, OptionDefinitions, OptionKind, OptionValues};
pub use rules::{Outcome, Predicate, Rule, RuleCheck, Severity};

pub const MAX_NAME_LEN: usize = 200;
pub const MAX_DESCRIPTION_LEN: usize = 2000;
/// How many conditions a filter can have, counting groups, in `when` and `then` together
pub const MAX_CONDITIONS: usize = 100;
/// How long a filter's regexes can be
pub const MAX_REGEX_LEN: usize = 1000;

pub fn yaml_value_as_string(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        return Some(s.to_string());
    }
    if let Some(b) = val.as_bool() {
        return Some(b.to_string());
    }
    if let Some(i) = val.as_integer() {
        return Some(i.to_string());
    }
    None
}

/// A rule with what reviewers need to know about it
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Filter {
    #[serde(flatten)]
    pub rule: Rule,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl Filter {
    /// Trims the texts of the filter, and leaves out the ones that are blank
    pub fn normalize(&mut self) {
        self.rule.name = self.rule.name.trim().to_string();
        let trimmed = |text: &Option<String>| {
            text.as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string)
        };
        self.description = trimmed(&self.description);
        self.rule.game = trimmed(&self.rule.game);
    }

    pub fn validate(&self) -> Result<(), String> {
        let name = self.rule.name.trim();
        if name.is_empty() {
            return Err("A filter needs a name".into());
        }
        // Counted in characters, as the editor's `maxlength` counts them, not in UTF-8 bytes
        if name.chars().count() > MAX_NAME_LEN {
            return Err(format!(
                "Filter names can't be longer than {MAX_NAME_LEN} characters"
            ));
        }
        if self
            .description
            .as_ref()
            .is_some_and(|d| d.chars().count() > MAX_DESCRIPTION_LEN)
        {
            return Err(format!(
                "Filter descriptions can't be longer than {MAX_DESCRIPTION_LEN} characters"
            ));
        }
        if self.rule.game.as_ref().is_some_and(|g| g.trim().is_empty()) {
            return Err("A filter's game can't be blank, leave it out to check every game".into());
        }

        // Checked before `Rule::validate`, which compiles the regexes with a larger limit
        // than evaluation does
        let mut conditions = 0;
        let predicates = self
            .rule
            .when
            .iter()
            .chain(std::iter::once(&self.rule.then));
        for predicate in predicates {
            validate_conditions(predicate, &mut conditions)
                .map_err(|e| format!("Filter \"{name}\": {e}"))?;
        }

        self.rule
            .validate()
            .map_err(|e| format!("Filter \"{name}\": {e}"))
    }
}

/// What `Rule::validate` lets through and shouldn't: groups with nothing in them, which are
/// always true for "all of", too many conditions, and regexes that evaluation can't compile
fn validate_conditions(predicate: &Predicate, conditions: &mut usize) -> Result<(), String> {
    *conditions += 1;
    if *conditions > MAX_CONDITIONS {
        return Err(format!(
            "A filter can't have more than {MAX_CONDITIONS} conditions"
        ));
    }

    match predicate {
        Predicate::Check { check, .. } => {
            if let RuleCheck::Regex { pattern } | RuleCheck::NotRegex { pattern } = check {
                if pattern.len() > MAX_REGEX_LEN {
                    return Err(format!(
                        "Regexes can't be longer than {MAX_REGEX_LEN} characters"
                    ));
                }
                // The same limit as evaluation, so that what's saved can be evaluated
                regex::RegexBuilder::new(pattern)
                    .size_limit(rules::REGEX_SIZE_LIMIT)
                    .build()
                    .map_err(|e| format!("Invalid regex: {e}"))?;
            }
            Ok(())
        }
        Predicate::And { predicates }
        | Predicate::Or { predicates }
        | Predicate::AtLeast { predicates, .. } => {
            if predicates.is_empty() {
                return Err("A group needs at least one condition in it".into());
            }
            for predicate in predicates {
                validate_conditions(predicate, conditions)?;
            }
            Ok(())
        }
        Predicate::Not { predicate } => validate_conditions(predicate, conditions),
        Predicate::Expression { expression } => expr::parse(expression)
            .map(|_| ())
            .map_err(|e| format!("Invalid expression: {e}")),
        // `Rule::validate` checks that it compares numbers
        Predicate::Locations { .. } => Ok(()),
    }
}

pub const EXPORT_VERSION: u32 = 1;

/// The JSON that filters are exported as
#[derive(Debug, Serialize, Deserialize)]
pub struct FilterExport {
    pub version: u32,
    pub filters: Vec<Filter>,
}

impl FilterExport {
    pub fn new(filters: Vec<Filter>) -> Self {
        Self {
            version: EXPORT_VERSION,
            filters,
        }
    }
}

/// Reads filters to import, see [`parse_import_value`]
pub fn parse_import(json: &str, max_filters: usize) -> Result<Vec<Filter>, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("This isn't JSON: {e}"))?;
    parse_import_value(value, max_filters)
}

/// Reads filters to import: an export of the lobby's, a single filter (the format of the
/// builtin files), a list of filters, or an export of a preset of community-ap-tools
/// (`[{"rule": ..., "position": ...}]`). Every filter is validated, unless there are more than
/// `max_filters` of them: validating compiles their regexes, which takes time.
pub fn parse_import_value(
    value: serde_json::Value,
    max_filters: usize,
) -> Result<Vec<Filter>, String> {
    #[derive(Deserialize)]
    struct PresetRule {
        rule: Filter,
        #[serde(default)]
        position: i32,
    }

    // Untagged enums only say that nothing matched, so each format is told apart beforehand,
    // and the error comes from the one the file looks like it is in
    let filters = match &value {
        serde_json::Value::Object(o) if o.contains_key("filters") => {
            if let Some(version) = o.get("version").and_then(|v| v.as_u64())
                && version > EXPORT_VERSION as u64
            {
                return Err(format!(
                    "This export is of version {version}, which is newer than this lobby knows"
                ));
            }
            serde_json::from_value::<FilterExport>(value)
                .map_err(|e| format!("Invalid export: {e}"))?
                .filters
        }
        serde_json::Value::Object(_) => {
            vec![
                serde_json::from_value::<Filter>(value)
                    .map_err(|e| format!("Invalid filter: {e}"))?,
            ]
        }
        serde_json::Value::Array(entries)
            if entries.first().is_some_and(|e| e.get("rule").is_some()) =>
        {
            let mut entries = serde_json::from_value::<Vec<PresetRule>>(value)
                .map_err(|e| format!("Invalid preset export: {e}"))?;
            entries.sort_by_key(|e| e.position);
            entries.into_iter().map(|e| e.rule).collect()
        }
        serde_json::Value::Array(_) => serde_json::from_value::<Vec<Filter>>(value)
            .map_err(|e| format!("Invalid filter list: {e}"))?,
        _ => return Err("Expected an export of filters".into()),
    };

    if filters.len() > max_filters {
        return Err(format!(
            "This file has {} filters, only {max_filters} more fit in the room",
            filters.len()
        ));
    }

    let mut filters = filters;
    for filter in &mut filters {
        filter.normalize();
        filter.validate()?;
    }

    Ok(filters)
}

/// A filter to evaluate, with how results should point back at it
pub struct ActiveFilter<'a> {
    pub id: String,
    pub builtin: bool,
    pub filter: FilterRef<'a>,
}

pub enum FilterRef<'a> {
    Custom(&'a Filter),
    Builtin(&'a dyn BuiltinRule),
}

/// A filter that matched a YAML, or couldn't be evaluated on it
#[derive(Debug, Serialize)]
pub struct Flag {
    pub filter_id: String,
    pub builtin: bool,
    pub name: String,
    pub severity: Severity,
    /// `Fail` when the filter matched, `Error` when it couldn't be evaluated
    pub outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The game the filter matched in, when the YAML can roll more than one
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct YamlEvaluation {
    /// The games the YAML can roll
    pub games: Vec<String>,
    pub flags: Vec<Flag>,
    /// Why the YAML couldn't be read, in which case no filter was evaluated
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parse_error: Option<String>,
}

/// The games a YAML can roll, once each: Archipelago rolls `game` like any other choice, so it
/// can be a name, weights, or a list to pick from (see `triggers::possible_choices`)
pub fn extract_game_names(yaml: &Value) -> Vec<String> {
    let Some(game_val) = yaml.as_mapping_get("game") else {
        return vec![];
    };

    let mut games: Vec<String> = Vec::new();
    for name in triggers::possible_choices(game_val)
        .into_iter()
        .filter_map(Value::as_str)
    {
        if !games.iter().any(|game| game == name) {
            games.push(name.to_string());
        }
    }

    games
}

/// A YAML read, with its triggers applied, for filters to be evaluated on, see
/// [`prepare_yaml`]. Reading a YAML is most of the work of evaluating filters on it, and
/// preparing it first tells which games need their options before it's evaluated.
pub struct PreparedYaml {
    /// The games filters are evaluated for
    games: Vec<String>,
    /// The YAML with its triggers applied, or why it couldn't be read
    resolved: Result<Value, String>,
}

impl PreparedYaml {
    /// The games filters are evaluated for, whose options they compare values with. None when
    /// the YAML couldn't be read, as no filter is evaluated then.
    pub fn games(&self) -> &[String] {
        match self.resolved {
            Ok(_) => &self.games,
            Err(_) => &[],
        }
    }
}

/// Reads a YAML and applies its triggers. `fallback_game` is used when the YAML doesn't say
/// which games it can roll.
pub fn prepare_yaml(content: &str, fallback_game: &str) -> PreparedYaml {
    let unreadable = |error: String| PreparedYaml {
        games: vec![fallback_game.to_string()],
        resolved: Err(error),
    };
    let parsed = match Value::load_from_str(content) {
        Ok(docs) => docs.into_iter().find(|doc| doc.is_mapping()),
        Err(e) => return unreadable(e.to_string()),
    };
    let Some(yaml) = parsed else {
        return unreadable("The YAML has no options in it".into());
    };

    // With the games the triggers could set, and those they could replace
    let (resolved, mut games) = triggers::resolve_triggers_and_games(&yaml);
    if games.is_empty() {
        games.push(fallback_game.to_string());
    }

    PreparedYaml {
        games,
        resolved: Ok(resolved),
    }
}

/// Evaluates filters on a YAML, after applying its triggers. See [`prepare_yaml`] and
/// [`evaluate_prepared`], which this does both of, for a YAML whose locations weren't counted.
pub fn evaluate_yaml(
    content: &str,
    fallback_game: &str,
    player_name: &str,
    filters: &[ActiveFilter<'_>],
    options: &OptionDefinitions,
    room_yamls: &[RoomYaml],
) -> YamlEvaluation {
    evaluate_prepared(
        prepare_yaml(content, fallback_game),
        player_name,
        filters,
        options,
        None,
        room_yamls,
    )
}

/// How many locations a YAML has in each game it can roll, by game name, as validation counted
/// them: one roll of its options
pub type LocationCounts = BTreeMap<String, u32>;

/// Evaluates filters on a prepared YAML. `options` are those of the games known, which filters
/// compare values with (see [`options`]). `location_counts` are the YAML's, when validation
/// counted them, which conditions on the location count compare with. `room_yamls` are the
/// players of the room, for the builtins that look at the whole room.
pub fn evaluate_prepared(
    prepared: PreparedYaml,
    player_name: &str,
    filters: &[ActiveFilter<'_>],
    options: &OptionDefinitions,
    location_counts: Option<&LocationCounts>,
    room_yamls: &[RoomYaml],
) -> YamlEvaluation {
    let PreparedYaml { games, resolved } = prepared;
    let resolved = match resolved {
        Ok(resolved) => resolved,
        Err(error) => {
            return YamlEvaluation {
                games,
                flags: vec![],
                parse_error: Some(error),
            };
        }
    };
    let multi_game = games.len() > 1;

    let mut flags = Vec::new();
    for game in &games {
        let game_options = options.get(game).map(|options| options.as_ref());
        let locations = location_counts.and_then(|counts| counts.get(game)).copied();
        for active in filters {
            let result = match active.filter {
                FilterRef::Custom(filter) => rules::evaluate_rule_with_locations(
                    &filter.rule,
                    &resolved,
                    game,
                    game_options,
                    locations,
                ),
                FilterRef::Builtin(rule) => rule.evaluate(
                    &resolved,
                    game,
                    game_options,
                    locations,
                    player_name,
                    room_yamls,
                ),
            };
            if !matches!(result.outcome, Outcome::Fail | Outcome::Error) {
                continue;
            }
            flags.push(Flag {
                filter_id: active.id.clone(),
                builtin: active.builtin,
                name: result.rule_name,
                severity: result.severity,
                outcome: result.outcome,
                detail: result.detail,
                game: multi_game.then(|| game.clone()),
            });
        }
    }

    YamlEvaluation {
        games,
        flags,
        parse_error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter(json: &str) -> Filter {
        serde_json::from_str(json).unwrap()
    }

    fn custom<'a>(id: &str, filter: &'a Filter) -> ActiveFilter<'a> {
        ActiveFilter {
            id: id.into(),
            builtin: false,
            filter: FilterRef::Custom(filter),
        }
    }

    const DEATH_LINK: &str = r#"{
        "name": "Death link",
        "description": "Death link is on",
        "game": null,
        "when": null,
        "then": {"type": "check", "path": "death_link", "check": {"type": "truthy"}},
        "severity": "warning"
    }"#;

    #[test]
    fn test_every_builtin_filter_is_valid() {
        // Loading them panics on an invalid one
        let ids = builtin_rules().iter().map(|r| r.id()).collect::<Vec<_>>();
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(
            ids.len(),
            unique.len(),
            "builtin ids should be unique: {ids:?}"
        );
    }

    #[test]
    fn test_filter_round_trips_with_description() {
        let f = filter(DEATH_LINK);
        assert_eq!(f.description.as_deref(), Some("Death link is on"));
        let json = serde_json::to_string(&f).unwrap();
        let again: Filter = serde_json::from_str(&json).unwrap();
        assert_eq!(again.rule.name, "Death link");
        assert_eq!(again.description.as_deref(), Some("Death link is on"));
    }

    #[test]
    fn test_filter_without_description_has_none() {
        let f = filter(
            r#"{"name": "x", "then": {"type": "check", "path": "a", "check": {"type": "exists"}}, "severity": "info"}"#,
        );
        assert!(f.description.is_none());
        assert!(f.rule.game.is_none());
        assert!(!serde_json::to_string(&f).unwrap().contains("description"));
    }

    #[test]
    fn test_normalize_trims_and_drops_blanks() {
        let mut f = filter(DEATH_LINK);
        f.rule.name = "  Death link ".into();
        f.description = Some("   ".into());
        f.rule.game = Some(" Celeste ".into());
        f.normalize();
        assert_eq!(f.rule.name, "Death link");
        assert!(f.description.is_none());
        assert_eq!(f.rule.game.as_deref(), Some("Celeste"));

        f.rule.game = Some("  ".into());
        f.normalize();
        assert!(f.rule.game.is_none());
    }

    #[test]
    fn test_validate_rejects_blank_name() {
        let mut f = filter(DEATH_LINK);
        f.rule.name = "  ".into();
        assert!(f.validate().is_err());
    }

    #[test]
    fn test_validate_counts_characters_not_bytes() {
        // Three UTF-8 bytes each, so these fit in characters but not in bytes
        let mut f = filter(DEATH_LINK);
        f.rule.name = "名".repeat(MAX_NAME_LEN);
        f.description = Some("説".repeat(MAX_DESCRIPTION_LEN));
        assert_eq!(f.validate(), Ok(()));

        f.rule.name.push('名');
        assert!(f.validate().is_err());

        f.rule.name = "Death link".into();
        f.description.as_mut().unwrap().push('説');
        assert!(f.validate().is_err());
    }

    #[test]
    fn test_evaluate_flags_matching_yaml() {
        let f = filter(DEATH_LINK);
        let filters = [custom("1", &f)];
        let yaml = "name: P1\ngame: Test\nTest:\n  death_link: true\n";
        let eval = evaluate_yaml(yaml, "Test", "P1", &filters, &OptionDefinitions::new(), &[]);
        assert_eq!(eval.games, vec!["Test"]);
        assert_eq!(eval.flags.len(), 1);
        assert_eq!(eval.flags[0].filter_id, "1");
        assert_eq!(eval.flags[0].outcome, Outcome::Fail);
        assert!(eval.flags[0].game.is_none());

        let yaml = "name: P1\ngame: Test\nTest:\n  death_link: false\n";
        let eval = evaluate_yaml(yaml, "Test", "P1", &filters, &OptionDefinitions::new(), &[]);
        assert!(eval.flags.is_empty());
    }

    #[test]
    fn test_evaluate_applies_triggers() {
        let f = filter(DEATH_LINK);
        let filters = [custom("1", &f)];
        let yaml = r#"
name: P1
game: Test
Test:
  death_link: false
  goal: hard
triggers:
  - option_category: Test
    option_name: goal
    option_result: hard
    options:
      Test:
        death_link: true
"#;
        let eval = evaluate_yaml(yaml, "Test", "P1", &filters, &OptionDefinitions::new(), &[]);
        assert_eq!(eval.flags.len(), 1);
    }

    #[test]
    fn test_evaluate_multi_game_names_the_game() {
        let f = filter(DEATH_LINK);
        let filters = [custom("1", &f)];
        let yaml = r#"
name: P1
game:
  A: 1
  B: 1
  C: 0
A:
  death_link: true
B:
  death_link: false
"#;
        let eval = evaluate_yaml(
            yaml,
            "Random",
            "P1",
            &filters,
            &OptionDefinitions::new(),
            &[],
        );
        assert_eq!(eval.games, vec!["A", "B"]);
        assert_eq!(eval.flags.len(), 1);
        assert_eq!(eval.flags[0].game.as_deref(), Some("A"));
    }

    #[test]
    fn test_game_names_are_every_game_archipelago_could_roll() {
        let games = |game: &str| {
            let raw = format!("name: P1\ngame:{game}\n");
            let yaml = Value::load_from_str(&raw).unwrap().remove(0);
            extract_game_names(&yaml)
        };

        assert_eq!(games(" A"), vec!["A"]);
        // Weights go through Python's `int()`: decimals are cut down, text and `true` are read
        assert_eq!(
            games("\n  A: 2.5\n  B: 0.5\n  C: '3'\n  D: true\n  E: 0\n  F: -1\n  G: '1.5'"),
            vec!["A", "C", "D"]
        );
        // YAML 1.1 booleans, which Archipelago reads
        assert_eq!(games("\n  A: on\n  B: off"), vec!["A"]);
        // A list is picked from at random
        assert_eq!(games(" [A, B, A]"), vec!["A", "B"]);
        assert_eq!(games("\n  - A\n  - B"), vec!["A", "B"]);
    }

    #[test]
    fn test_prepared_games_are_those_evaluated() {
        let prepared = prepare_yaml("name: P1\ngame: [A, B]\n", "Fallback");
        assert_eq!(prepared.games(), ["A", "B"]);
        // Without a game, the fallback is evaluated
        let prepared = prepare_yaml("name: P1\n", "Fallback");
        assert_eq!(prepared.games(), ["Fallback"]);
        // Nothing is evaluated on a YAML that can't be read, so it needs no options, though
        // the page shows the fallback as its game
        let prepared = prepare_yaml("a: [", "Fallback");
        assert!(prepared.games().is_empty());
        let eval = evaluate_prepared(prepared, "P1", &[], &OptionDefinitions::new(), None, &[]);
        assert_eq!(eval.games, vec!["Fallback"]);
        assert!(eval.parse_error.is_some());
    }

    #[test]
    fn test_evaluate_checks_games_triggers_could_set() {
        let f = filter(DEATH_LINK);
        let filters = [custom("1", &f)];
        let yaml = r#"
name: P1
game:
  A: 1
linked_options:
  - name: never
    percentage: 0
    options:
      null:
        game: D
  - name: sometimes
    percentage: 10
    options:
      null:
        +game:
          E: 1
triggers:
  - option_category: A
    option_name: mode
    option_result: hard
    options:
      null:
        game: B
A:
  mode: hard
  death_link: true
  triggers:
    - option_category: A
      option_name: mode
      option_result: hard
      options:
        null:
          game: C
B:
  death_link: true
C:
  death_link: true
D:
  death_link: true
E:
  death_link: true
"#;
        let eval = evaluate_yaml(yaml, "A", "P1", &filters, &OptionDefinitions::new(), &[]);
        // A when nothing fires, E when the linked option does, and B when the trigger does.
        // The game section's trigger runs after the game is rolled, and D's never fires.
        assert_eq!(eval.games, vec!["A", "E", "B"]);
        let flagged: Vec<_> = eval.flags.iter().map(|f| f.game.as_deref()).collect();
        assert_eq!(flagged, vec![Some("A"), Some("E"), Some("B")]);
    }

    #[test]
    fn test_evaluate_runs_builtins_with_room() {
        let rule = builtin_rules()
            .iter()
            .find(|r| r.id() == "no_cross_plando")
            .unwrap();
        let filters = [ActiveFilter {
            id: rule.id().into(),
            builtin: true,
            filter: FilterRef::Builtin(rule.as_ref()),
        }];
        let room = [
            RoomYaml {
                player_name: "P1".into(),
            },
            RoomYaml {
                player_name: "P2".into(),
            },
        ];
        let yaml = "name: P1\ngame: Test\nTest:\n  plando_items:\n    - items:\n        Sword: 1\n      world: P2\n";
        let eval = evaluate_yaml(
            yaml,
            "Test",
            "P1",
            &filters,
            &OptionDefinitions::new(),
            &room,
        );
        assert_eq!(eval.flags.len(), 1);
        assert!(eval.flags[0].builtin);
        assert_eq!(eval.flags[0].severity, Severity::Error);
    }

    fn lego_options() -> OptionDefinitions {
        let named_range = |names: &[(&str, i64)], range| OptionValues {
            kind: OptionKind::Range,
            names: names.iter().map(|(n, v)| (n.to_string(), *v)).collect(),
            range: Some(range),
            default: None,
        };
        let options = GameOptions::from([
            (
                "minikit_goal_amount".to_string(),
                named_range(&[("use_percentage_option", -1)], (1, 360)),
            ),
            (
                "complete_levels_goal_amount_percentage".to_string(),
                named_range(&[("disabled", 0)], (1, 100)),
            ),
            (
                "goal".to_string(),
                OptionValues {
                    kind: OptionKind::Choice,
                    names: [
                        ("defeat_vader".to_string(), 0),
                        ("minikits".to_string(), 1),
                        ("off".to_string(), 2),
                    ]
                    .into(),
                    range: None,
                    default: None,
                },
            ),
            (
                "death_link".to_string(),
                OptionValues {
                    kind: OptionKind::Toggle,
                    names: Default::default(),
                    range: None,
                    default: None,
                },
            ),
        ]);
        OptionDefinitions::from([("Lego".to_string(), std::sync::Arc::new(options))])
    }

    fn flagged(filter: &Filter, yaml: &str, options: &OptionDefinitions) -> bool {
        let filters = [custom("1", filter)];
        !evaluate_yaml(yaml, "Lego", "P1", &filters, options, &[])
            .flags
            .is_empty()
    }

    #[test]
    fn test_named_values_compare_as_their_numbers() {
        let named = "name: P1\ngame: Lego\nLego:\n  minikit_goal_amount: use_percentage_option\n  complete_levels_goal_amount_percentage: disabled\n";
        let numbers = "name: P1\ngame: Lego\nLego:\n  minikit_goal_amount: -1\n  complete_levels_goal_amount_percentage: 0\n";
        let options = lego_options();

        let less_than = filter_with_then(
            r#"{"type": "or", "predicates": [
                {"type": "check", "path": "minikit_goal_amount", "check": {"type": "less_than", "value": 0}},
                {"type": "check", "path": "complete_levels_goal_amount_percentage", "check": {"type": "less_than", "value": 1}}
            ]}"#,
        );
        assert!(flagged(&less_than, named, &options));
        assert!(flagged(&less_than, numbers, &options));

        let equals = filter_with_then(
            r#"{"type": "check", "path": "minikit_goal_amount", "check": {"type": "equals", "value": "use_percentage_option"}}"#,
        );
        assert!(flagged(&equals, named, &options));
        assert!(flagged(&equals, numbers, &options));

        let not_equals = filter_with_then(
            r#"{"type": "check", "path": "minikit_goal_amount", "check": {"type": "not_equals", "value": "-1"}}"#,
        );
        assert!(!flagged(&not_equals, named, &options));
        assert!(!flagged(&not_equals, numbers, &options));

        let truthy = filter_with_then(
            r#"{"type": "check", "path": "complete_levels_goal_amount_percentage", "check": {"type": "truthy"}}"#,
        );
        assert!(!flagged(&truthy, named, &options));
        assert!(!flagged(&truthy, numbers, &options));

        // A name that stands for a number other than 0 isn't on for it, it's read as a name
        let minikits_on = filter_with_then(
            r#"{"type": "check", "path": "minikit_goal_amount", "check": {"type": "truthy"}}"#,
        );
        assert!(!flagged(&minikits_on, named, &options));
        assert!(flagged(&minikits_on, numbers, &options));

        // Without the definitions, values compare as they're written
        let unknown = OptionDefinitions::new();
        assert!(!flagged(&less_than, named, &unknown));
        assert!(flagged(&less_than, numbers, &unknown));
        assert!(flagged(&equals, named, &unknown));
        assert!(!flagged(&equals, numbers, &unknown));
    }

    #[test]
    fn test_choices_and_toggles_compare_as_their_numbers() {
        let options = lego_options();
        let goal = filter_with_then(
            r#"{"type": "check", "path": "goal", "check": {"type": "equals", "value": "minikits"}}"#,
        );
        assert!(flagged(&goal, "game: Lego\nLego:\n  goal: 1\n", &options));
        assert!(flagged(
            &goal,
            "game: Lego\nLego:\n  goal: Minikits\n",
            &options
        ));
        assert!(flagged(
            &goal,
            "game: Lego\nLego:\n  goal:\n    defeat_vader: 1\n    1: 1\n",
            &options
        ));
        assert!(!flagged(&goal, "game: Lego\nLego:\n  goal: 0\n", &options));

        // A choice is on or off by its name, not by whether its number is 0
        let goal_on =
            filter_with_then(r#"{"type": "check", "path": "goal", "check": {"type": "truthy"}}"#);
        assert!(!flagged(
            &goal_on,
            "game: Lego\nLego:\n  goal: off\n",
            &options
        ));
        assert!(!flagged(
            &goal_on,
            "game: Lego\nLego:\n  goal: defeat_vader\n",
            &options
        ));

        let death_link = filter_with_then(
            r#"{"type": "check", "path": "death_link", "check": {"type": "equals", "value": "true"}}"#,
        );
        for on in ["true", "on", "1", "'yes'"] {
            let yaml = format!("game: Lego\nLego:\n  death_link: {on}\n");
            assert!(flagged(&death_link, &yaml, &options), "{on}");
        }
        assert!(!flagged(
            &death_link,
            "game: Lego\nLego:\n  death_link: off\n",
            &options
        ));
    }

    #[test]
    fn test_expression_filters() {
        let filter = filter_with_then(
            r#"{"type": "expression", "expression": "minikit_goal_amount * 2 < 0"}"#,
        );
        assert_eq!(filter.validate(), Ok(()));
        let options = lego_options();
        assert!(flagged(
            &filter,
            "game: Lego\nLego:\n  minikit_goal_amount: use_percentage_option\n",
            &options
        ));
        assert!(!flagged(
            &filter,
            "game: Lego\nLego:\n  minikit_goal_amount: 5\n",
            &options
        ));

        let bad = filter_with_then(r#"{"type": "expression", "expression": "a + b"}"#);
        assert!(bad.validate().unwrap_err().contains("needs a comparison"));

        // Dividing by what could be 0 is reported on the YAML
        let divide = filter_with_then(
            r#"{"type": "expression", "expression": "10 / complete_levels_goal_amount_percentage > 1"}"#,
        );
        let filters = [custom("1", &divide)];
        let yaml = "game: Lego\nLego:\n  complete_levels_goal_amount_percentage: disabled\n";
        let eval = evaluate_yaml(yaml, "Lego", "P1", &filters, &options, &[]);
        assert_eq!(eval.flags[0].outcome, Outcome::Error);
    }

    #[test]
    fn test_conditions_that_cant_be_evaluated_in_groups() {
        let options = lego_options();
        let yaml = "game: Lego\nLego:\n  complete_levels_goal_amount_percentage: disabled\n";
        let broken = r#"{"type": "expression", "expression": "10 / complete_levels_goal_amount_percentage > 1"}"#;
        let holds = r#"{"type": "expression", "expression": "1 > 0"}"#;
        let fails = r#"{"type": "expression", "expression": "0 > 1"}"#;
        let outcome = |then: String| {
            let filter = filter_with_then(&then);
            let filters = [custom("1", &filter)];
            let eval = evaluate_yaml(yaml, "Lego", "P1", &filters, &options, &[]);
            eval.flags.first().map(|f| f.outcome.clone())
        };
        for (group, a, b, expected) in [
            ("or", broken, holds, Some(Outcome::Fail)),
            ("or", holds, broken, Some(Outcome::Fail)),
            ("or", broken, fails, Some(Outcome::Error)),
            ("and", broken, fails, None),
            ("and", fails, broken, None),
            ("and", broken, holds, Some(Outcome::Error)),
        ] {
            let then = format!(r#"{{"type": "{group}", "predicates": [{a}, {b}]}}"#);
            assert_eq!(outcome(then), expected, "{group} {a} {b}");
        }
        let at_least = |count: usize| {
            outcome(format!(
                r#"{{"type": "at_least", "count": {count}, "predicates": [{holds}, {broken}, {fails}]}}"#
            ))
        };
        assert_eq!(at_least(1), Some(Outcome::Fail));
        assert_eq!(at_least(2), Some(Outcome::Error));
        assert_eq!(at_least(3), None);

        // A trigger that can't be evaluated matters when the YAML would be flagged
        let with_trigger = |then: &str| {
            let filter = filter(&format!(
                r#"{{"name": "x", "when": {broken}, "then": {then}, "severity": "info"}}"#
            ));
            let filters = [custom("1", &filter)];
            let eval = evaluate_yaml(yaml, "Lego", "P1", &filters, &options, &[]);
            eval.flags.first().map(|f| f.outcome.clone())
        };
        assert_eq!(with_trigger(fails), None);
        assert_eq!(with_trigger(holds), Some(Outcome::Error));
    }

    #[test]
    fn test_random_is_any_case_only_for_options() {
        let options = lego_options();
        let not_random = filter_with_then(
            r#"{"type": "check", "path": "goal", "check": {"type": "not_equals", "value": "Random"}}"#,
        );
        // Free text that happens to be `Random` isn't rolled
        let yaml = "game: Lego\nLego:\n  goal: Random\n";
        assert!(!flagged(&not_random, yaml, &OptionDefinitions::new()));
        // An option reads it as random, which can roll something other than `Random`
        assert!(flagged(&not_random, yaml, &options));
    }

    #[test]
    fn test_random_ranges_compare_with_named_values() {
        let options = lego_options();
        let equals = filter_with_then(
            r#"{"type": "check", "path": "minikit_goal_amount", "check": {"type": "equals", "value": "use_percentage_option"}}"#,
        );
        let yaml = "game: Lego\nLego:\n  minikit_goal_amount: random-range-1-10\n";
        assert!(!flagged(&equals, yaml, &options));
    }

    #[test]
    fn test_evaluate_reports_unparseable_yaml() {
        let eval = evaluate_yaml("a: [", "Test", "P1", &[], &OptionDefinitions::new(), &[]);
        assert!(eval.parse_error.is_some());
        assert!(eval.flags.is_empty());
    }

    #[test]
    fn test_import_formats() {
        let export = format!(r#"{{"version": 1, "filters": [{DEATH_LINK}]}}"#);
        assert_eq!(parse_import(&export, usize::MAX).unwrap().len(), 1);

        let list = format!("[{DEATH_LINK}, {DEATH_LINK}]");
        assert_eq!(parse_import(&list, usize::MAX).unwrap().len(), 2);

        let preset = r#"[
            {"rule": {"name": "second", "game": null, "when": null, "then": {"type": "check", "path": "a", "check": {"type": "exists"}}, "severity": "info"}, "position": 1},
            {"rule": {"name": "first", "game": null, "when": null, "then": {"type": "check", "path": "a", "check": {"type": "exists"}}, "severity": "info"}, "position": 0}
        ]"#;
        let filters = parse_import(preset, usize::MAX).unwrap();
        assert_eq!(filters[0].rule.name, "first");
        assert_eq!(filters[1].rule.name, "second");

        assert!(parse_import("[]", usize::MAX).unwrap().is_empty());

        // A single filter, like the builtin files
        assert_eq!(parse_import(DEATH_LINK, usize::MAX).unwrap().len(), 1);
    }

    fn filter_with_then(then: &str) -> Filter {
        filter(&format!(
            r#"{{"name": "x", "then": {then}, "severity": "info"}}"#
        ))
    }

    #[test]
    fn test_validate_rejects_empty_groups() {
        for group in [
            r#"{"type": "and", "predicates": []}"#,
            r#"{"type": "or", "predicates": []}"#,
            r#"{"type": "not", "predicate": {"type": "or", "predicates": []}}"#,
            r#"{"type": "and", "predicates": [{"type": "or", "predicates": []}]}"#,
        ] {
            let error = filter_with_then(group).validate().unwrap_err();
            assert!(error.contains("at least one condition"), "{group}: {error}");
        }
        assert!(
            filter_with_then(r#"{"type": "and", "predicates": [{"type": "check", "path": "a", "check": {"type": "exists"}}]}"#)
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn test_validate_regexes_with_the_evaluation_limit() {
        // Compiles under the regex crate's default limit, not under evaluation's
        let big = filter_with_then(
            r#"{"type": "check", "path": "a", "check": {"type": "regex", "pattern": "\\w{100}"}}"#,
        );
        assert!(big.validate().unwrap_err().contains("Invalid regex"));

        let long = "a".repeat(MAX_REGEX_LEN + 1);
        let long = filter_with_then(&format!(
            r#"{{"type": "check", "path": "a", "check": {{"type": "regex", "pattern": "{long}"}}}}"#
        ));
        assert!(long.validate().unwrap_err().contains("longer than"));

        let fine = filter_with_then(
            r#"{"type": "check", "path": "a", "check": {"type": "regex", "pattern": "^foo\\d+$"}}"#,
        );
        assert!(fine.validate().is_ok());
    }

    #[test]
    fn test_validate_caps_conditions() {
        let check = r#"{"type": "check", "path": "a", "check": {"type": "exists"}}"#;
        let group = |n: usize| {
            format!(
                r#"{{"type": "or", "predicates": [{}]}}"#,
                vec![check; n].join(",")
            )
        };
        // The group counts as one
        assert!(
            filter_with_then(&group(MAX_CONDITIONS - 1))
                .validate()
                .is_ok()
        );
        let error = filter_with_then(&group(MAX_CONDITIONS))
            .validate()
            .unwrap_err();
        assert!(error.contains("more than"), "{error}");
    }

    #[test]
    fn test_import_counts_before_validating() {
        // Invalid filters, but too many of them is what's reported
        let bad = r#"{"name": "", "then": {"type": "check", "path": "a", "check": {"type": "exists"}}, "severity": "info"}"#;
        let list = format!("[{bad}, {bad}, {bad}]");
        let error = parse_import(&list, 2).unwrap_err();
        assert!(error.contains("only 2 more"), "{error}");
        assert!(parse_import(&list, 3).unwrap_err().contains("needs a name"));
    }

    #[test]
    fn test_import_rejects_bad_input() {
        assert!(parse_import("not json", usize::MAX).is_err());
        assert!(parse_import("42", usize::MAX).is_err());
        assert!(parse_import(r#"{"version": 2, "filters": []}"#, usize::MAX).is_err());
        assert!(parse_import(r#"[{"name": "x"}]"#, usize::MAX).is_err());
        // Valid JSON, invalid filter
        let bad_regex = r#"[{"name": "x", "then": {"type": "check", "path": "a", "check": {"type": "regex", "pattern": "("}}, "severity": "info"}]"#;
        assert!(parse_import(bad_regex, usize::MAX).is_err());
    }

    fn locations_filter(then: &str, when: &str) -> Filter {
        filter(&format!(
            r#"{{"name": "Many locations", "when": {when}, "then": {then}, "severity": "warning"}}"#
        ))
    }

    const MORE_THAN_800: &str =
        r#"{"type": "locations", "check": {"type": "greater_than", "value": 800}}"#;

    fn counts(entries: &[(&str, u32)]) -> LocationCounts {
        entries
            .iter()
            .map(|(game, count)| (game.to_string(), *count))
            .collect()
    }

    fn evaluate_counted(
        yaml: &str,
        filter: &Filter,
        counts: Option<&LocationCounts>,
    ) -> YamlEvaluation {
        evaluate_prepared(
            prepare_yaml(yaml, "A"),
            "P1",
            &[custom("1", filter)],
            &OptionDefinitions::new(),
            counts,
            &[],
        )
    }

    #[test]
    fn test_location_count_is_compared_per_game() {
        let filter = locations_filter(MORE_THAN_800, "null");
        let yaml = "name: P1\ngame: [A, B]\nA: {}\nB: {}\n";

        let eval = evaluate_counted(yaml, &filter, Some(&counts(&[("A", 900), ("B", 100)])));
        let flagged: Vec<_> = eval.flags.iter().map(|f| f.game.as_deref()).collect();
        assert_eq!(flagged, vec![Some("A")]);
        assert_eq!(eval.flags[0].outcome, Outcome::Fail);

        // Exactly 800 isn't more than 800
        let eval = evaluate_counted(yaml, &filter, Some(&counts(&[("A", 800), ("B", 100)])));
        assert!(eval.flags.is_empty());
    }

    #[test]
    fn test_uncounted_yaml_is_left_alone_not_broken() {
        let filter = locations_filter(MORE_THAN_800, "null");
        let yaml = "name: P1\ngame: A\nA: {}\n";
        // No counts at all, or none for the game
        assert!(evaluate_counted(yaml, &filter, None).flags.is_empty());
        assert!(
            evaluate_counted(yaml, &filter, Some(&counts(&[("B", 900)])))
                .flags
                .is_empty()
        );

        // Under "not", still left alone rather than flagged
        let not = locations_filter(
            &format!(r#"{{"type": "not", "predicate": {MORE_THAN_800}}}"#),
            "null",
        );
        assert!(evaluate_counted(yaml, &not, None).flags.is_empty());
    }

    #[test]
    fn test_other_conditions_settle_a_missing_count() {
        let yaml = "name: P1\ngame: A\nA:\n  death_link: true\n";
        let death_link = r#"{"type": "check", "path": "death_link", "check": {"type": "truthy"}}"#;
        let no_death_link =
            r#"{"type": "check", "path": "death_link", "check": {"type": "not_truthy"}}"#;

        // "Any of" with one that holds is flagged without the count
        let any = locations_filter(
            &format!(r#"{{"type": "or", "predicates": [{MORE_THAN_800}, {death_link}]}}"#),
            "null",
        );
        let eval = evaluate_counted(yaml, &any, None);
        assert_eq!(eval.flags.len(), 1);
        assert_eq!(eval.flags[0].outcome, Outcome::Fail);

        // "All of" with one that doesn't hold isn't
        let all = locations_filter(
            &format!(r#"{{"type": "and", "predicates": [{MORE_THAN_800}, {no_death_link}]}}"#),
            "null",
        );
        assert!(evaluate_counted(yaml, &all, None).flags.is_empty());
    }

    #[test]
    fn test_real_error_wins_over_missing_count() {
        let yaml = "name: P1\ngame: A\nA:\n  goal: any\n";
        let broken =
            r#"{"type": "check", "path": "goal", "check": {"type": "regex", "pattern": "("}}"#;
        let all = locations_filter(
            &format!(r#"{{"type": "and", "predicates": [{MORE_THAN_800}, {broken}]}}"#),
            "null",
        );
        let eval = evaluate_counted(yaml, &all, None);
        assert_eq!(eval.flags.len(), 1);
        assert_eq!(eval.flags[0].outcome, Outcome::Error);
    }

    #[test]
    fn test_location_count_as_the_trigger() {
        let death_link = r#"{"type": "check", "path": "death_link", "check": {"type": "truthy"}}"#;
        let filter = locations_filter(death_link, MORE_THAN_800);
        let yaml = "name: P1\ngame: A\nA:\n  death_link: true\n";

        let eval = evaluate_counted(yaml, &filter, Some(&counts(&[("A", 900)])));
        assert_eq!(eval.flags.len(), 1);
        assert!(
            evaluate_counted(yaml, &filter, Some(&counts(&[("A", 100)])))
                .flags
                .is_empty()
        );
        // Can't tell without the count, and it isn't the filter's fault
        assert!(evaluate_counted(yaml, &filter, None).flags.is_empty());
    }

    #[test]
    fn test_location_count_compares_numbers_only() {
        let truthy = locations_filter(
            r#"{"type": "locations", "check": {"type": "truthy"}}"#,
            "null",
        );
        assert!(truthy.validate().is_err());
        let range = locations_filter(
            r#"{"type": "locations", "check": {"type": "range", "min": 100, "max": 500}}"#,
            "null",
        );
        assert!(range.validate().is_ok());
        let equals = locations_filter(
            r#"{"type": "locations", "check": {"type": "equals", "value": "131"}}"#,
            "null",
        );
        let yaml = "name: P1\ngame: A\nA: {}\n";
        assert_eq!(
            evaluate_counted(yaml, &equals, Some(&counts(&[("A", 131)])))
                .flags
                .len(),
            1
        );
    }
}
