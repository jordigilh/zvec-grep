//! Persisted full-text analysis and explicit, field-wise configuration updates.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{EngineError, EngineResult};

/// Analysis shared by indexing and querying one workspace's full-text fields.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FtsConfig {
    pub tokenizer: String,
    pub filters: Vec<String>,
    #[serde(default)]
    pub extra_params: Map<String, Value>,
}

impl Default for FtsConfig {
    fn default() -> Self {
        Self {
            tokenizer: "standard".into(),
            filters: vec!["lowercase".into()],
            extra_params: Map::new(),
        }
    }
}

impl FtsConfig {
    pub(crate) fn has_code_filter(&self) -> bool {
        self.filters.iter().any(|filter| filter == "code")
    }

    /// Split identifiers before lowercase or stemming can erase case boundaries.
    pub(crate) fn prepend_code_filter(&mut self) {
        self.filters.insert(0, "code".into());
    }

    /// Historical analysis for indexes created before FTS settings were persisted.
    pub(crate) fn jieba_lowercase() -> Self {
        Self {
            tokenizer: "jieba".into(),
            filters: vec!["lowercase".into()],
            extra_params: Map::new(),
        }
    }

    /// Checks that analyzer names can be passed to the native string API.
    ///
    /// # Errors
    /// Returns an error for blank names or embedded null bytes.
    pub(crate) fn validate(&self) -> EngineResult<()> {
        for name in std::iter::once(&self.tokenizer).chain(&self.filters) {
            if name.trim().is_empty() || name.contains('\0') {
                return Err(EngineError::invalid_argument(
                    "FTS tokenizer and filter names must be nonempty strings without null bytes",
                ));
            }
        }
        Ok(())
    }
}

/// Omitted fields retain their base value; supplied lists and objects replace it.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FtsConfigUpdate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokenizer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_params: Option<Map<String, Value>>,
}

impl FtsConfigUpdate {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tokenizer.is_none() && self.filters.is_none() && self.extra_params.is_none()
    }

    /// Whether this update supplies an explicit filter list. Presets are
    /// resolved before transport, so a preset request arrives with filters set.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "used by resolve_index_analysis tests; production calls it through the inline resolution"
        )
    )]
    pub(crate) fn specifies_filters(&self) -> bool {
        self.filters.is_some()
    }

    /// Applies explicit overrides without merging filter lists or parameter objects.
    ///
    /// # Errors
    /// Returns an error for malformed tokenizer or filter names.
    pub fn apply(&self, base: &FtsConfig) -> EngineResult<FtsConfig> {
        let config = FtsConfig {
            tokenizer: self
                .tokenizer
                .clone()
                .unwrap_or_else(|| base.tokenizer.clone()),
            filters: self.filters.clone().unwrap_or_else(|| base.filters.clone()),
            extra_params: self
                .extra_params
                .clone()
                .unwrap_or_else(|| base.extra_params.clone()),
        };
        config.validate()?;
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_analysis_is_standard_lowercase_for_new_workspaces() {
        let config = FtsConfig::default();
        assert_eq!(config.tokenizer, "standard");
        assert_eq!(config.filters, ["lowercase"]);
        assert!(config.extra_params.is_empty());
        assert_eq!(
            config,
            serde_json::from_value(json!({
                "tokenizer": "standard", "filters": ["lowercase"]
            }))
            .expect("serialize round trip")
        );
    }

    #[test]
    fn historical_analysis_is_jieba_lowercase_for_legacy_indexes() {
        let config = FtsConfig::jieba_lowercase();
        assert_eq!(config.tokenizer, "jieba");
        assert_eq!(config.filters, ["lowercase"]);
    }

    #[test]
    fn fts_updates_replace_lists_and_objects_and_preserve_omitted_fields() {
        let base: FtsConfig = serde_json::from_value(json!({
            "tokenizer": "standard", "filters": ["lowercase", "stemmer"],
            "extraParams": {"stemmer_lang": "russian", "max_token_length": 100}
        }))
        .expect("base config");
        let patch: FtsConfigUpdate = serde_json::from_value(json!({
            "filters": [], "extraParams": {}
        }))
        .expect("explicit empty values");
        let config = patch.apply(&base).expect("clear filters and parameters");
        assert_eq!(config.tokenizer, "standard");
        assert!(config.filters.is_empty());
        assert!(config.extra_params.is_empty());
        assert_eq!(
            FtsConfigUpdate::default().apply(&base).expect("inherit"),
            base
        );
        let patch: FtsConfigUpdate = serde_json::from_value(json!({
            "extraParams": {"stemmer_lang": "english"}
        }))
        .expect("replace object");
        assert_eq!(patch.apply(&base).expect("replace").extra_params.len(), 1);
    }

    #[test]
    fn fts_configuration_preserves_native_names_and_parameters() {
        let value = json!({
            "tokenizer": "another-tokenizer", "filters": ["another-filter"],
            "extraParams": {"another-option": {"values": [1, 2]}}
        });
        let update: FtsConfigUpdate = serde_json::from_value(value.clone()).expect("update");
        let config = update.apply(&FtsConfig::default()).expect("pass through");
        assert_eq!(serde_json::to_value(config).expect("encode"), value);
    }

    #[test]
    fn blank_or_nul_names_are_rejected() {
        for tokenizer in ["", " \t", "bad\0name"] {
            let config = FtsConfig {
                tokenizer: tokenizer.into(),
                ..FtsConfig::default()
            };
            assert!(config.validate().is_err(), "{tokenizer:?}");
        }
        let config = FtsConfig {
            filters: vec!["bad\0name".into()],
            ..FtsConfig::default()
        };
        assert!(config.validate().is_err());
        FtsConfig::default().validate().expect("valid config");
    }

    #[test]
    fn code_filter_detection_and_prepending_keep_existing_positions() {
        let mut config = FtsConfig {
            filters: vec!["lowercase".into()],
            ..FtsConfig::default()
        };
        assert!(!config.has_code_filter());
        config.prepend_code_filter();
        assert_eq!(config.filters, ["code", "lowercase"]);
        assert!(config.has_code_filter());
        let explicit = FtsConfig {
            filters: vec!["lowercase".into(), "code".into()],
            ..FtsConfig::default()
        };
        assert!(explicit.has_code_filter());
        assert!(
            FtsConfigUpdate {
                filters: Some(Vec::new()),
                ..FtsConfigUpdate::default()
            }
            .specifies_filters()
        );
        assert!(
            !FtsConfigUpdate {
                tokenizer: Some("standard".into()),
                ..FtsConfigUpdate::default()
            }
            .specifies_filters()
        );
    }
}
