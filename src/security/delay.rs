use std::collections::HashSet;
use std::sync::RwLock;
use std::time::{Duration, Instant};

/// PackageDelay implements a mechanism to delay serving newly-seen packages.
/// This blunts zero-day supply chain attacks.
pub struct PackageDelay {
    enabled: RwLock<bool>,
    delay: RwLock<Duration>,
    first_seen: RwLock<Vec<(String, Instant)>>,
    whitelist: RwLock<HashSet<String>>,
}

impl PackageDelay {
    pub fn new(enabled: bool, delay: Duration) -> Self {
        Self {
            enabled: RwLock::new(enabled),
            delay: RwLock::new(delay),
            first_seen: RwLock::new(Vec::new()),
            whitelist: RwLock::new(HashSet::new()),
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        *self.enabled.write().unwrap() = enabled;
    }

    pub fn set_delay(&self, delay: Duration) {
        *self.delay.write().unwrap() = delay;
    }

    pub fn add_to_whitelist(&self, packages: &[String]) {
        let mut wl = self.whitelist.write().unwrap();
        for pkg in packages {
            wl.insert(pkg.clone());
        }
    }

    pub fn remove_from_whitelist(&self, packages: &[String]) {
        let mut wl = self.whitelist.write().unwrap();
        for pkg in packages {
            wl.remove(pkg);
        }
    }

    /// Record that a package was seen. Returns true if first time.
    pub fn record_seen(&self, registry: &str, pkg_name: &str, version: &str) -> bool {
        let key = format!("{}:{}:{}", registry, pkg_name, version);
        let mut seen = self.first_seen.write().unwrap();
        if seen.iter().any(|(k, _)| k == &key) {
            return false;
        }
        seen.push((key, Instant::now()));
        true
    }

    /// Check if a package is currently delayed. Returns (is_delayed, remaining_wait).
    pub fn is_delayed(&self, registry: &str, pkg_name: &str, version: &str) -> (bool, Duration) {
        let enabled = *self.enabled.read().unwrap();
        if !enabled {
            return (false, Duration::ZERO);
        }

        let key = format!("{}:{}:{}", registry, pkg_name, version);
        let pkg_key = format!("{}:{}", registry, pkg_name);

        // Check whitelist
        let wl = self.whitelist.read().unwrap();
        if wl.contains(&key) || wl.contains(&pkg_key) || wl.contains(&pkg_name.to_string()) {
            return (false, Duration::ZERO);
        }

        let delay = *self.delay.read().unwrap();
        let seen = self.first_seen.read().unwrap();

        if let Some((_, first)) = seen.iter().find(|(k, _)| k == &key) {
            let elapsed = first.elapsed();
            if elapsed >= delay {
                return (false, Duration::ZERO);
            }
            return (true, delay - elapsed);
        }

        // Not yet seen - will be delayed from first request
        (true, delay)
    }

    /// Cleanup stale entries
    pub fn cleanup(&self, max_age: Duration) {
        let mut seen = self.first_seen.write().unwrap();
        seen.retain(|(_, time)| time.elapsed() < max_age);
    }

    pub fn stats(&self) -> serde_json::Value {
        serde_json::json!({
            "enabled": *self.enabled.read().unwrap(),
            "delay_seconds": self.delay.read().unwrap().as_secs(),
            "packages_tracked": self.first_seen.read().unwrap().len(),
            "whitelist_size": self.whitelist.read().unwrap().len(),
        })
    }
}