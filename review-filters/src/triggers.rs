use saphyr::{ScalarOwned, YamlOwned as Value};

use crate::yaml_value_as_string;

/// Every value `get_choice` in Archipelago's Generate.py could roll from `val`. It takes a
/// plain value as is, rolls a mapping by its weights, and picks a list's element at random, so
/// these are the value itself, the keys with a weight above zero, or the list's elements.
/// `random.choices` never picks a key whose weight is zero or less.
pub(crate) fn possible_choices(val: &Value) -> Vec<&Value> {
    if let Some(seq) = val.as_sequence() {
        return seq.iter().collect();
    }
    if let Some(map) = val.as_mapping() {
        return map
            .iter()
            .filter(|(_, weight)| roll_weight(weight).is_some_and(|w| w > 0))
            .map(|(key, _)| key)
            .collect();
    }
    vec![val]
}

/// The weight `get_choice` gives a key of a mapping. Archipelago passes each weight through
/// Python's `int()`, which cuts a decimal down to a whole number (`2.5` is 2, `0.5` is 0), reads
/// `true` as 1, and reads a whole number written as text (`"3"`). `None` for what `int()`
/// refuses, which fails the generation.
fn roll_weight(weight: &Value) -> Option<i64> {
    if let Some(i) = weight.as_integer() {
        return Some(i);
    }
    if let Some(b) = weight.as_bool() {
        return Some(i64::from(b));
    }
    if let Some(f) = weight.as_floating_point() {
        // `as` saturates, and past the range of i64 only the sign matters here
        return f.is_finite().then(|| f.trunc() as i64);
    }
    let text = weight.as_str()?.trim();
    // Archipelago reads YAML 1.1, where these are booleans
    match text {
        "yes" | "Yes" | "YES" | "on" | "On" | "ON" => return Some(1),
        "no" | "No" | "NO" | "off" | "Off" | "OFF" => return Some(0),
        _ => {}
    }
    python_int(text)
}

/// Reads a whole number the way Python's `int()` reads text: an optional sign, then digits,
/// with single underscores allowed between them. A number too big for i64 saturates.
fn python_int(text: &str) -> Option<i64> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let well_formed = !digits.is_empty()
        && !digits.starts_with('_')
        && !digits.ends_with('_')
        && !digits.contains("__")
        && digits.chars().all(|c| c.is_ascii_digit() || c == '_');
    if !well_formed {
        return None;
    }
    let magnitude = digits
        .bytes()
        .filter(u8::is_ascii_digit)
        .fold(0i64, |n, digit| {
            n.saturating_mul(10).saturating_add(i64::from(digit - b'0'))
        });

    Some(if negative { -magnitude } else { magnitude })
}

/// Whether the option a trigger checks could roll one of the trigger's results.
fn value_can_match(val: &Value, trigger_results: &[String]) -> bool {
    possible_choices(val)
        .into_iter()
        .filter_map(yaml_value_as_string)
        .any(|choice| trigger_results.contains(&choice))
}

/// How a trigger's option changes the existing one, from the prefix on its name.
#[derive(Clone, Copy)]
enum Merge {
    /// No prefix: the trigger's value replaces the option.
    Replace,
    /// `+option`: the trigger's value is added to the option.
    Add,
    /// `-option`: the trigger's value is removed from the option.
    Remove,
}

/// One option a trigger or linked option changes.
struct TriggerOption {
    /// The section the option is in: a game's name, or `None` for the top level.
    category: Option<String>,
    key: String,
    value: Value,
    merge: Merge,
}

struct Trigger {
    /// The section the checked option is in: a game's name, or `None` for the top level.
    option_category: Option<String>,
    /// Every name `option_name` could roll; Archipelago rolls it like an option.
    option_names: Vec<String>,
    /// Every result `option_result` could roll.
    option_results: Vec<String>,
    /// False when the trigger's `percentage` rules out firing.
    can_fire: bool,
    options: Vec<TriggerOption>,
}

/// Reads a section name the way Archipelago does, where `null` or an empty name means the top
/// level. `None` when the name is neither null nor a string.
fn parse_category(val: &Value) -> Option<Option<String>> {
    if val.is_null() {
        return Some(None);
    }
    let name = val.as_str()?;
    Some((!name.is_empty()).then(|| name.to_string()))
}

