use serde::{Deserialize, Serialize};

const fn default_delay_days() -> u32 {
    7
}

fn default_upstream_url() -> String {
    "https://pypi.org".to_string()
}

/// Proxy-specific configuration, loaded from the `settings.proxy` block in
/// each environment's YAML file.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ProxyConfig {
    /// Number of days a new package version must age before being served.
    #[serde(default = "default_delay_days")]
    pub delay_days: u32,

    /// Upstream `PyPI` registry URL.
    #[serde(default = "default_upstream_url")]
    pub upstream_url: String,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            delay_days: default_delay_days(),
            upstream_url: default_upstream_url(),
        }
    }
}

/// Wrapper for the top-level `settings:` block in Loco's YAML config.
///
/// Loco stores the entire `settings:` subtree as a `serde_json::Value` on
/// `ctx.config.settings`. This struct lets us deserialize just the `proxy`
/// sub-key.
#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq, Eq)]
pub struct Settings {
    #[serde(default)]
    pub proxy: ProxyConfig,
}

impl Settings {
    /// Parse `Settings` from the optional `serde_json::Value` stored in
    /// `ctx.config.settings`.  Missing or null values fall back to defaults.
    ///
    /// # Errors
    ///
    /// Returns the `serde_json::Error` from `serde_json::from_value` if a
    /// present, non-null value does not deserialize into `Settings` (e.g. a
    /// field has the wrong type).
    pub fn from_json(value: Option<&serde_json::Value>) -> Result<Self, serde_json::Error> {
        match value {
            None | Some(serde_json::Value::Null) => Ok(Self::default()),
            Some(v) => serde_json::from_value(v.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_config_deserializes_full_config() {
        let value = serde_json::json!({
            "delay_days": 3,
            "upstream_url": "https://example.com"
        });
        let cfg: ProxyConfig = serde_json::from_value(value).expect("deserialization failed");
        assert_eq!(cfg.delay_days, 3);
        assert_eq!(cfg.upstream_url, "https://example.com");
    }

    #[test]
    fn proxy_config_applies_defaults_when_fields_absent() {
        let value = serde_json::json!({});
        let cfg: ProxyConfig = serde_json::from_value(value).expect("deserialization failed");
        assert_eq!(cfg.delay_days, 7);
        assert_eq!(cfg.upstream_url, "https://pypi.org");
    }

    #[test]
    fn proxy_config_applies_default_upstream_when_only_delay_set() {
        let value = serde_json::json!({ "delay_days": 0 });
        let cfg: ProxyConfig = serde_json::from_value(value).expect("deserialization failed");
        assert_eq!(cfg.delay_days, 0);
        assert_eq!(cfg.upstream_url, "https://pypi.org");
    }

    #[test]
    fn proxy_config_default_impl_matches_serde_defaults() {
        let def = ProxyConfig::default();
        assert_eq!(def.delay_days, 7);
        assert_eq!(def.upstream_url, "https://pypi.org");
    }

    #[test]
    fn settings_from_none_returns_defaults() {
        let s = Settings::from_json(None).expect("should not fail");
        assert_eq!(s.proxy, ProxyConfig::default());
    }

    #[test]
    fn settings_from_json_null_returns_defaults() {
        let s = Settings::from_json(Some(&serde_json::Value::Null)).expect("should not fail");
        assert_eq!(s, Settings::default());
    }

    #[test]
    fn settings_from_json_parses_proxy_block() {
        let json: serde_json::Value = serde_json::json!({
            "proxy": {
                "delay_days": 1,
                "upstream_url": "https://pypi.org"
            }
        });
        let s = Settings::from_json(Some(&json)).expect("should not fail");
        assert_eq!(s.proxy.delay_days, 1);
        assert_eq!(s.proxy.upstream_url, "https://pypi.org");
    }

    #[test]
    fn settings_from_json_uses_defaults_for_missing_proxy_fields() {
        let json: serde_json::Value = serde_json::json!({ "proxy": {} });
        let s = Settings::from_json(Some(&json)).expect("should not fail");
        assert_eq!(s.proxy, ProxyConfig::default());
    }

    #[test]
    fn settings_from_json_missing_proxy_key_uses_defaults() {
        let json: serde_json::Value = serde_json::json!({ "other_key": 42 });
        let s = Settings::from_json(Some(&json)).expect("should not fail");
        assert_eq!(s.proxy, ProxyConfig::default());
    }
}
