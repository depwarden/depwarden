use regex::Regex;
use std::sync::RwLock;
use std::sync::OnceLock;

/// Represents a detected install-time script
#[derive(Clone, Debug, serde::Serialize)]
pub struct PostInstallScript {
    pub package_name: String,
    pub version: String,
    pub script_type: String,
    pub content: String,
    pub blocked: bool,
}

/// Known dangerous patterns for install scripts
fn dangerous_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        vec![
            Regex::new(r#"(?i)(curl|wget|fetch)\s+(-[a-zA-Z]*[oO]\s+[\S]+|[\S]+)\s*[|;]\s*(bash|sh|zsh)"#).unwrap(),
            Regex::new(r#"(?i)child_process\.exec"#).unwrap(),
            Regex::new(r#"(?i)(rm\s+-rf\s+[/~]|rmdir\s+[/~])"#).unwrap(),
            Regex::new(r#"(?i)chmod\s+777"#).unwrap(),
            Regex::new(r#"(?i)(/dev/tcp|/dev/udp)"#).unwrap(),
            Regex::new(r#"(?i)base64\s+--decode\s*[|;]\s*(bash|sh)"#).unwrap(),
            Regex::new(r#"(?i)(sudo|su)\s+"#).unwrap(),
        ]
    })
}

/// Scans package metadata for post-install scripts
pub struct ScriptScanner {
    block_enabled: RwLock<bool>,
    scanned_count: RwLock<u64>,
    blocked_count: RwLock<u64>,
}

impl ScriptScanner {
    pub fn new(block_enabled: bool) -> Self {
        Self {
            block_enabled: RwLock::new(block_enabled),
            scanned_count: RwLock::new(0),
            blocked_count: RwLock::new(0),
        }
    }

    pub fn set_block_enabled(&self, enabled: bool) {
        *self.block_enabled.write().unwrap() = enabled;
    }

    /// Scan npm package.json scripts for dangerous patterns
    pub fn scan_npm_scripts(
        &self,
        pkg_name: &str,
        version: &str,
        package_json: &str,
    ) -> (Vec<PostInstallScript>, bool) {
        let mut findings = Vec::new();
        let mut should_block = false;

        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(package_json) {
            if let Some(scripts) = parsed.get("scripts").and_then(|s| s.as_object()) {
                for script_type in &["preinstall", "install", "postinstall"] {
                    if let Some(content) = scripts.get(*script_type).and_then(|s| s.as_str()) {
                        if !content.trim().is_empty() {
                            let dangerous = dangerous_patterns().iter().any(|p| p.is_match(content));
                            let finding = PostInstallScript {
                                package_name: pkg_name.to_string(),
                                version: version.to_string(),
                                script_type: script_type.to_string(),
                                content: content.to_string(),
                                blocked: dangerous,
                            };
                            if dangerous {
                                should_block = true;
                            }
                            findings.push(finding);
                        }
                    }
                }
            }
        }

        *self.scanned_count.write().unwrap() += 1;
        if should_block && *self.block_enabled.read().unwrap() {
            *self.blocked_count.write().unwrap() += 1;
        }

        (findings, should_block && *self.block_enabled.read().unwrap())
    }

    /// Scan PyPI setup.py/setup.cfg for post-install hooks
    pub fn scan_pypi_setup(
        &self,
        pkg_name: &str,
        version: &str,
        setup_content: &str,
    ) -> (Vec<PostInstallScript>, bool) {
        let mut findings = Vec::new();
        let mut should_block = false;

        let dangerous_patterns = ["os.system", "subprocess", "exec(", "eval(", "__import__"];

        for pattern in &dangerous_patterns {
            if setup_content.contains(pattern) {
                findings.push(PostInstallScript {
                    package_name: pkg_name.to_string(),
                    version: version.to_string(),
                    script_type: "setup_hook".to_string(),
                    content: pattern.to_string(),
                    blocked: true,
                });
                should_block = true;
            }
        }

        *self.scanned_count.write().unwrap() += 1;
        if should_block && *self.block_enabled.read().unwrap() {
            *self.blocked_count.write().unwrap() += 1;
        }

        (findings, should_block && *self.block_enabled.read().unwrap())
    }

    pub fn stats(&self) -> serde_json::Value {
        serde_json::json!({
            "scanned_count": *self.scanned_count.read().unwrap(),
            "blocked_count": *self.blocked_count.read().unwrap(),
            "block_enabled": *self.block_enabled.read().unwrap(),
        })
    }
}