/// Reads the `options` of a trigger or linked option, the options it changes grouped by
/// section. `None` when a section name or an option name can't be read.
fn parse_options(options_yaml: &Value) -> Option<Vec<TriggerOption>> {
    let mut options = Vec::new();
    let Some(outer) = options_yaml.as_mapping() else {
        return Some(options);
    };

    for (category_key, category_options) in outer.iter() {
        let category = parse_category(category_key)?;
        let Some(inner) = category_options.as_mapping() else {
            continue;
        };
        for (opt_key, opt_val) in inner.iter() {
            let raw_key = opt_key.as_str()?;
            // Archipelago strips every leading `+` and `-`, and the first one decides.
            let merge = if raw_key.starts_with('+') {
                Merge::Add
            } else if raw_key.starts_with('-') {
                Merge::Remove
            } else {
                Merge::Replace
            };
            options.push(TriggerOption {
                category: category.clone(),
                key: raw_key.trim_start_matches(['+', '-']).to_string(),
                value: opt_val.clone(),
                merge,
            });
        }
    }

    Some(options)
}

/// Whether a `percentage` lets a trigger or linked option fire at all. Archipelago fires when a
/// random number is below `percentage / 100`, so any percentage above zero can. A weighted
/// percentage, or a list of them, can if any value it could roll is above zero. A percentage
/// that's missing (100 for a trigger) or isn't a number (which Archipelago rejects at upload)
/// counts as able to fire.
fn percentage_can_fire(percentage: Option<&Value>) -> bool {
    let Some(percentage) = percentage else {
        return true;
    };
    possible_choices(percentage)
        .into_iter()
        .any(|val| percentage_value(val).is_none_or(|p| p > 0.0))
}

fn percentage_value(val: &Value) -> Option<f64> {
    val.as_integer()
        .map(|i| i as f64)
        .or_else(|| val.as_floating_point())
        .or_else(|| val.as_str().and_then(|s| s.trim().parse().ok()))
}

fn parse_trigger(trigger_yaml: &Value) -> Option<Trigger> {
    // Archipelago takes a missing category as the top level, as it does `null`.
    let category = match trigger_yaml.as_mapping_get("option_category") {
        Some(category) => parse_category(category)?,
        None => None,
    };
    // Archipelago rolls `option_name` and `option_result` with `get_choice` too, so either can
    // be weighted or a list.
    let option_names: Vec<String> = possible_choices(trigger_yaml.as_mapping_get("option_name")?)
        .into_iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let option_results: Vec<String> =
        possible_choices(trigger_yaml.as_mapping_get("option_result")?)
            .into_iter()
            .filter_map(yaml_value_as_string)
            .collect();
    if option_names.is_empty() || option_results.is_empty() {
        return None;
    }
    let options = parse_options(trigger_yaml.as_mapping_get("options")?)?;

    Some(Trigger {
        option_category: category,
        option_names,
        option_results,
        can_fire: percentage_can_fire(trigger_yaml.as_mapping_get("percentage")),
        options,
    })
}

/// The options of each top-level linked option that could fire, in order. Each is applied
/// like a trigger without a condition: Archipelago rolls only its `percentage`.
fn linked_options(yaml: &Value) -> Vec<Vec<TriggerOption>> {
    yaml.as_mapping_get("linked_options")
        .and_then(Value::as_sequence)
        .into_iter()
        .flatten()
        .filter(|linked| percentage_can_fire(linked.as_mapping_get("percentage")))
        .filter_map(|linked| parse_options(linked.as_mapping_get("options")?))
        .collect()
}

fn parse_triggers_from(val: &Value) -> impl Iterator<Item = Trigger> + '_ {
    val.as_sequence()
        .into_iter()
        .flatten()
        .filter_map(parse_trigger)
}

/// The triggers in each game section, in the order the sections appear. Archipelago runs only
/// the rolled game's section triggers; a review can't know which game a weighted `game` rolls,
/// so it runs them all.
fn game_section_triggers(yaml: &Value) -> Vec<Trigger> {
    let mut triggers = Vec::new();

    if let Some(map) = yaml.as_mapping() {
        for (key, game_section) in map.iter() {
            let Some(key_str) = key.as_str() else {
                continue;
            };
            if matches!(key_str, "triggers" | "game" | "name" | "description") {
                continue;
            }
            if let Some(game_triggers) = game_section.as_mapping_get("triggers") {
                triggers.extend(parse_triggers_from(game_triggers));
            }
        }
    }

    triggers
}

/// Applies the YAML's linked options and triggers the way `roll_settings` in Archipelago's
/// Generate.py does: the linked options first, then the top-level triggers, then the game
/// sections' triggers, each read as the YAML stands after the step before. Each one applies
/// once and in order, so it sees what earlier ones changed but not later ones. Archipelago
/// rolls a trigger's option name, its result, the option it checks, and the percentages; here
/// a trigger fires if any name it could roll names an option that could roll any of its
/// results, and a percentage above zero always lets it.
pub fn resolve_triggers(yaml: &Value) -> Value {
    resolve_triggers_and_games(yaml).0
}

