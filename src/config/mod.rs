use std::time::Duration;

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub listen_addr: String,
    pub port: u16,
    pub cache_dir: String,
    pub cache_max_size: u64,
    pub cache_ttl: Duration,
    pub delay_enabled: bool,
    pub delay_duration: Duration,
    pub block_postinstall: bool,
    pub sfw_enabled: bool,
    pub malware_enabled: bool,
    pub pypi_url: String,
    pub npm_url: String,
    pub api_enabled: bool,
    pub api_key: String,
    pub metrics_enabled: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            listen_addr: "0.0.0.0".to_string(),
            port: 8080,
            cache_dir: "/var/cache/depwarden".to_string(),
            cache_max_size: 10 * 1024 * 1024 * 1024, // 10 GB
            cache_ttl: Duration::from_secs(24 * 3600),
            delay_enabled: true,
            delay_duration: Duration::from_secs(30 * 60),
            block_postinstall: true,
            sfw_enabled: false,
            malware_enabled: true,
            pypi_url: "https://pypi.org".to_string(),
            npm_url: "https://registry.npmjs.org".to_string(),
            api_enabled: true,
            api_key: String::new(),
            metrics_enabled: true,
        }
    }
}

impl AppConfig {
    /// Load from environment variables
    pub fn from_env() -> Self {
        let mut cfg = Self::default();

        if let Ok(v) = std::env::var("DEPWARDEN_LISTEN_ADDR") {
            cfg.listen_addr = v;
        }
        if let Ok(v) = std::env::var("DEPWARDEN_PORT") {
            if let Ok(p) = v.parse() {
                cfg.port = p;
            }
        }
        if let Ok(v) = std::env::var("DEPWARDEN_CACHE_DIR") {
            cfg.cache_dir = v;
        }
        if std::env::var("DEPWARDEN_DELAY_ENABLED").as_deref() == Ok("false") {
            cfg.delay_enabled = false;
        }
        if let Ok(v) = std::env::var("DEPWARDEN_PYPI_URL") {
            cfg.pypi_url = v;
        }
        if let Ok(v) = std::env::var("DEPWARDEN_NPM_URL") {
            cfg.npm_url = v;
        }
        if let Ok(v) = std::env::var("DEPWARDEN_API_KEY") {
            cfg.api_key = v;
        }

        cfg
    }
}