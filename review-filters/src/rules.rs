use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use regex::{Regex, RegexBuilder};
use saphyr::YamlOwned as Value;
use serde::{Deserialize, Serialize};

use crate::expr::Condition;
use crate::options::{GameOptions, OptionKind, OptionValues};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Pass,
    Fail,
    Skipped,
    NotPresent,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuleCheck {
    Truthy,
    NotTruthy,
    Equals { value: String },
    NotEquals { value: String },
    GreaterThan { value: i64 },
    LessThan { value: i64 },
    Range { min: i64, max: i64 },
    Regex { pattern: String },
    NotRegex { pattern: String },
    Contains { value: String },
    NotContains { value: String },
    Count { check: Box<RuleCheck> },
    Exists,
    NotExists,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Predicate {
    Check {
        path: String,
        check: RuleCheck,
    },
    And {
        predicates: Vec<Predicate>,
    },
    Or {
        predicates: Vec<Predicate>,
    },
    Not {
        predicate: Box<Predicate>,
    },
    AtLeast {
        count: usize,
        predicates: Vec<Predicate>,
    },
    /// Arithmetic over options, see `crate::expr`
    Expression {
        expression: String,
    },
    /// Compares how many locations the YAML has in the game, as validation counted them, with
    /// a numeric comparison like `Count`'s. A YAML whose locations weren't counted can't be
    /// told about, see [`NoLocationCount`].
    Locations {
        check: RuleCheck,
    },
}

/// Whether a check compares numbers, which is what a count can be compared with
fn validate_count_check(check: &RuleCheck) -> Result<(), &'static str> {
    match check {
        RuleCheck::Equals { .. }
        | RuleCheck::NotEquals { .. }
        | RuleCheck::GreaterThan { .. }
        | RuleCheck::LessThan { .. }
        | RuleCheck::Range { .. } => Ok(()),
        _ => Err("Count check must use a numeric comparison"),
    }
}

