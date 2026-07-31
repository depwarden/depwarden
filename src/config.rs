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

    // ---------------------------------------------------------------------------
    // ProxyConfig deserialization
    // ---------------------------------------------------------------------------

    #[test]
    fn proxy_config_deserializes_full_yaml() {
        let yaml = r#"
delay_days: 3
upstream_url: "https://example.com"
"#;
        let cfg: ProxyConfig = serde_yaml_from_str(yaml);
        assert_eq!(cfg.delay_days, 3);
        assert_eq!(cfg.upstream_url, "https://example.com");
    }

    #[test]
    fn proxy_config_applies_defaults_when_fields_absent() {
        let yaml = "{}";
        let cfg: ProxyConfig = serde_yaml_from_str(yaml);
        assert_eq!(cfg.delay_days, 7);
        assert_eq!(cfg.upstream_url, "https://pypi.org");
    }

    #[test]
    fn proxy_config_applies_default_upstream_when_only_delay_set() {
        let yaml = "delay_days: 0";
        let cfg: ProxyConfig = serde_yaml_from_str(yaml);
        assert_eq!(cfg.delay_days, 0);
        assert_eq!(cfg.upstream_url, "https://pypi.org");
    }

    // Directly exercises the integer branch (line 172) and the bare-key /
    // empty-value branch (line 174) inside `naive_yaml_to_json`.
    #[test]
    fn naive_yaml_to_json_integer_branch() {
        // "delay_days: 3" — val="3" parses as u64 → Number branch (line 172)
        let v = naive_yaml_to_json("delay_days: 3");
        assert_eq!(v["delay_days"], serde_json::Value::Number(3u64.into()));
    }

    #[test]
    fn naive_yaml_to_json_empty_value_branch() {
        // "upstream_url:" — val="" → empty-object branch (line 174)
        let v = naive_yaml_to_json("upstream_url:");
        assert_eq!(
            v["upstream_url"],
            serde_json::Value::Object(serde_json::Map::new())
        );
    }

    #[test]
    fn proxy_config_default_impl_matches_serde_defaults() {
        let def = ProxyConfig::default();
        assert_eq!(def.delay_days, 7);
        assert_eq!(def.upstream_url, "https://pypi.org");
    }

    // ---------------------------------------------------------------------------
    // Settings deserialization (via serde_json::Value, as Loco uses it)
    // ---------------------------------------------------------------------------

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

    // ---------------------------------------------------------------------------
    // Helper — parse YAML into T via serde_json round-trip (same path Loco uses)
    // ---------------------------------------------------------------------------

    /// Deserialize a YAML string into T.
    ///
    /// In tests we use `serde_json` round-trip to mirror Loco's own behaviour
    /// (Loco parses YAML into a `serde_json::Value` before storing it on the
    /// context).  A direct `serde_yaml` parse also works since the types are
    /// compatible, but using JSON keeps the test path realistic.
    fn serde_yaml_from_str<T: for<'de> Deserialize<'de>>(s: &str) -> T {
        // Parse YAML → serde_yaml::Value → JSON string → serde_json::Value → T
        // We avoid a `serde_yaml` dependency by instead using serde_json
        // with a hand-crafted JSON string for simple cases, but the cleanest
        // approach is to use serde_json directly with a JSON literal.
        //
        // For the tests above the inputs are simple enough that we convert YAML
        // to JSON ourselves. Since we already have serde_json in scope and the
        // test inputs are trivial, we inline a tiny YAML→JSON mapper here.
        let json_value = naive_yaml_to_json(s);
        serde_json::from_value(json_value).expect("deserialization failed")
    }

    /// Minimal YAML→JSON converter sufficient for the flat structures used in
    /// these tests (no nested objects, no arrays, only scalar values).
    fn naive_yaml_to_json(yaml: &str) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        for line in yaml.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((key, val)) = trimmed.split_once(':') {
                map.insert(
                    key.trim().to_string(),
                    yaml_scalar_to_json(val.trim().trim_matches('"')),
                );
            }
        }
        serde_json::Value::Object(map)
    }

    fn yaml_scalar_to_json(val: &str) -> serde_json::Value {
        if let Ok(n) = val.parse::<u64>() {
            serde_json::Value::Number(n.into())
        } else if val.is_empty() {
            serde_json::Value::Object(serde_json::Map::new())
        } else {
            serde_json::Value::String(val.to_string())
        }
    }
}