/// Applies the YAML's linked options and triggers like `resolve_triggers`, and lists the games
/// the YAML could roll, once each. Archipelago rolls `game` after the linked options and the
/// top-level triggers, so these are the games any of them could set, and the games from before
/// each, which the YAML still has when it doesn't fire. The game sections' triggers run after
/// the roll and can't change it.
pub fn resolve_triggers_and_games(yaml: &Value) -> (Value, Vec<String>) {
    let mut games = Vec::new();
    let resolved = resolve_step_by_step(yaml, |current, game_rolled| {
        if !game_rolled {
            add_games(&mut games, current);
        }
    });

    (resolved, games)
}

/// The names the YAML could roll for its player, once each, as written: before Archipelago
/// fills in `{number}` and the like, and cuts them to 16 characters. Archipelago rolls `name`
/// after the linked options and all the triggers, the game sections' included, so these are
/// the names any of them could set, and the name from before each.
pub fn possible_names(yaml: &Value) -> Vec<String> {
    let mut names = Vec::new();
    resolve_step_by_step(yaml, |current, _| {
        let Some(name) = current.as_mapping_get("name") else {
            return;
        };
        for name in possible_choices(name)
            .into_iter()
            .filter_map(yaml_value_as_string)
        {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    });

    names
}

/// Applies the YAML's linked options and triggers like `resolve_triggers`, and shows `seen`
/// the YAML at the start and after each step, with whether Archipelago has rolled the game by
/// then: it rolls it before the game sections' triggers.
fn resolve_step_by_step(yaml: &Value, mut seen: impl FnMut(&Value, bool)) -> Value {
    let mut current = yaml.clone();
    seen(&current, false);

    for options in &linked_options(yaml) {
        apply_options(&mut current, options);
        seen(&current, false);
    }

    let top_level: Vec<Trigger> = current
        .as_mapping_get("triggers")
        .map(|triggers| parse_triggers_from(triggers).collect())
        .unwrap_or_default();
    for trigger in &top_level {
        apply_trigger(&mut current, trigger);
        seen(&current, false);
    }

    for trigger in &game_section_triggers(&current) {
        apply_trigger(&mut current, trigger);
        seen(&current, true);
    }

    current
}

/// Adds the games the YAML can roll as it stands to `games`, those not in it yet
fn add_games(games: &mut Vec<String>, yaml: &Value) {
    for game in crate::extract_game_names(yaml) {
        if !games.contains(&game) {
            games.push(game);
        }
    }
}

/// A section of the YAML: a game's, or the top level for `None`.
fn section<'a>(yaml: &'a Value, category: Option<&str>) -> Option<&'a Value> {
    match category {
        Some(name) => yaml.as_mapping_get(name),
        None => Some(yaml),
    }
}

fn section_mut<'a>(yaml: &'a mut Value, category: Option<&str>) -> Option<&'a mut Value> {
    match category {
        Some(name) => yaml.as_mapping_get_mut(name),
        None => Some(yaml),
    }
}

fn apply_trigger(yaml: &mut Value, trigger: &Trigger) {
    let fires = trigger.can_fire
        && section(yaml, trigger.option_category.as_deref()).is_some_and(|section| {
            trigger
                .option_names
                .iter()
                .filter_map(|name| section.as_mapping_get(name))
                .any(|option| value_can_match(option, &trigger.option_results))
        });
    if fires {
        apply_options(yaml, &trigger.options);
    }
}

fn apply_options(yaml: &mut Value, options: &[TriggerOption]) {
    for option in options {
        let Some(section) = section_mut(yaml, option.category.as_deref()) else {
            continue;
        };
        let existing = section.as_mapping_get(&option.key);
        let new_value = match option.merge {
            Merge::Replace => option.value.clone(),
            Merge::Add => merge_additive(existing, &option.value),
            Merge::Remove => merge_removal(existing, &option.value),
        };
        set_option(section, &option.key, new_value);
    }
}

