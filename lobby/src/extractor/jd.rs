use anyhow::anyhow;

use super::{Extractor, FeatureExtractor, Value, YamlFeature};
use crate::error::Result;

pub struct JakAndDaxter;

/// The bundle sizes the world offers, which `random` picks from. With the host setting
/// `enforce_friendly_options`, it picks only from the ones within 10 to 200, but the lobby
/// generates with that setting off.
const GLOBAL_BUNDLE_SIZES: &[u64] = &[
    1, 2, 4, 5, 8, 10, 16, 20, 25, 40, 50, 80, 100, 125, 200, 250, 400, 500, 1000, 2000,
];
const PER_LEVEL_BUNDLE_SIZES: &[u64] = &[1, 2, 5, 10, 25, 50];

impl FeatureExtractor for JakAndDaxter {
    fn game(&self) -> &'static str {
        "Jak and Daxter: The Precursor Legacy"
    }

    fn extract_features(&self, extractor: &mut Extractor) -> Result<()> {
        let global_orbsanity_weight = extractor
            .get_option_probability("enable_orbsanity", |value| value.as_str() == Some("global"))?;
        extractor.with_weight(
            global_orbsanity_weight,
            |extractor: &mut Extractor| -> Result<()> {
                extractor.register_ranged_feature(
                    YamlFeature::OrbSanity,
                    "global_orbsanity_bundle_size",
                    10,
                    200,
                    GLOBAL_BUNDLE_SIZES,
                    orb_value_to_u64,
                )?;

                Ok(())
            },
        )?;

        let per_level_weight = extractor.get_option_probability("enable_orbsanity", |value| {
            value.as_str() == Some("per_level")
        })?;
        extractor.with_weight(
            per_level_weight,
            |extractor: &mut Extractor| -> Result<()> {
                extractor.register_ranged_feature(
                    YamlFeature::OrbSanity,
                    "level_orbsanity_bundle_size",
                    10,
                    200,
                    PER_LEVEL_BUNDLE_SIZES,
                    orb_value_to_u64,
                )?;

                Ok(())
            },
        )?;
        Ok(())
    }
}

fn orb_value_to_u64(value: &Value) -> Result<u64> {
    let Some(value) = value.as_str() else {
        Err(anyhow!("Invalid orb option value"))?
    };

    let Some(value) = value.split('_').next() else {
        Err(anyhow!("Invalid orb option value. Should be x_orb(s)"))?
    };

    Ok(value.parse::<u64>()?)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use anyhow::anyhow;
    use saphyr::LoadableYamlNode;

    use super::JakAndDaxter;
    use crate::error::Result;
    use crate::extractor::{Extractor, FeatureExtractor, Value, YamlFeature, YamlFeatures};

    const GAME: &str = "Jak and Daxter: The Precursor Legacy";

    fn features(options: &str) -> Result<YamlFeatures> {
        let raw_yaml = format!("\"{GAME}\":\n{options}");
        let yaml: Value = Value::load_from_str(&raw_yaml)?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("No YAML document"))?;
        let mut extractor = Extractor::new(&yaml)?;
        extractor.set_game(GAME, 10000)?;
        JakAndDaxter.extract_features(&mut extractor)?;
        Ok(extractor.finalize())
    }

    #[test]
    fn test_random_bundle_sizes_are_read() -> Result<()> {
        // From issue #17
        let options = "  enable_orbsanity: random\n  global_orbsanity_bundle_size: random\n  level_orbsanity_bundle_size: random\n";
        assert!(features(options).is_ok());
        Ok(())
    }

    #[test]
    fn test_random_global_bundle_size_is_outside_the_friendly_sizes_half_the_time() -> Result<()> {
        let options = "  enable_orbsanity: global\n  global_orbsanity_bundle_size: random\n";
        let expected = HashMap::from([(YamlFeature::OrbSanity, 5000)]);
        assert_eq!(features(options)?, expected);

        let options = "  enable_orbsanity: global\n  global_orbsanity_bundle_size: Random\n";
        assert_eq!(features(options)?, expected);
        Ok(())
    }

    #[test]
    fn test_random_per_level_bundle_size_is_outside_the_friendly_sizes_half_the_time() -> Result<()>
    {
        let options = "  enable_orbsanity: per_level\n  level_orbsanity_bundle_size: random\n";
        let expected = HashMap::from([(YamlFeature::OrbSanity, 5000)]);
        assert_eq!(features(options)?, expected);
        Ok(())
    }

    #[test]
    fn test_weighted_random_bundle_size_is_spread_over_the_sizes() -> Result<()> {
        // Half the time random, which is half the time outside 10 to 200, and half the time 20
        let options = "  enable_orbsanity: global\n  global_orbsanity_bundle_size:\n    random: 1\n    20_orbs: 1\n";
        let expected = HashMap::from([(YamlFeature::OrbSanity, 2500)]);
        assert_eq!(features(options)?, expected);
        Ok(())
    }

    #[test]
    fn test_friendly_bundle_size_has_no_feature() -> Result<()> {
        let options = "  enable_orbsanity: global\n  global_orbsanity_bundle_size: 20_orbs\n";
        assert_eq!(features(options)?, HashMap::new());

        let options = "  enable_orbsanity: global\n  global_orbsanity_bundle_size: 1_orb\n";
        let expected = HashMap::from([(YamlFeature::OrbSanity, 10000)]);
        assert_eq!(features(options)?, expected);
        Ok(())
    }
}
