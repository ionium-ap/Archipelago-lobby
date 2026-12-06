//! What the values of a game's options stand for, so that filters compare them as Archipelago
//! reads them: `minikit_goal_amount: use_percentage_option` is the same as
//! `minikit_goal_amount: -1` when the option names -1 that way, and `death_link: on` is the
//! same as `death_link: true`.
//!
//! The lobby builds these from the option definitions its workers generate. A filter evaluated
//! without them compares values as they're written.

use std::collections::HashMap;
use std::sync::Arc;

use saphyr::YamlOwned as Value;
use serde::{Deserialize, Serialize};

/// The options of a game, by name
pub type GameOptions = HashMap<String, OptionValues>;

/// The options of every game that has some, by game name. Shared, as the YAMLs of a room
/// mostly have the same games.
pub type OptionDefinitions = HashMap<String, Arc<GameOptions>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionKind {
    /// `Toggle`, which is on or off
    Toggle,
    /// `Choice`, `TextChoice`: names that stand for numbers
    Choice,
    /// `Range`, `NamedRange`: a number, some of which can have names
    Range,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionValues {
    pub kind: OptionKind,
    /// The names of values, lowercase, aliases included
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub names: HashMap<String, i64>,
    /// The bounds of a range, which `low` and `high` stand for
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<(i64, i64)>,
    /// What a YAML that doesn't set the option has, when it's a number or a roll
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<OptionDefault>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OptionDefault {
    Number(i64),
    /// `random`, `random-range-..` and the like, rolled as in a YAML
    Random(String),
}

impl OptionValues {
    /// The number a value of the YAML stands for, or `None` when the option doesn't read it
    /// as one
    pub fn number(&self, val: &Value) -> Option<i64> {
        if let Some(b) = val.as_bool() {
            return match self.kind {
                OptionKind::Toggle => Some(b as i64),
                // Archipelago reads it as the text, which `on` and `off` stand for too
                OptionKind::Choice => self.names.get(if b { "true" } else { "false" }).copied(),
                // As the text, see `number_of_text`
                OptionKind::Range => self.number_of_text(if b { "true" } else { "false" }),
            };
        }
        if let Some(i) = val.as_integer() {
            return Some(match self.kind {
                OptionKind::Toggle => (i != 0) as i64,
                _ => i,
            });
        }
        self.number_of_text(val.as_str()?)
    }

    /// The number a text stands for, as a value of the YAML or of a filter
    pub fn number_of_text(&self, text: &str) -> Option<i64> {
        let text = text.trim().to_lowercase();
        match self.kind {
            OptionKind::Toggle => match text.as_str() {
                "off" | "0" | "false" | "none" | "null" | "no" | "disabled" => Some(0),
                "on" | "1" | "true" | "yes" | "enabled" => Some(1),
                _ => None,
            },
            OptionKind::Choice => {
                if let Some(n) = self.names.get(&text) {
                    return Some(*n);
                }
                // Archipelago reads YAML 1.1, where these are booleans, which a choice reads
                // as `true` and `false`
                let boolean = match text.as_str() {
                    "yes" | "on" => self.names.get("true"),
                    "no" | "off" => self.names.get("false"),
                    _ => None,
                };
                boolean.copied().or_else(|| text.parse().ok())
            }
            OptionKind::Range => {
                if let Some(n) = self.names.get(&text) {
                    return Some(*n);
                }
                // Archipelago reads YAML 1.1, where these are booleans, which a range reads as
                // `true` and `false`
                let text = match text.as_str() {
                    "yes" | "on" => "true".to_string(),
                    "no" | "off" => "false".to_string(),
                    _ => text,
                };
                if let Some(n) = self.names.get(&text) {
                    return Some(*n);
                }
                let default = match self.default {
                    Some(OptionDefault::Number(n)) => Some(n),
                    _ => None,
                };
                match (text.as_str(), self.range) {
                    ("low", Some((low, _))) => Some(low),
                    ("high", Some((_, high))) => Some(high),
                    ("default", _) => default,
                    // A range from 0 reads these as on with its default, and off
                    ("true", Some((0, _))) => default.filter(|&n| n != 0),
                    ("false", Some((0, _)))
                        if matches!(self.default, Some(OptionDefault::Random(_)))
                            || default.is_some_and(|n| n != 0) =>
                    {
                        Some(0)
                    }
                    _ => text.parse().ok(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saphyr::LoadableYamlNode;

    fn value(raw: &str) -> Value {
        Value::load_from_str(raw)
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
    }

    #[test]
    fn test_named_range() {
        let option = OptionValues {
            kind: OptionKind::Range,
            names: HashMap::from([("use_percentage_option".into(), -1), ("disabled".into(), 0)]),
            range: Some((1, 360)),
            default: None,
        };
        assert_eq!(option.number(&value("use_percentage_option")), Some(-1));
        assert_eq!(option.number(&value("Use_Percentage_Option")), Some(-1));
        assert_eq!(option.number(&value("-1")), Some(-1));
        assert_eq!(option.number(&value("'12'")), Some(12));
        assert_eq!(option.number(&value("low")), Some(1));
        assert_eq!(option.number(&value("high")), Some(360));
        assert_eq!(option.number(&value("something")), None);
        assert_eq!(option.number(&value("true")), None);
    }

    #[test]
    fn test_true_and_false_on_a_range_from_0() {
        let option = OptionValues {
            kind: OptionKind::Range,
            names: HashMap::new(),
            range: Some((0, 10)),
            default: Some(OptionDefault::Number(8)),
        };
        for (raw, n) in [
            ("true", 8),
            ("on", 8),
            ("Yes", 8),
            ("false", 0),
            ("off", 0),
            ("no", 0),
            ("default", 8),
        ] {
            assert_eq!(option.number(&value(raw)), Some(n), "{raw}");
        }
    }

    #[test]
    fn test_choice() {
        let option = OptionValues {
            kind: OptionKind::Choice,
            names: HashMap::from([
                ("off".into(), 0),
                ("false".into(), 0),
                ("full".into(), 1),
                ("on".into(), 1),
                ("true".into(), 1),
            ]),
            range: None,
            default: None,
        };
        assert_eq!(option.number(&value("true")), Some(1));
        assert_eq!(option.number(&value("Full")), Some(1));
        assert_eq!(option.number(&value("0")), Some(0));
        assert_eq!(option.number(&value("yes")), Some(1));
        assert_eq!(option.number(&value("no")), Some(0));
        assert_eq!(option.number(&value("partial")), None);
    }

    #[test]
    fn test_toggle() {
        let option = OptionValues {
            kind: OptionKind::Toggle,
            names: HashMap::new(),
            range: None,
            default: None,
        };
        assert_eq!(option.number(&value("true")), Some(1));
        assert_eq!(option.number(&value("on")), Some(1));
        assert_eq!(option.number(&value("'Yes'")), Some(1));
        assert_eq!(option.number(&value("2")), Some(1));
        assert_eq!(option.number(&value("off")), Some(0));
        assert_eq!(option.number(&value("false")), Some(0));
        assert_eq!(option.number(&value("maybe")), None);
    }
}