/// Applies a `+option` from a trigger or linked option, following `update_weights` in
/// Archipelago's Generate.py: an option that isn't set yet takes the addition as is, two mappings add up
/// their counts, and two lists are joined. Archipelago rejects any other pair as an invalid
/// trigger; here those fall back to the existing list, if any, followed by the addition.
fn merge_additive(existing: Option<&Value>, addition: &Value) -> Value {
    let Some(existing) = existing else {
        return addition.clone();
    };

    if let (Some(existing_map), Some(addition_map)) = (existing.as_mapping(), addition.as_mapping())
    {
        let mut merged = existing_map.clone();
        for (key, value) in addition_map {
            let sum = merged
                .get(key)
                .and_then(Value::as_integer)
                .zip(value.as_integer())
                .map(|(a, b)| Value::Value(ScalarOwned::Integer(a.saturating_add(b))));
            merged.replace(key.clone(), sum.unwrap_or_else(|| value.clone()));
        }
        return Value::Mapping(merged);
    }

    let mut items: Vec<Value> = existing.as_sequence().cloned().unwrap_or_default();
    match addition.as_sequence() {
        Some(seq) => items.extend(seq.iter().cloned()),
        None => items.push(addition.clone()),
    }
    Value::Sequence(items)
}

/// Applies a `-option` from a trigger or linked option, following `update_weights` in
/// Archipelago's Generate.py: each listed value is removed from a list once, at its first
/// match, and a mapping's counts are subtracted, keeping zero and negative results. An option
/// that isn't set yet takes the trigger's value as is, as Archipelago does. Archipelago rejects any other pair,
/// and removing a list value that isn't there, as an invalid trigger; here those leave the
/// option as it was.
fn merge_removal(existing: Option<&Value>, removal: &Value) -> Value {
    let Some(existing) = existing else {
        return removal.clone();
    };

    if let (Some(existing_map), Some(removal_map)) = (existing.as_mapping(), removal.as_mapping()) {
        let mut merged = existing_map.clone();
        for (key, value) in removal_map {
            let Some(amount) = value.as_integer() else {
                continue;
            };
            let count = match merged.get(key) {
                None => 0,
                Some(current) => match current.as_integer() {
                    Some(count) => count,
                    None => continue,
                },
            };
            merged.replace(
                key.clone(),
                Value::Value(ScalarOwned::Integer(count.saturating_sub(amount))),
            );
        }
        return Value::Mapping(merged);
    }

    if let (Some(existing_seq), Some(removal_seq)) = (existing.as_sequence(), removal.as_sequence())
    {
        let mut items = existing_seq.clone();
        for value in removal_seq {
            if let Some(index) = items.iter().position(|item| item == value) {
                items.remove(index);
            }
        }
        return Value::Sequence(items);
    }

    existing.clone()
}