impl Predicate {
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Predicate::Check { path, check } => {
                if path.trim().is_empty() {
                    return Err("Check predicate has an empty path");
                }
                if let RuleCheck::Regex { pattern } | RuleCheck::NotRegex { pattern } = check {
                    if Regex::new(pattern).is_err() {
                        return Err("Invalid regex pattern");
                    }
                }
                if let RuleCheck::Count { check: inner } = check {
                    validate_count_check(inner)?;
                }
                Ok(())
            }
            Predicate::Locations { check } => validate_count_check(check)
                .map_err(|_| "A location count must use a numeric comparison"),
            Predicate::And { predicates } | Predicate::Or { predicates } => {
                for p in predicates {
                    p.validate()?;
                }
                Ok(())
            }
            Predicate::Not { predicate } => predicate.validate(),
            Predicate::Expression { expression } => crate::expr::parse(expression)
                .map(|_| ())
                .map_err(|_| "Invalid expression"),
            Predicate::AtLeast { count, predicates } => {
                if *count == 0 {
                    return Err("AtLeast count must be greater than 0");
                }
                if *count > predicates.len() {
                    return Err("AtLeast count exceeds number of predicates");
                }
                for p in predicates {
                    p.validate()?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Rule {
    pub name: String,
    pub game: Option<String>,
    pub when: Option<Predicate>,
    pub then: Predicate,
    pub severity: Severity,
}

impl Rule {
    pub fn validate(&self) -> Result<(), &'static str> {
        if let Some(ref when) = self.when {
            when.validate()?;
        }
        self.then.validate()
    }

    fn result(&self, outcome: Outcome, detail: Option<String>) -> RuleResult {
        RuleResult {
            rule_name: self.name.clone(),
            outcome,
            severity: self.severity.clone(),
            detail,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuleResult {
    pub rule_name: String,
    pub outcome: Outcome,
    pub severity: Severity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

fn is_trueish(option: &Value) -> bool {
    if let Some(value) = option.as_bool() {
        return value;
    }

    if let Some(value) = option.as_integer() {
        return value != 0;
    }

    let option_str = option.as_str();
    if let Some(value) = option_str.and_then(|v| v.parse::<i64>().ok()) {
        return value != 0;
    }

    if let Some(value) = option_str {
        let value = value.to_lowercase();
        return value == "true"
            || value == "all"
            || value == "full"
            || value.starts_with("random")
            || value.starts_with("enable");
    }

    false
}

fn yaml_value_as_string(val: &Value) -> String {
    crate::yaml_value_as_string(val).unwrap_or_default()
}

pub(crate) fn yaml_value_as_i64(val: &Value) -> Option<i64> {
    if let Some(i) = val.as_integer() {
        return Some(i);
    }
    val.as_str().and_then(|s| s.parse::<i64>().ok())
}

fn navigate_path<'a>(yaml: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = yaml;
    for part in path.split('.') {
        current = current.as_mapping_get(part)?;
    }
    Some(current)
}

thread_local! {
    static REGEX_CACHE: RefCell<HashMap<String, Regex>> = RefCell::new(HashMap::new());
}

const REGEX_CACHE_MAX_ENTRIES: usize = 256;
pub(crate) const REGEX_SIZE_LIMIT: usize = 1_000_000;

fn cached_regex(pattern: &str) -> Result<Regex> {
    REGEX_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(re) = cache.get(pattern) {
            return Ok(re.clone());
        }
        let re = RegexBuilder::new(pattern)
            .size_limit(REGEX_SIZE_LIMIT)
            .build()?;
        if cache.len() >= REGEX_CACHE_MAX_ENTRIES {
            cache.clear();
        }
        cache.insert(pattern.to_string(), re.clone());
        Ok(re)
    })
}

thread_local! {
    // Shared, as copying a parsed expression costs about as much as parsing it
    static EXPRESSION_CACHE: RefCell<HashMap<String, Arc<Condition>>> =
        RefCell::new(HashMap::new());
}

const EXPRESSION_CACHE_MAX_ENTRIES: usize = 256;

/// An expression parsed once for every YAML a filter is evaluated on, like `cached_regex`.
/// Past the cache's size, it's parsed each time, as if there were no cache.
fn cached_expression(expression: &str) -> Result<Arc<Condition>> {
    EXPRESSION_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(condition) = cache.get(expression) {
            return Ok(condition.clone());
        }
        let condition = Arc::new(crate::expr::parse(expression).map_err(|e| anyhow::anyhow!(e))?);
        if cache.len() >= EXPRESSION_CACHE_MAX_ENTRIES {
            cache.clear();
        }
        cache.insert(expression.to_string(), condition.clone());
        Ok(condition)
    })
}

/// `any_case` reads them as Archipelago reads an option's values, in any case. Other values,
/// which may be free text, are only random in lowercase.
pub(crate) fn parse_random(val: &Value, any_case: bool) -> Option<Option<(i64, i64)>> {
    let s = val.as_str()?;
    let s = if any_case {
        s.to_lowercase()
    } else {
        s.to_string()
    };
    let s = s.as_str();
    match s {
        "random" | "random-low" | "random-middle" | "random-high" => return Some(None),
        _ => {}
    }
    if s.starts_with("random-range") {
        let parts: Vec<&str> = s.split('-').collect();
        if parts.len() >= 4 {
            if let (Ok(a), Ok(b)) = (
                parts[parts.len() - 2].parse::<i64>(),
                parts[parts.len() - 1].parse::<i64>(),
            ) {
                return Some(Some((a.min(b), a.max(b))));
            }
        }
    }
    None
}

/// The number a filter's value stands for
fn filter_number(value: &str, option: Option<&OptionValues>) -> Option<i64> {
    match option {
        Some(option) => option.number_of_text(value),
        None => value.parse::<i64>().ok(),
    }
}

fn check_random(
    bounds: Option<(i64, i64)>,
    check: &RuleCheck,
    option: Option<&OptionValues>,
) -> bool {
    let Some((min, max)) = bounds else {
        return true;
    };
    match check {
        RuleCheck::Truthy => min != 0 || max != 0,
        RuleCheck::NotTruthy => min <= 0 && max >= 0,
        RuleCheck::Equals { value } => {
            filter_number(value, option).is_some_and(|v| v >= min && v <= max)
        }
        RuleCheck::NotEquals { value } => {
            filter_number(value, option).is_some_and(|v| min != max || v != min)
        }
        RuleCheck::GreaterThan { value } => max > *value,
        RuleCheck::LessThan { value } => min < *value,
        RuleCheck::Range {
            min: rmin,
            max: rmax,
        } => max >= *rmin && min <= *rmax,
        // A roll could be a value that matches, and one that doesn't
        RuleCheck::Regex { .. } | RuleCheck::NotRegex { .. } | RuleCheck::Contains { .. } => true,
        RuleCheck::Count { .. } | RuleCheck::NotContains { .. } => false,
        RuleCheck::Exists | RuleCheck::NotExists => unreachable!(),
    }
}

fn evaluate_count_check(count: i64, check: &RuleCheck) -> Result<bool> {
    match check {
        RuleCheck::Equals { value } => Ok(value.parse::<i64>().map_or(false, |v| count == v)),
        RuleCheck::NotEquals { value } => Ok(value.parse::<i64>().map_or(true, |v| count != v)),
        RuleCheck::GreaterThan { value } => Ok(count > *value),
        RuleCheck::LessThan { value } => Ok(count < *value),
        RuleCheck::Range { min, max } => Ok(count >= *min && count <= *max),
        _ => Ok(false),
    }
}

/// Whether a value of the YAML is the filter's value: as written, or as the numbers they stand
/// for when the option's values are known
fn value_equals(val: &Value, value: &str, option: Option<&OptionValues>) -> bool {
    if yaml_value_as_string(val) == value {
        return true;
    }
    let Some(option) = option else {
        return false;
    };
    match (option.number(val), option.number_of_text(value)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn check_single_value(
    val: &Value,
    check: &RuleCheck,
    option: Option<&OptionValues>,
) -> Result<bool> {
    if let Some(bounds) = parse_random(val, option.is_some()) {
        return Ok(check_random(bounds, check, option));
    }

    // The number the value stands for, as the option reads it when it's known
    let number = || match option {
        Some(option) => option.number(val),
        None => yaml_value_as_i64(val),
    };

    match check {
        RuleCheck::Truthy | RuleCheck::NotTruthy => {
            // A name's number doesn't say whether it's on: a choice's 0 isn't always its "off"
            // (`dungeon_counters: on` is 0), and a range's names are often off with a number
            // that isn't 0 (`quest_locations: none` is -1). Names keep being read as names.
            let named = val.as_str().is_some_and(|text| {
                option.is_some_and(|o| o.names.contains_key(&text.trim().to_lowercase()))
            });
            let truthy = match option
                .filter(|o| o.kind != OptionKind::Choice && !named)
                .and_then(|o| o.number(val))
            {
                Some(n) => n != 0,
                None => is_trueish(val),
            };
            Ok(truthy == matches!(check, RuleCheck::Truthy))
        }
        RuleCheck::Equals { value } => Ok(value_equals(val, value, option)),
        RuleCheck::NotEquals { value } => Ok(!value_equals(val, value, option)),
        RuleCheck::GreaterThan { value } => Ok(number().is_some_and(|v| v > *value)),
        RuleCheck::LessThan { value } => Ok(number().is_some_and(|v| v < *value)),
        RuleCheck::Range { min, max } => Ok(number().is_some_and(|v| v >= *min && v <= *max)),
        RuleCheck::Regex { pattern } => {
            let re = cached_regex(pattern)?;
            Ok(re.is_match(&yaml_value_as_string(val)))
        }
        // A value with text that the regex doesn't match. Unlike a `Not` around `Regex`, an option
        // that isn't set, or has no text (a list), isn't flagged, and a weighted option or a roll
        // is when any value it could roll doesn't match. The `regex` crate has no lookahead to
        // say this in a pattern, which keeps matching linear in what it reads.
        RuleCheck::NotRegex { pattern } => {
            let re = cached_regex(pattern)?;
            Ok(crate::yaml_value_as_string(val).is_some_and(|text| !re.is_match(&text)))
        }
        RuleCheck::Contains { value } => {
            if let Some(seq) = val.as_sequence() {
                return Ok(seq.iter().any(|item| yaml_value_as_string(item) == *value));
            }
            if let Some(map) = val.as_mapping() {
                return Ok(map
                    .iter()
                    .any(|(k, v)| yaml_value_as_string(k) == *value && is_trueish(v)));
            }
            let s = yaml_value_as_string(val);
            Ok(s.split(',').any(|part| part.trim() == value.as_str()))
        }
        RuleCheck::NotContains { value } => {
            if let Some(seq) = val.as_sequence() {
                return Ok(!seq.iter().any(|item| yaml_value_as_string(item) == *value));
            }
            if let Some(map) = val.as_mapping() {
                return Ok(!map
                    .iter()
                    .any(|(k, v)| yaml_value_as_string(k) == *value && is_trueish(v)));
            }
            let s = yaml_value_as_string(val);
            Ok(!(s.split(',').any(|part| part.trim() == value.as_str())))
        }
        RuleCheck::Count { .. } | RuleCheck::Exists | RuleCheck::NotExists => {
            unreachable!("Count/Exists/NotExists handled before calling check_single_value")
        }
    }
}

fn evaluate_check(val: &Value, check: &RuleCheck, option: Option<&OptionValues>) -> Result<bool> {
    if let RuleCheck::Count { check: inner } = check {
        let count = if let Some(seq) = val.as_sequence() {
            seq.len() as i64
        } else if let Some(map) = val.as_mapping() {
            map.len() as i64
        } else {
            return Ok(false);
        };
        return evaluate_count_check(count, inner);
    }

    if val.is_mapping() {
        let map = val.as_mapping().unwrap();
        let looks_like_weighted = map.iter().all(|(_, v)| v.as_integer().is_some());

        if looks_like_weighted && !map.is_empty() {
            match check {
                RuleCheck::Contains { .. } | RuleCheck::NotContains { .. } => {
                    // Fall through to check_single_value
                }
                _ => {
                    for (key, weight) in map.iter() {
                        let w = weight.as_integer().unwrap_or(0);
                        if w == 0 {
                            continue;
                        }
                        if check_single_value(key, check, option)? {
                            return Ok(true);
                        }
                    }
                    return Ok(false);
                }
            }
        }
    }

    check_single_value(val, check, option)
}

/// What evaluating a [`Predicate::Locations`] gives on a YAML whose locations weren't counted.
/// It's not the filter's fault: a rule that only this keeps from being settled is skipped,
/// where another error makes it a broken filter (see [`evaluate_rule_with_locations`]).
#[derive(Debug)]
pub struct NoLocationCount;

impl std::fmt::Display for NoLocationCount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The YAML's locations weren't counted")
    }
}

impl std::error::Error for NoLocationCount {}

fn is_no_location_count(error: &anyhow::Error) -> bool {
    error.is::<NoLocationCount>()
}

/// The error a group of conditions reports when several of them can't be evaluated: the first
/// one, unless it's only a missing location count and another is a real error
fn keep_error(kept: Option<anyhow::Error>, error: anyhow::Error) -> Option<anyhow::Error> {
    match kept {
        Some(kept) if is_no_location_count(&kept) && !is_no_location_count(&error) => Some(error),
        Some(kept) => Some(kept),
        None => Some(error),
    }
}

/// Evaluates a predicate on the section of a game. `options` are the game's options, which
/// a check of an option (a path without a `.`) compares values with. `locations` is how many
/// locations the YAML has in the game, when validation counted them.
pub fn evaluate_predicate(
    predicate: &Predicate,
    game_yaml: &Value,
    options: Option<&GameOptions>,
    locations: Option<u32>,
) -> Result<bool> {
    match predicate {
        Predicate::Locations { check } => match locations {
            Some(count) => evaluate_count_check(i64::from(count), check),
            None => Err(NoLocationCount.into()),
        },
        Predicate::Check { path, check } => {
            let option = options
                .filter(|_| !path.contains('.'))
                .and_then(|options| options.get(path));
            match check {
                RuleCheck::Exists => Ok(navigate_path(game_yaml, path).is_some()),
                RuleCheck::NotExists => Ok(navigate_path(game_yaml, path).is_none()),
                RuleCheck::NotContains { .. } => {
                    let Some(val) = navigate_path(game_yaml, path) else {
                        return Ok(true); // path missing = not contained = alert
                    };
                    evaluate_check(val, check, option)
                }
                _ => {
                    let Some(val) = navigate_path(game_yaml, path) else {
                        return Ok(false);
                    };
                    evaluate_check(val, check, option)
                }
            }
        }
        // A condition that can't be evaluated only matters when the others don't settle it,
        // whatever order they're in
        Predicate::And { predicates } => {
            let mut error = None;
            for p in predicates {
                match evaluate_predicate(p, game_yaml, options, locations) {
                    Ok(false) => return Ok(false),
                    Ok(true) => {}
                    Err(e) => error = keep_error(error, e),
                }
            }
            error.map_or(Ok(true), Err)
        }
        Predicate::Or { predicates } => {
            let mut error = None;
            for p in predicates {
                match evaluate_predicate(p, game_yaml, options, locations) {
                    Ok(true) => return Ok(true),
                    Ok(false) => {}
                    Err(e) => error = keep_error(error, e),
                }
            }
            error.map_or(Ok(false), Err)
        }
        Predicate::Not { predicate } => Ok(!evaluate_predicate(
            predicate, game_yaml, options, locations,
        )?),
        Predicate::Expression { expression } => {
            let condition = cached_expression(expression)?;
            crate::expr::evaluate(&condition, game_yaml, options)
        }
        Predicate::AtLeast { count, predicates } => {
            let mut matched = 0;
            let mut unknown = 0;
            let mut error = None;
            for p in predicates {
                match evaluate_predicate(p, game_yaml, options, locations) {
                    Ok(true) => {
                        matched += 1;
                        if matched >= *count {
                            return Ok(true);
                        }
                    }
                    Ok(false) => {}
                    Err(e) => {
                        unknown += 1;
                        error = keep_error(error, e);
                    }
                }
            }
            // Unless enough of them matching depends on the ones that can't be evaluated
            match error {
                Some(e) if matched + unknown >= *count => Err(e),
                _ => Ok(false),
            }
        }
    }
}

/// Evaluates a rule on the section of `game_name` in a YAML. `options` are that game's
/// options, see `evaluate_predicate`.
pub fn evaluate_rule(
    rule: &Rule,
    yaml: &Value,
    game_name: &str,
    options: Option<&GameOptions>,
) -> RuleResult {
    evaluate_rule_with_locations(rule, yaml, game_name, options, None)
}

/// Evaluates a rule like [`evaluate_rule`], for a YAML that has `locations` in the game when
/// validation counted them. A rule that a missing count keeps from being settled is skipped:
/// the YAML can't be told about, and the filter isn't broken.
pub fn evaluate_rule_with_locations(
    rule: &Rule,
    yaml: &Value,
    game_name: &str,
    options: Option<&GameOptions>,
    locations: Option<u32>,
) -> RuleResult {
    if let Some(ref game_filter) = rule.game
        && game_filter != game_name
    {
        return rule.result(Outcome::Skipped, None);
    }

    let Some(game_yaml) = yaml.as_mapping_get(game_name) else {
        return rule.result(
            Outcome::NotPresent,
            Some(format!("Game section '{}' not found", game_name)),
        );
    };

    let when = match &rule.when {
        Some(when) => evaluate_predicate(when, game_yaml, options, locations),
        None => Ok(true),
    };
    if let Ok(false) = when {
        return rule.result(Outcome::Skipped, None);
    }

    let then = evaluate_predicate(&rule.then, game_yaml, options, locations);
    // A trigger that can't be evaluated only matters when the YAML would be flagged
    if let Err(e) = when {
        return match then {
            Ok(false) => rule.result(Outcome::Pass, None),
            _ if !is_no_location_count(&e) => rule.result(
                Outcome::Error,
                Some(format!("Error evaluating condition: {}", e)),
            ),
            // Only the trigger's location count is missing
            Err(then_error) if !is_no_location_count(&then_error) => rule.result(
                Outcome::Error,
                Some(format!("Error evaluating rule: {}", then_error)),
            ),
            _ => rule.result(Outcome::Skipped, None),
        };
    }

    match then {
        Ok(true) => rule.result(Outcome::Fail, None),
        Ok(false) => rule.result(Outcome::Pass, None),
        Err(e) if is_no_location_count(&e) => rule.result(Outcome::Skipped, None),
        Err(e) => rule.result(
            Outcome::Error,
            Some(format!("Error evaluating rule: {}", e)),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saphyr::LoadableYamlNode;

    fn parse_yaml(raw: &str) -> Value {
        Value::load_from_str(raw)
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
    }

    #[test]
    fn test_truthy_alerts_when_true() {
        let yaml = parse_yaml("Test:\n  death_link: true\n");
        let rule = Rule {
            name: "Deathlink".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "death_link".into(),
                check: RuleCheck::Truthy,
            },
            severity: Severity::Error,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_truthy_passes_when_false() {
        let yaml = parse_yaml("Test:\n  death_link: false\n");
        let rule = Rule {
            name: "Deathlink".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "death_link".into(),
                check: RuleCheck::Truthy,
            },
            severity: Severity::Error,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Pass);
    }

    #[test]
    fn test_truthy_int_alerts() {
        let yaml = parse_yaml("Test:\n  death_link: 1\n");
        let rule = Rule {
            name: "Deathlink".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "death_link".into(),
                check: RuleCheck::Truthy,
            },
            severity: Severity::Error,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_weighted_map_can_roll_alerts() {
        let yaml = parse_yaml("Test:\n  death_link:\n    true: 50\n    false: 50\n");
        let rule = Rule {
            name: "Deathlink".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "death_link".into(),
                check: RuleCheck::Truthy,
            },
            severity: Severity::Error,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_weighted_map_cannot_roll_passes() {
        let yaml = parse_yaml("Test:\n  death_link:\n    true: 0\n    false: 50\n");
        let rule = Rule {
            name: "Deathlink".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "death_link".into(),
                check: RuleCheck::Truthy,
            },
            severity: Severity::Error,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Pass);
    }

    #[test]
    fn test_equals_alerts() {
        let yaml = parse_yaml("Test:\n  goal: ganon\n");
        let rule = Rule {
            name: "Goal check".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "goal".into(),
                check: RuleCheck::Equals {
                    value: "ganon".into(),
                },
            },
            severity: Severity::Error,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_not_equals_passes() {
        let yaml = parse_yaml("Test:\n  goal: ganon\n");
        let rule = Rule {
            name: "Goal check".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "goal".into(),
                check: RuleCheck::NotEquals {
                    value: "triforce".into(),
                },
            },
            severity: Severity::Error,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_range_alerts() {
        let yaml = parse_yaml("Test:\n  starting_money: 50\n");
        let rule = Rule {
            name: "Money range".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "starting_money".into(),
                check: RuleCheck::Range { min: 10, max: 100 },
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_range_out_passes() {
        let yaml = parse_yaml("Test:\n  starting_money: 200\n");
        let rule = Rule {
            name: "Money range".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "starting_money".into(),
                check: RuleCheck::Range { min: 10, max: 100 },
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Pass);
    }

    #[test]
    fn test_greater_than_alerts() {
        let yaml = parse_yaml("Test:\n  count: 5\n");
        let rule = Rule {
            name: "Count".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "count".into(),
                check: RuleCheck::GreaterThan { value: 3 },
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_less_than_passes() {
        let yaml = parse_yaml("Test:\n  count: 5\n");
        let rule = Rule {
            name: "Count".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "count".into(),
                check: RuleCheck::LessThan { value: 3 },
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Pass);
    }

    #[test]
    fn test_regex_alerts() {
        let yaml = parse_yaml("Test:\n  mode: random_high\n");
        let rule = Rule {
            name: "Random mode".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "mode".into(),
                check: RuleCheck::Regex {
                    pattern: "^random.*".into(),
                },
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_not_regex() {
        let rule = Rule {
            name: "Not a ganon goal".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "goal".into(),
                check: RuleCheck::NotRegex {
                    pattern: "^ganon".into(),
                },
            },
            severity: Severity::Info,
        };
        let outcome = |raw: &str| evaluate_rule(&rule, &parse_yaml(raw), "Test", None).outcome;

        assert_eq!(outcome("Test:\n  goal: pedestal\n"), Outcome::Fail);
        assert_eq!(outcome("Test:\n  goal: ganon_pedestal\n"), Outcome::Pass);
        // Any value it could roll that doesn't match
        assert_eq!(
            outcome("Test:\n  goal:\n    ganon: 1\n    pedestal: 1\n"),
            Outcome::Fail
        );
        assert_eq!(
            outcome("Test:\n  goal:\n    ganon: 1\n    pedestal: 0\n"),
            Outcome::Pass
        );
        // A roll could be anything
        assert_eq!(outcome("Test:\n  goal: random\n"), Outcome::Fail);
        // Not set, or without text, isn't flagged
        assert_eq!(outcome("Test:\n  mode: open\n"), Outcome::Pass);
        assert_eq!(outcome("Test:\n  goal: [pedestal]\n"), Outcome::Pass);

        let invalid = Predicate::Check {
            path: "goal".into(),
            check: RuleCheck::NotRegex {
                pattern: "(".into(),
            },
        };
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn test_contains_alerts() {
        let yaml = parse_yaml("Test:\n  start_inventory:\n    - Sword\n    - Shield\n");
        let rule = Rule {
            name: "Has sword".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "start_inventory".into(),
                check: RuleCheck::Contains {
                    value: "Sword".into(),
                },
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_not_contains_alerts() {
        let yaml = parse_yaml("Test:\n  start_inventory:\n    - Shield\n");
        let rule = Rule {
            name: "Not has sword".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "start_inventory".into(),
                check: RuleCheck::NotContains {
                    value: "Sword".into(),
                },
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_contains_missing_passes() {
        let yaml = parse_yaml("Test:\n  start_inventory:\n    - Sword\n    - Shield\n");
        let rule = Rule {
            name: "Has bow".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "start_inventory".into(),
                check: RuleCheck::Contains {
                    value: "Bow".into(),
                },
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Pass);
    }

    #[test]
    fn test_contains_string_exact_match_alerts() {
        let yaml = parse_yaml("Test:\n  mode: hard\n");
        let rule = Rule {
            name: "Has hard".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "mode".into(),
                check: RuleCheck::Contains {
                    value: "hard".into(),
                },
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_contains_string_no_match_passes() {
        let yaml = parse_yaml("Test:\n  mode: hard\n");
        let rule = Rule {
            name: "Has easy".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "mode".into(),
                check: RuleCheck::Contains {
                    value: "easy".into(),
                },
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Pass);
    }

    #[test]
    fn test_contains_comma_separated_string_alerts() {
        let yaml = parse_yaml("Test:\n  items: \"Sword, Shield, Bow\"\n");
        let rule = Rule {
            name: "Has shield".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "items".into(),
                check: RuleCheck::Contains {
                    value: "Shield".into(),
                },
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_contains_comma_separated_string_missing_passes() {
        let yaml = parse_yaml("Test:\n  items: \"Sword, Shield, Bow\"\n");
        let rule = Rule {
            name: "Has axe".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "items".into(),
                check: RuleCheck::Contains {
                    value: "Axe".into(),
                },
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Pass);
    }

    #[test]
    fn test_exists_alerts() {
        let yaml = parse_yaml("Test:\n  death_link: true\n");
        let rule = Rule {
            name: "Has deathlink".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "death_link".into(),
                check: RuleCheck::Exists,
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_not_exists_alerts() {
        let yaml = parse_yaml("Test:\n  death_link: true\n");
        let rule = Rule {
            name: "No plando".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "plando".into(),
                check: RuleCheck::NotExists,
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_nested_path_alerts() {
        let yaml = parse_yaml("Test:\n  accessibility:\n    trap_fill: junk\n");
        let rule = Rule {
            name: "Trap fill".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "accessibility.trap_fill".into(),
                check: RuleCheck::Equals {
                    value: "junk".into(),
                },
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_and_predicate_alerts() {
        let yaml = parse_yaml("Test:\n  death_link: true\n  trainersanity: true\n");
        let rule = Rule {
            name: "Both on".into(),
            game: None,
            when: None,
            then: Predicate::And {
                predicates: vec![
                    Predicate::Check {
                        path: "death_link".into(),
                        check: RuleCheck::Truthy,
                    },
                    Predicate::Check {
                        path: "trainersanity".into(),
                        check: RuleCheck::Truthy,
                    },
                ],
            },
            severity: Severity::Error,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_or_predicate_alerts() {
        let yaml = parse_yaml("Test:\n  death_link: false\n  trainersanity: true\n");
        let rule = Rule {
            name: "Either on".into(),
            game: None,
            when: None,
            then: Predicate::Or {
                predicates: vec![
                    Predicate::Check {
                        path: "death_link".into(),
                        check: RuleCheck::Truthy,
                    },
                    Predicate::Check {
                        path: "trainersanity".into(),
                        check: RuleCheck::Truthy,
                    },
                ],
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_not_predicate_alerts() {
        let yaml = parse_yaml("Test:\n  death_link: false\n");
        let rule = Rule {
            name: "No deathlink".into(),
            game: None,
            when: None,
            then: Predicate::Not {
                predicate: Box::new(Predicate::Check {
                    path: "death_link".into(),
                    check: RuleCheck::Truthy,
                }),
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_when_condition_matches_and_then_alerts() {
        let yaml = parse_yaml("Test:\n  trainersanity: true\n  dexsanity: true\n");
        let rule = Rule {
            name: "Dex with trainers".into(),
            game: None,
            when: Some(Predicate::Check {
                path: "trainersanity".into(),
                check: RuleCheck::Truthy,
            }),
            then: Predicate::Check {
                path: "dexsanity".into(),
                check: RuleCheck::Truthy,
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_when_condition_not_met_skips() {
        let yaml = parse_yaml("Test:\n  trainersanity: false\n  dexsanity: false\n");
        let rule = Rule {
            name: "Dex with trainers".into(),
            game: None,
            when: Some(Predicate::Check {
                path: "trainersanity".into(),
                check: RuleCheck::Truthy,
            }),
            then: Predicate::Check {
                path: "dexsanity".into(),
                check: RuleCheck::Truthy,
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Skipped);
    }

    #[test]
    fn test_game_filter_match() {
        let yaml = parse_yaml("Pokemon Emerald:\n  death_link: true\n");
        let rule = Rule {
            name: "Deathlink".into(),
            game: Some("Pokemon Emerald".into()),
            when: None,
            then: Predicate::Check {
                path: "death_link".into(),
                check: RuleCheck::Truthy,
            },
            severity: Severity::Error,
        };
        let result = evaluate_rule(&rule, &yaml, "Pokemon Emerald", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_game_filter_mismatch_skips() {
        let yaml = parse_yaml("Tunic:\n  death_link: true\n");
        let rule = Rule {
            name: "Deathlink".into(),
            game: Some("Pokemon Emerald".into()),
            when: None,
            then: Predicate::Check {
                path: "death_link".into(),
                check: RuleCheck::Truthy,
            },
            severity: Severity::Error,
        };
        let result = evaluate_rule(&rule, &yaml, "Tunic", None);
        assert_eq!(result.outcome, Outcome::Skipped);
    }

    #[test]
    fn test_missing_path_passes() {
        let yaml = parse_yaml("Test:\n  other: true\n");
        let rule = Rule {
            name: "Deathlink".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "death_link".into(),
                check: RuleCheck::Truthy,
            },
            severity: Severity::Error,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Pass);
    }

    #[test]
    fn test_serde_roundtrip() {
        let rule = Rule {
            name: "Test rule".into(),
            game: Some("Pokemon Emerald".into()),
            when: Some(Predicate::Or {
                predicates: vec![
                    Predicate::Check {
                        path: "trainersanity".into(),
                        check: RuleCheck::Truthy,
                    },
                    Predicate::Check {
                        path: "dexsanity".into(),
                        check: RuleCheck::Truthy,
                    },
                ],
            }),
            then: Predicate::Not {
                predicate: Box::new(Predicate::Check {
                    path: "death_link".into(),
                    check: RuleCheck::Truthy,
                }),
            },
            severity: Severity::Error,
        };

        let json = serde_json::to_string(&rule).unwrap();
        let deserialized: Rule = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.name, "Test rule");
        assert_eq!(deserialized.game, Some("Pokemon Emerald".into()));
    }

    #[test]
    fn test_weighted_map_equals_can_roll() {
        let yaml = parse_yaml("Test:\n  goal:\n    ganon: 30\n    triforce: 70\n");
        let rule = Rule {
            name: "Can roll ganon".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "goal".into(),
                check: RuleCheck::Equals {
                    value: "ganon".into(),
                },
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_random_bare_always_alerts() {
        for val in ["random", "random-low", "random-middle", "random-high"] {
            let yaml = parse_yaml(&format!("Test:\n  opt: {val}\n"));
            let rule = Rule {
                name: "test".into(),
                game: None,
                when: None,
                then: Predicate::Check {
                    path: "opt".into(),
                    check: RuleCheck::GreaterThan { value: 5 },
                },
                severity: Severity::Error,
            };
            let result = evaluate_rule(&rule, &yaml, "Test", None);
            assert_eq!(
                result.outcome,
                Outcome::Fail,
                "bare random '{val}' should alert"
            );
        }
    }

    #[test]
    fn test_random_range_within_bounds_alerts() {
        let yaml = parse_yaml("Test:\n  opt: random-range-10-20\n");
        let rule = Rule {
            name: "test".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "opt".into(),
                check: RuleCheck::GreaterThan { value: 5 },
            },
            severity: Severity::Error,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_random_range_outside_bounds_passes() {
        let yaml = parse_yaml("Test:\n  opt: random-range-1-3\n");
        let rule = Rule {
            name: "test".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "opt".into(),
                check: RuleCheck::GreaterThan { value: 5 },
            },
            severity: Severity::Error,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Pass);
    }

    #[test]
    fn test_random_range_low_parses_bounds() {
        let yaml = parse_yaml("Test:\n  opt: random-range-low-10-20\n");
        let rule = Rule {
            name: "test".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "opt".into(),
                check: RuleCheck::LessThan { value: 15 },
            },
            severity: Severity::Error,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_random_range_equals() {
        let yaml = parse_yaml("Test:\n  opt: random-range-1-10\n");
        let in_range = Rule {
            name: "test".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "opt".into(),
                check: RuleCheck::Equals { value: "5".into() },
            },
            severity: Severity::Error,
        };
        assert_eq!(
            evaluate_rule(&in_range, &yaml, "Test", None).outcome,
            Outcome::Fail
        );

        let out_of_range = Rule {
            name: "test".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "opt".into(),
                check: RuleCheck::Equals { value: "20".into() },
            },
            severity: Severity::Error,
        };
        assert_eq!(
            evaluate_rule(&out_of_range, &yaml, "Test", None).outcome,
            Outcome::Pass
        );
    }

    #[test]
    fn test_random_truthy_with_zero_in_range() {
        let yaml = parse_yaml("Test:\n  opt: random-range-0-5\n");
        let truthy_rule = Rule {
            name: "test".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "opt".into(),
                check: RuleCheck::Truthy,
            },
            severity: Severity::Error,
        };
        assert_eq!(
            evaluate_rule(&truthy_rule, &yaml, "Test", None).outcome,
            Outcome::Fail
        );

        let not_truthy_rule = Rule {
            name: "test".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "opt".into(),
                check: RuleCheck::NotTruthy,
            },
            severity: Severity::Error,
        };
        assert_eq!(
            evaluate_rule(&not_truthy_rule, &yaml, "Test", None).outcome,
            Outcome::Fail
        );
    }

    #[test]
    fn test_count_sequence_alerts() {
        let yaml = parse_yaml("Test:\n  scores:\n    - a\n    - b\n    - c\n");
        let rule = Rule {
            name: "Too many scores".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "scores".into(),
                check: RuleCheck::Count {
                    check: Box::new(RuleCheck::GreaterThan { value: 2 }),
                },
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_count_sequence_passes() {
        let yaml = parse_yaml("Test:\n  scores:\n    - a\n");
        let rule = Rule {
            name: "Too many scores".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "scores".into(),
                check: RuleCheck::Count {
                    check: Box::new(RuleCheck::GreaterThan { value: 2 }),
                },
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Pass);
    }

    #[test]
    fn test_count_mapping_alerts() {
        let yaml = parse_yaml("Test:\n  inventory:\n    Sword: 1\n    Shield: 2\n");
        let rule = Rule {
            name: "Inventory count".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "inventory".into(),
                check: RuleCheck::Count {
                    check: Box::new(RuleCheck::Range { min: 1, max: 3 }),
                },
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_count_non_sequence_passes() {
        let yaml = parse_yaml("Test:\n  mode: hard\n");
        let rule = Rule {
            name: "Count on string".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "mode".into(),
                check: RuleCheck::Count {
                    check: Box::new(RuleCheck::GreaterThan { value: 0 }),
                },
            },
            severity: Severity::Info,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Pass);
    }

    #[test]
    fn test_at_least_2_of_3_alerts() {
        let yaml = parse_yaml(
            "Test:\n  randomize_badges: false\n  randomize_hms: false\n  randomize_keyitems: true\n",
        );
        let rule = Rule {
            name: "Vanilla Go Mode".into(),
            game: None,
            when: None,
            then: Predicate::AtLeast {
                count: 2,
                predicates: vec![
                    Predicate::Check {
                        path: "randomize_badges".into(),
                        check: RuleCheck::NotTruthy,
                    },
                    Predicate::Check {
                        path: "randomize_hms".into(),
                        check: RuleCheck::NotTruthy,
                    },
                    Predicate::Check {
                        path: "randomize_keyitems".into(),
                        check: RuleCheck::NotTruthy,
                    },
                ],
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_at_least_2_of_3_passes() {
        let yaml = parse_yaml(
            "Test:\n  randomize_badges: true\n  randomize_hms: true\n  randomize_keyitems: false\n",
        );
        let rule = Rule {
            name: "Vanilla Go Mode".into(),
            game: None,
            when: None,
            then: Predicate::AtLeast {
                count: 2,
                predicates: vec![
                    Predicate::Check {
                        path: "randomize_badges".into(),
                        check: RuleCheck::NotTruthy,
                    },
                    Predicate::Check {
                        path: "randomize_hms".into(),
                        check: RuleCheck::NotTruthy,
                    },
                    Predicate::Check {
                        path: "randomize_keyitems".into(),
                        check: RuleCheck::NotTruthy,
                    },
                ],
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Pass);
    }

    #[test]
    fn test_at_least_counts_outer_predicates_not_inner() {
        let yaml = parse_yaml("Test:\n  a: true\n  b: true\n  c: false\n");
        let rule = Rule {
            name: "test".into(),
            game: None,
            when: None,
            then: Predicate::AtLeast {
                count: 2,
                predicates: vec![
                    Predicate::And {
                        predicates: vec![
                            Predicate::Check {
                                path: "a".into(),
                                check: RuleCheck::Truthy,
                            },
                            Predicate::Check {
                                path: "b".into(),
                                check: RuleCheck::Truthy,
                            },
                        ],
                    },
                    Predicate::Check {
                        path: "c".into(),
                        check: RuleCheck::Truthy,
                    },
                ],
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Pass);
    }

    // Hitman rule tests
    #[test]
    fn test_contains_mapping_key_present_but_zero_passes() {
        let yaml = parse_yaml(
            "Test:\n  disable_annoying_locations:\n    skip_locations_with_extra_steps: 0\n",
        );
        let rule = Rule {
            name: "Has extra steps".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "disable_annoying_locations".into(),
                check: RuleCheck::Contains {
                    value: "skip_locations_with_extra_steps".into(),
                },
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Pass);
    }

    #[test]
    fn test_not_contains_mapping_key_present_but_zero_alerts() {
        let yaml = parse_yaml(
            "Test:\n  disable_annoying_locations:\n    skip_locations_with_extra_steps: 0\n",
        );
        let rule = Rule {
            name: "Missing extra steps".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "disable_annoying_locations".into(),
                check: RuleCheck::NotContains {
                    value: "skip_locations_with_extra_steps".into(),
                },
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_contains_mapping_key_present_alerts() {
        let yaml = parse_yaml(
            "Test:\n  disable_annoying_locations:\n    skip_locations_with_extra_steps: 1\n",
        );
        let rule = Rule {
            name: "Has extra steps".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "disable_annoying_locations".into(),
                check: RuleCheck::Contains {
                    value: "skip_locations_with_extra_steps".into(),
                },
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_not_contains_mapping_key_present_passes() {
        let yaml = parse_yaml(
            "Test:\n  disable_annoying_locations:\n    skip_locations_with_extra_steps: 1\n",
        );
        let rule = Rule {
            name: "Missing extra steps".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "disable_annoying_locations".into(),
                check: RuleCheck::NotContains {
                    value: "skip_locations_with_extra_steps".into(),
                },
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Pass);
    }

    #[test]
    fn test_contains_mapping_key_missing_passes() {
        let yaml = parse_yaml(
            "Test:\n  disable_annoying_locations:\n    skip_locations_with_extra_steps: 1\n",
        );
        let rule = Rule {
            name: "Has wait time".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "disable_annoying_locations".into(),
                check: RuleCheck::Contains {
                    value: "skip_locations_with_wait_time".into(),
                },
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Pass);
    }

    #[test]
    fn test_not_contains_mapping_key_missing_alerts() {
        let yaml = parse_yaml(
            "Test:\n  disable_annoying_locations:\n    skip_locations_with_extra_steps: 1\n",
        );
        let rule = Rule {
            name: "Missing wait time".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "disable_annoying_locations".into(),
                check: RuleCheck::NotContains {
                    value: "skip_locations_with_wait_time".into(),
                },
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_not_contains_parent_path_missing_alerts() {
        let yaml = parse_yaml("Test:\n  other: true\n");
        let rule = Rule {
            name: "Missing section".into(),
            game: None,
            when: None,
            then: Predicate::Check {
                path: "disable_annoying_locations".into(),
                check: RuleCheck::NotContains {
                    value: "skip_locations_with_wait_time".into(),
                },
            },
            severity: Severity::Warning,
        };
        let result = evaluate_rule(&rule, &yaml, "Test", None);
        assert_eq!(result.outcome, Outcome::Fail);
    }

    #[test]
    fn test_expressions_are_parsed_once() {
        let first = cached_expression("a + b > 1").unwrap();
        let again = cached_expression("a + b > 1").unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert!(!Arc::ptr_eq(
            &first,
            &cached_expression("a + b > 2").unwrap()
        ));

        // One that can't be parsed says why, each time
        for _ in 0..2 {
            let error = cached_expression("a + b").unwrap_err();
            assert!(error.to_string().contains("needs a comparison"));
        }
    }
}
