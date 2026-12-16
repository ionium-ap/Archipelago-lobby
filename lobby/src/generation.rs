use std::{collections::HashSet, path::Path};

use crate::{
    db::{sanitize_yaml_name, YamlId},
    error::Result,
};
use wq::JobId;

#[derive(Default)]
pub struct GenerationInfo {
    pub log_file: Option<String>,
    pub output_file: Option<String>,
}

pub fn get_generation_info(job_id: JobId, output_dir: &Path) -> Result<GenerationInfo> {
    let mut log_file = None;
    let mut output_file = None;

    let gen_out_path = output_dir.join(job_id.to_string());

    let Ok(entries) = gen_out_path.read_dir() else {
        return Ok(GenerationInfo::default());
    };

    for entry in entries {
        let entry = entry?;
        let file_name = entry
            .file_name()
            .into_string()
            .expect("Failed to read dir entry");
        if file_name.ends_with(".zip") {
            output_file = Some(file_name.clone());
        }
        if file_name.ends_with(".log") {
            log_file = Some(file_name.clone());
        }
    }

    Ok(GenerationInfo {
        log_file,
        output_file,
    })
}

/// What Archipelago orders the YAMLs it generates from by: their file names, compared with
/// Python's `str.casefold()`, Unicode's full case folding. Not lowercasing, which differs for
/// `ß` (folded to `ss`), a final Greek sigma (`ς`, folded to `σ`) and Greek symbol letters
/// such as `ϐ`, among others.
pub fn ap_sort_key(file_name: &str) -> String {
    caseless::default_case_fold_str(file_name)
}

/// The file name of each YAML in the zip of the room's YAMLs that generation is given, in the
/// order of the player names given, sanitized. No two fold the same, see [`ap_sort_key`]:
/// Archipelago would order those by the order its filesystem lists them in.
pub fn yaml_file_names(sanitized_names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut emitted_names = HashSet::new();
    sanitized_names
        .into_iter()
        .map(|player_name| {
            let mut file_name = format!("{player_name}.yaml");
            let mut suffix = 0u64;
            while !emitted_names.insert(ap_sort_key(&file_name)) {
                file_name = format!("{player_name}_{suffix}.yaml");
                suffix += 1;
            }
            file_name
        })
        .collect()
}

/// The YAMLs of the room in the order of their slots, with their file names. Each YAML is its
/// id and its player's name as written, in the order the room lists them (by id), which is the
/// one the zip of the room's YAMLs is made in.
pub fn get_slots(room_yamls: &[(YamlId, &str)]) -> Vec<(String, YamlId)> {
    let file_names = yaml_file_names(room_yamls.iter().map(|(_, name)| sanitize_yaml_name(name)));
    let mut slots = Vec::from_iter(file_names.into_iter().zip(room_yamls.iter().map(|y| y.0)));
    slots.sort_by_cached_key(|(file_name, _)| ap_sort_key(file_name));

    slots
}

#[cfg(test)]
mod tests {
    use super::{ap_sort_key, yaml_file_names};

    fn names(names: &[&str]) -> Vec<String> {
        yaml_file_names(names.iter().map(|name| name.to_string()))
    }

    #[test]
    fn test_slots_are_in_the_order_python_casefold_gives() {
        let mut file_names = vec![
            "Strasse1.yaml",
            "Straße.yaml",
            "ΑΣ~.yaml",
            "ΑΣa.yaml",
            "ϐήτα.yaml",
            "βα.yaml",
            "γ.yaml",
            "zz.yaml",
        ];
        file_names.sort_by_cached_key(|name| ap_sort_key(name));

        // `sorted(names, key=str.casefold)` in Python 3.12, as the generator runs it. Sorted by
        // `str.lower` instead, each of the three pairs would be the other way around.
        let python = [
            "Straße.yaml",
            "Strasse1.yaml",
            "zz.yaml",
            "ΑΣa.yaml",
            "ΑΣ~.yaml",
            "ϐήτα.yaml",
            "βα.yaml",
            "γ.yaml",
        ];
        assert_eq!(file_names, python);
    }

    #[test]
    fn test_file_names_that_differ_only_in_case_get_a_suffix() {
        assert_eq!(names(&["a", "A", "a"]), ["a.yaml", "A_0.yaml", "a_1.yaml"]);
    }

    #[test]
    fn test_file_names_that_fold_the_same_get_a_suffix() {
        // Archipelago would order the two by how its filesystem lists them
        assert_eq!(
            names(&["Straße", "Strasse", "ΟΔΟΣ", "οδοσ"]),
            ["Straße.yaml", "Strasse_0.yaml", "ΟΔΟΣ.yaml", "οδοσ_0.yaml"]
        );
    }
}