/// Sets one option in a section, in place, leaving every other node as it was parsed.
/// A section that isn't a mapping is left alone.
fn set_option(section: &mut Value, key: &str, value: Value) {
    if let Some(existing) = section.as_mapping_get_mut(key) {
        *existing = value;
    } else if let Some(map) = section.as_mapping_mut() {
        map.insert(Value::Value(ScalarOwned::String(key.to_string())), value);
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
    fn test_possible_names_without_triggers() {
        let yaml = parse_yaml("name: Alice\ngame: Test\nTest: {}\n");
        assert_eq!(possible_names(&yaml), ["Alice"]);
    }

    #[test]
    fn test_possible_names_from_every_kind_of_trigger() {
        // A linked option, a top-level trigger, and a game section's trigger, which Archipelago
        // runs before it rolls the name, and which can roll the name from weights
        let raw = r#"
name: Alice
game: Test
linked_options:
  - name: longer
    options:
      null:
        name: AliceFromLinkedOptions
    percentage: 50
triggers:
  - option_category: Test
    option_name: mode
    option_result: hard
    options:
      null:
        name: AliceFromATopLevelTrigger
Test:
  mode: hard
  triggers:
    - option_category: Test
      option_name: mode
      option_result: hard
      options:
        "":
          name:
            AliceFromAGameSection: 1
            Never: 0
"#;
        assert_eq!(
            possible_names(&parse_yaml(raw)),
            [
                "Alice",
                "AliceFromLinkedOptions",
                "AliceFromATopLevelTrigger",
                "AliceFromAGameSection"
            ]
        );
    }

    #[test]
    fn test_possible_names_leaves_out_a_trigger_that_cannot_fire() {
        let raw = r#"
name: Alice
game: Test
triggers:
  - option_category: Test
    option_name: mode
    option_result: hard
    options:
      null:
        name: Bob
Test:
  mode: easy
"#;
        assert_eq!(possible_names(&parse_yaml(raw)), ["Alice"]);
    }

    #[test]
    fn test_no_triggers() {
        let yaml = parse_yaml("Test:\n  death_link: true\n");
        let resolved = resolve_triggers(&yaml);
        let val = resolved
            .as_mapping_get("Test")
            .unwrap()
            .as_mapping_get("death_link")
            .unwrap();
        assert!(val.as_bool().unwrap());
    }

    #[test]
    fn test_top_level_trigger_fires() {
        let raw = r#"
triggers:
  - option_category: Test
    option_name: mode
    option_result: hard
    options:
      Test:
        death_link: true
Test:
  mode: hard
  death_link: false
"#;
        let yaml = parse_yaml(raw);
        let resolved = resolve_triggers(&yaml);
        let dl = resolved
            .as_mapping_get("Test")
            .unwrap()
            .as_mapping_get("death_link")
            .unwrap();
        assert!(dl.as_bool().unwrap());
    }

    #[test]
    fn test_trigger_does_not_fire() {
        let raw = r#"
triggers:
  - option_category: Test
    option_name: mode
    option_result: hard
    options:
      Test:
        death_link: true
Test:
  mode: easy
  death_link: false
"#;
        let yaml = parse_yaml(raw);
        let resolved = resolve_triggers(&yaml);
        let dl = resolved
            .as_mapping_get("Test")
            .unwrap()
            .as_mapping_get("death_link")
            .unwrap();
        assert!(!dl.as_bool().unwrap());
    }

    #[test]
    fn test_trigger_within_game_block() {
        let raw = r#"
Test:
  mode: hard
  death_link: false
  triggers:
    - option_category: Test
      option_name: mode
      option_result: hard
      options:
        Test:
          death_link: true
"#;
        let yaml = parse_yaml(raw);
        let resolved = resolve_triggers(&yaml);
        let dl = resolved
            .as_mapping_get("Test")
            .unwrap()
            .as_mapping_get("death_link")
            .unwrap();
        assert!(dl.as_bool().unwrap());
    }

    #[test]
    fn test_trigger_with_weighted_map() {
        let raw = r#"
triggers:
  - option_category: Test
    option_name: mode
    option_result: hard
    options:
      Test:
        death_link: true
Test:
  mode:
    hard: 50
    easy: 50
  death_link: false
"#;
        let yaml = parse_yaml(raw);
        let resolved = resolve_triggers(&yaml);
        let dl = resolved
            .as_mapping_get("Test")
            .unwrap()
            .as_mapping_get("death_link")
            .unwrap();
        assert!(dl.as_bool().unwrap());
    }

    #[test]
    fn test_trigger_weighted_map_zero_weight() {
        let raw = r#"
triggers:
  - option_category: Test
    option_name: mode
    option_result: hard
    options:
      Test:
        death_link: true
Test:
  mode:
    hard: 0
    easy: 50
  death_link: false
"#;
        let yaml = parse_yaml(raw);
        let resolved = resolve_triggers(&yaml);
        let dl = resolved
            .as_mapping_get("Test")
            .unwrap()
            .as_mapping_get("death_link")
            .unwrap();
        assert!(!dl.as_bool().unwrap());
    }

    #[test]
    fn test_trigger_sets_new_option() {
        let raw = r#"
triggers:
  - option_category: Test
    option_name: mode
    option_result: hard
    options:
      Test:
        extra_option: enabled
Test:
  mode: hard
"#;
        let yaml = parse_yaml(raw);
        let resolved = resolve_triggers(&yaml);
        let extra = resolved
            .as_mapping_get("Test")
            .unwrap()
            .as_mapping_get("extra_option")
            .unwrap();
        assert_eq!(extra.as_str().unwrap(), "enabled");
    }

    const FIRING_TRIGGER: &str = r#"
triggers:
  - option_category: Test
    option_name: mode
    option_result: hard
    options:
      Test:
        extra_option: enabled
"#;

    #[test]
    fn test_fired_trigger_keeps_non_string_keys() {
        let raw = format!(
            "{FIRING_TRIGGER}Test:\n  mode: hard\n  death_link:\n    false: 0\n    true: 50\n"
        );
        let resolved = resolve_triggers(&parse_yaml(&raw));
        let death_link = resolved
            .as_mapping_get("Test")
            .unwrap()
            .as_mapping_get("death_link")
            .unwrap()
            .as_mapping()
            .unwrap();
        let weight_of = |b: bool| {
            death_link
                .get(&Value::Value(ScalarOwned::Boolean(b)))
                .and_then(Value::as_integer)
        };
        assert_eq!(weight_of(false), Some(0));
        assert_eq!(weight_of(true), Some(50));
    }

    #[test]
    fn test_fired_trigger_keeps_mappings_inside_lists() {
        let raw = format!(
            "{FIRING_TRIGGER}Test:\n  mode: hard\n  plando_items:\n    - items:\n        Sword: 1\n      world: P2\n"
        );
        let resolved = resolve_triggers(&parse_yaml(&raw));
        let entry = &resolved
            .as_mapping_get("Test")
            .unwrap()
            .as_mapping_get("plando_items")
            .unwrap()
            .as_sequence()
            .unwrap()[0];
        assert_eq!(entry.as_mapping_get("world").unwrap().as_str(), Some("P2"));
        let sword = entry
            .as_mapping_get("items")
            .unwrap()
            .as_mapping_get("Sword");
        assert_eq!(sword.and_then(Value::as_integer), Some(1));
    }

    #[test]
    fn test_trigger_sets_weighted_mapping() {
        let raw = r#"
triggers:
  - option_category: Test
    option_name: mode
    option_result: hard
    options:
      Test:
        death_link:
          true: 1
Test:
  mode: hard
  death_link: false
"#;
        let resolved = resolve_triggers(&parse_yaml(raw));
        let death_link = resolved
            .as_mapping_get("Test")
            .unwrap()
            .as_mapping_get("death_link")
            .unwrap()
            .as_mapping()
            .unwrap();
        let weight = death_link
            .get(&Value::Value(ScalarOwned::Boolean(true)))
            .and_then(Value::as_integer);
        assert_eq!(weight, Some(1));
    }

    #[test]
    fn test_merge_additive_unset_option_takes_addition_as_is() {
        let addition = parse_yaml("Sword: 1\n");
        assert_eq!(merge_additive(None, &addition), addition);
    }

    #[test]
    fn test_merge_additive_mappings_add_counts() {
        let existing = parse_yaml("Sword: 1\nShield: 2\n");
        let addition = parse_yaml("Sword: 2\nBow: 1\n");
        let merged = merge_additive(Some(&existing), &addition);
        let count = |item| merged.as_mapping_get(item).and_then(Value::as_integer);
        assert_eq!(count("Sword"), Some(3));
        assert_eq!(count("Shield"), Some(2));
        assert_eq!(count("Bow"), Some(1));
    }

    #[test]
    fn test_merge_additive_lists_join() {
        let existing = parse_yaml("- Sword\n");
        let addition = parse_yaml("- Bow\n- Shield\n");
        let merged = merge_additive(Some(&existing), &addition);
        assert_eq!(merged, parse_yaml("- Sword\n- Bow\n- Shield\n"));
    }

    #[test]
    fn test_triggers_fire_each_other_without_looping() {
        let raw = r#"
triggers:
  - option_category: Test
    option_name: a
    option_result: "1"
    options:
      Test:
        b: "1"
  - option_category: Test
    option_name: b
    option_result: "1"
    options:
      Test:
        a: "1"
Test:
  a: "1"
  b: "0"
"#;
        let resolved = resolve_triggers(&parse_yaml(raw));
        assert_eq!(game_option(&resolved, "Test", "a").as_str(), Some("1"));
        assert_eq!(game_option(&resolved, "Test", "b").as_str(), Some("1"));
    }

    fn game_option<'a>(yaml: &'a Value, game: &str, key: &str) -> &'a Value {
        yaml.as_mapping_get(game)
            .unwrap()
            .as_mapping_get(key)
            .unwrap_or_else(|| panic!("{game} has no {key}"))
    }

    #[test]
    fn test_triggers_apply_in_order() {
        // Top-level triggers run before the game section's, each once: the first trigger
        // checks `b` before the second sets it, and the game section's trigger sees `x`, which
        // a top-level trigger set.
        let raw = r#"
triggers:
  - option_category: Test
    option_name: b
    option_result: "1"
    options:
      Test:
        c: "1"
  - option_category: Test
    option_name: a
    option_result: "1"
    options:
      Test:
        b: "1"
        x: "1"
Test:
  a: "1"
  b: "0"
  triggers:
    - option_category: Test
      option_name: x
      option_result: "1"
      options:
        Test:
          y: "1"
"#;
        let resolved = resolve_triggers(&parse_yaml(raw));
        let test = resolved.as_mapping_get("Test").unwrap();
        assert_eq!(game_option(&resolved, "Test", "b").as_str(), Some("1"));
        assert!(test.as_mapping_get("c").is_none());
        assert_eq!(game_option(&resolved, "Test", "y").as_str(), Some("1"));
    }

    #[test]
    fn test_additive_list_trigger_applies_once() {
        // The example in Archipelago's worlds/generic/docs/triggers_en.md.
        let raw = r#"
Super Metroid:
  start_location:
    landing_site: 50
    aqueduct: 50
  start_hints:
    - Morph Ball
  start_inventory:
    Power Bombs: 1
  triggers:
    - option_category: Super Metroid
      option_name: start_location
      option_result: aqueduct
      options:
        Super Metroid:
          +start_hints:
            - Gravity Suit
"#;
        let resolved = resolve_triggers(&parse_yaml(raw));
        assert_eq!(
            game_option(&resolved, "Super Metroid", "start_hints"),
            &parse_yaml("- Morph Ball\n- Gravity Suit\n")
        );
    }

    #[test]
    fn test_additive_mapping_trigger_applies_once() {
        let raw = r#"
Test:
  mode: hard
  start_inventory:
    Power Bombs: 1
  triggers:
    - option_category: Test
      option_name: mode
      option_result: hard
      options:
        Test:
          +start_inventory:
            Power Bombs: 1
"#;
        let resolved = resolve_triggers(&parse_yaml(raw));
        let inventory = game_option(&resolved, "Test", "start_inventory");
        let power_bombs = inventory.as_mapping_get("Power Bombs");
        assert_eq!(power_bombs.and_then(Value::as_integer), Some(2));
    }

    #[test]
    fn test_removal_trigger_on_list() {
        let raw = r#"
Test:
  mode: hard
  start_hints:
    - Morph Ball
    - Gravity Suit
    - Morph Ball
  triggers:
    - option_category: Test
      option_name: mode
      option_result: hard
      options:
        Test:
          -start_hints:
            - Morph Ball
            - Screw Attack
"#;
        let resolved = resolve_triggers(&parse_yaml(raw));
        let test = resolved.as_mapping_get("Test").unwrap();
        assert_eq!(
            game_option(&resolved, "Test", "start_hints"),
            &parse_yaml("- Gravity Suit\n- Morph Ball\n")
        );
        assert!(test.as_mapping_get("-start_hints").is_none());
    }

    #[test]
    fn test_removal_trigger_on_mapping() {
        let raw = r#"
Test:
  mode: hard
  start_inventory:
    Power Bombs: 1
    Missile: 5
  triggers:
    - option_category: Test
      option_name: mode
      option_result: hard
      options:
        Test:
          -start_inventory:
            Power Bombs: 1
            Super Missile: 2
"#;
        let resolved = resolve_triggers(&parse_yaml(raw));
        let inventory = game_option(&resolved, "Test", "start_inventory");
        let count = |item| inventory.as_mapping_get(item).and_then(Value::as_integer);
        assert_eq!(count("Power Bombs"), Some(0));
        assert_eq!(count("Missile"), Some(5));
        assert_eq!(count("Super Missile"), Some(-2));
    }

    #[test]
    fn test_trigger_without_category_checks_the_top_level() {
        let raw = r#"
game:
  Test: 1
  Other: 0
triggers:
  - option_name: game
    option_result: Test
    options:
      Test:
        death_link: true
Test:
  death_link: false
"#;
        let resolved = resolve_triggers(&parse_yaml(raw));
        assert_eq!(
            game_option(&resolved, "Test", "death_link").as_bool(),
            Some(true)
        );
    }

    #[test]
    fn test_null_category_means_the_top_level() {
        let raw = r#"
game: Test
description: before
triggers:
  - option_category: null
    option_name: game
    option_result: Test
    options:
      null:
        description: after
      "":
        name: Renamed
Test: {}
"#;
        let resolved = resolve_triggers(&parse_yaml(raw));
        let top = |key| resolved.as_mapping_get(key).and_then(Value::as_str);
        assert_eq!(top("description"), Some("after"));
        assert_eq!(top("name"), Some("Renamed"));
    }

    #[test]
    fn test_trigger_on_a_list_fires_if_any_element_matches() {
        let raw = r#"
Test:
  mode: [hard, easy]
  difficulty: [normal, easy]
  death_link: false
  goal: beat_the_game
  triggers:
    - option_category: Test
      option_name: mode
      option_result: hard
      options:
        Test:
          death_link: true
    - option_category: Test
      option_name: difficulty
      option_result: hard
      options:
        Test:
          goal: never
"#;
        let resolved = resolve_triggers(&parse_yaml(raw));
        assert_eq!(
            game_option(&resolved, "Test", "death_link").as_bool(),
            Some(true)
        );
        assert_eq!(
            game_option(&resolved, "Test", "goal").as_str(),
            Some("beat_the_game")
        );
    }

    #[test]
    fn test_trigger_with_weighted_result_fires_on_any_it_could_roll() {
        let raw = r#"
Test:
  mode: hard
  death_link: false
  goal: beat_the_game
  triggers:
    - option_category: Test
      option_name: mode
      option_result:
        easy: 50
        hard: 50
      options:
        Test:
          death_link: true
    - option_category: Test
      option_name: mode
      option_result:
        easy: 50
        hard: 0
      options:
        Test:
          goal: never
"#;
        let resolved = resolve_triggers(&parse_yaml(raw));
        assert_eq!(
            game_option(&resolved, "Test", "death_link").as_bool(),
            Some(true)
        );
        assert_eq!(
            game_option(&resolved, "Test", "goal").as_str(),
            Some("beat_the_game")
        );
    }

    #[test]
    fn test_trigger_reads_weights_as_archipelago_does() {
        let raw = r#"
Test:
  mode:
    easy: 0.5
    hard: 1.5
  difficulty:
    normal: '0'
    expert: ' 2 '
  speed:
    slow: 1
    fast: -1
  death_link: false
  goal: beat_the_game
  local_items: []
  triggers:
    - option_category: Test
      option_name: mode
      option_result: hard
      options:
        Test:
          death_link: true
    - option_category: Test
      option_name: difficulty
      option_result: expert
      options:
        Test:
          +local_items: [Sword]
    - option_category: Test
      option_name: mode
      option_result: easy
      options:
        Test:
          goal: never
    - option_category: Test
      option_name: speed
      option_result: fast
      options:
        Test:
          goal: never
"#;
        let resolved = resolve_triggers(&parse_yaml(raw));
        assert_eq!(
            game_option(&resolved, "Test", "death_link").as_bool(),
            Some(true)
        );
        assert_eq!(
            game_option(&resolved, "Test", "local_items")
                .as_sequence()
                .map(Vec::len),
            Some(1)
        );
        // 0.5 is cut down to 0, and a negative weight is never picked
        assert_eq!(
            game_option(&resolved, "Test", "goal").as_str(),
            Some("beat_the_game")
        );
    }

    #[test]
    fn test_python_int() {
        for (text, expected) in [
            ("3", Some(3)),
            ("+3", Some(3)),
            ("-3", Some(-3)),
            ("1_000", Some(1000)),
            ("99999999999999999999", Some(i64::MAX)),
            ("1.5", None),
            ("1__0", None),
            ("_1", None),
            ("", None),
            ("-", None),
            ("ten", None),
        ] {
            assert_eq!(python_int(text), expected, "{text}");
        }
    }

    #[test]
    fn test_trigger_with_rolled_name_checks_every_name_it_could_roll() {
        let raw = r#"
Test:
  mode: easy
  difficulty: hard
  death_link: false
  goal: beat_the_game
  triggers:
    - option_category: Test
      option_name: [mode, difficulty]
      option_result: hard
      options:
        Test:
          death_link: true
    - option_category: Test
      option_name:
        mode: 1
        difficulty: 0
      option_result: hard
      options:
        Test:
          goal: never
"#;
        let resolved = resolve_triggers(&parse_yaml(raw));
        assert_eq!(
            game_option(&resolved, "Test", "death_link").as_bool(),
            Some(true)
        );
        assert_eq!(
            game_option(&resolved, "Test", "goal").as_str(),
            Some("beat_the_game")
        );
    }

    #[test]
    fn test_trigger_with_zero_percentage_never_fires() {
        let raw = r#"
Test:
  mode: hard
  death_link: false
  triggers:
    - option_category: Test
      option_name: mode
      option_result: hard
      percentage: 0
      options:
        Test:
          death_link: true
"#;
        let resolved = resolve_triggers(&parse_yaml(raw));
        assert_eq!(
            game_option(&resolved, "Test", "death_link").as_bool(),
            Some(false)
        );
    }

    #[test]
    fn test_linked_options_apply_before_triggers() {
        let raw = r#"
linked_options:
  - name: Hard mode
    percentage: 25
    options:
      Test:
        mode: hard
        +start_inventory:
          Sword: 1
  - name: Never
    percentage: 0
    options:
      Test:
        goal: never
triggers:
  - option_category: Test
    option_name: mode
    option_result: hard
    options:
      Test:
        death_link: true
Test:
  mode: easy
  goal: beat_the_game
  death_link: false
  start_inventory:
    Sword: 1
"#;
        let resolved = resolve_triggers(&parse_yaml(raw));
        assert_eq!(
            game_option(&resolved, "Test", "mode").as_str(),
            Some("hard")
        );
        assert_eq!(
            game_option(&resolved, "Test", "death_link").as_bool(),
            Some(true)
        );
        let inventory = game_option(&resolved, "Test", "start_inventory");
        let swords = inventory.as_mapping_get("Sword");
        assert_eq!(swords.and_then(Value::as_integer), Some(2));
        assert_eq!(
            game_option(&resolved, "Test", "goal").as_str(),
            Some("beat_the_game")
        );
    }

    #[test]
    fn test_merge_removal_unset_option_takes_value_as_is() {
        let removal = parse_yaml("- Morph Ball\n");
        assert_eq!(merge_removal(None, &removal), removal);
    }
}
