use reqwest::Client;
use std::sync::Arc;
use std::time::Duration;

use crate::cache;
use crate::security;

/// Upstream registry configuration
#[derive(Clone)]
pub struct RegistryConfig {
    pub name: String,
    pub base_url: String,
    pub proxy_path: String,
}

/// Proxy handler for package registries
pub struct Proxy {
    pub registries: Vec<RegistryConfig>,
    client: Client,
    pub cache: Arc<cache::Cache>,
    pub delay: Arc<security::delay::PackageDelay>,
    pub scanner: Arc<security::script_scanner::ScriptScanner>,
    pub sfw: Arc<security::sfw::SFW>,
    pub malware: Arc<security::malware::MalwareDetector>,
    pub total_requests: std::sync::atomic::AtomicU64,
    pub cache_hits: std::sync::atomic::AtomicU64,
}

impl Proxy {
    pub fn new(
        cache: Arc<cache::Cache>,
        delay: Arc<security::delay::PackageDelay>,
        scanner: Arc<security::script_scanner::ScriptScanner>,
        sfw: Arc<security::sfw::SFW>,
        malware: Arc<security::malware::MalwareDetector>,
    ) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(120))
            .pool_max_idle_per_host(20)
            .build()
            .expect("Failed to create HTTP client");

        Self {
            registries: vec![
                RegistryConfig {
                    name: "pypi".to_string(),
                    base_url: "https://pypi.org".to_string(),
                    proxy_path: "/pypi/".to_string(),
                },
                RegistryConfig {
                    name: "npm".to_string(),
                    base_url: "https://registry.npmjs.org".to_string(),
                    proxy_path: "/npm/".to_string(),
                },
            ],
            client,
            cache,
            delay,
            scanner,
            sfw,
            malware,
            total_requests: std::sync::atomic::AtomicU64::new(0),
            cache_hits: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Find the matching registry for a request path
    pub fn find_registry(&self, path: &str) -> Option<&RegistryConfig> {
        self.registries.iter().find(|r| path.starts_with(&r.proxy_path))
    }

    /// Handle a proxied request
    pub async fn handle_request(
        &self,
        registry: &RegistryConfig,
        path: &str,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let upstream_path = path.trim_start_matches(&registry.proxy_path);
        let upstream_url = format!(
            "{}/{}",
            registry.base_url.trim_end_matches('/'),
            upstream_path
        );

        self.client
            .get(&upstream_url)
            .header("User-Agent", "DepWarden/1.0")
            .header("Accept", "*/*")
            .send()
            .await
    }

    /// Check if a path is a package download (versus metadata)
    pub fn is_package_download(path: &str) -> bool {
        path.ends_with(".tar.gz")
            || path.ends_with(".tgz")
            || path.ends_with(".whl")
            || path.ends_with(".zip")
            || path.ends_with(".egg")
    }
}