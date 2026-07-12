use chrono::{DateTime, Utc};
use lru::LruCache;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use tokio::fs;

/// Metadata for a cached package entry
#[derive(Clone, Debug)]
pub struct CacheEntry {
    pub key: String,
    pub path: PathBuf,
    pub size: u64,
    pub created_at: DateTime<Utc>,
    pub accessed_at: DateTime<Utc>,
    pub hit_count: u64,
    pub registry: String,
    pub package_name: String,
    pub version: String,
}

/// Thread-safe LRU cache with TTL for package artifacts
pub struct Cache {
    inner: Mutex<CacheInner>,
    base_dir: PathBuf,
    max_size: u64,
    ttl: Duration,
}

struct CacheInner {
    entries: LruCache<String, CacheEntry>,
    current_size: u64,
}

impl Cache {
    pub fn new(base_dir: &str, max_size: u64, ttl: Duration) -> Self {
        // Create cache directory
        std::fs::create_dir_all(base_dir).ok();

        let capacity = NonZeroUsize::new(100_000).unwrap_or(NonZeroUsize::MIN);
        let cache = Self {
            inner: Mutex::new(CacheInner {
                entries: LruCache::new(capacity),
                current_size: 0,
            }),
            base_dir: PathBuf::from(base_dir),
            max_size,
            ttl,
        };

        // Recover existing entries
        cache.recover();

        cache
    }

    fn recover(&self) {
        if let Ok(entries) = std::fs::read_dir(&self.base_dir) {
            let mut inner = self.inner.lock().unwrap();
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("pkg") {
                    continue;
                }
                let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                if let Ok(meta) = entry.metadata() {
                    let age = SystemTime::now()
                        .duration_since(meta.modified().unwrap_or(SystemTime::now()))
                        .unwrap_or_default();
                    if age > self.ttl * 7 {
                        std::fs::remove_file(&path).ok();
                        continue;
                    }
                    let cache_entry = CacheEntry {
                        key: stem.to_string(),
                        path,
                        size: meta.len(),
                        created_at: DateTime::from(meta.created().unwrap_or(SystemTime::now())),
                        accessed_at: DateTime::from(meta.modified().unwrap_or(SystemTime::now())),
                        hit_count: 0,
                        registry: String::new(),
                        package_name: String::new(),
                        version: String::new(),
                    };
                    inner.current_size += meta.len();
                    inner.entries.put(stem.to_string(), cache_entry);
                }
            }
        }
    }

    /// Store a package in the cache
    pub async fn store(
        &self,
        registry: &str,
        pkg_name: &str,
        version: &str,
        data: &[u8],
    ) -> Result<String, Box<dyn std::error::Error>> {
        let key = cache_key(registry, pkg_name, version);
        let dest_path = self.base_dir.join(format!("{}.pkg", key));

        // Write data to disk
        fs::write(&dest_path, data).await?;

        let now = Utc::now();
        let entry = CacheEntry {
            key: key.clone(),
            path: dest_path,
            size: data.len() as u64,
            created_at: now,
            accessed_at: now,
            hit_count: 0,
            registry: registry.to_string(),
            package_name: pkg_name.to_string(),
            version: version.to_string(),
        };

        let mut inner = self.inner.lock().unwrap();

        // Evict if needed
        while inner.current_size + data.len() as u64 > self.max_size {
            let evicted = inner.entries.pop_lru();
            if let Some((_, removed)) = evicted {
                inner.current_size -= removed.size;
                std::fs::remove_file(&removed.path).ok();
            } else {
                break;
            }
        }

        // Remove existing entry if any
        if let Some(old) = inner.entries.pop(&key) {
            inner.current_size -= old.size;
            std::fs::remove_file(&old.path).ok();
        }

        inner.current_size += data.len() as u64;
        inner.entries.put(key.clone(), entry);

        Ok(key)
    }

    /// Get a package from cache. Returns None if not found or expired.
    pub fn get(&self, registry: &str, pkg_name: &str, version: &str) -> Option<CacheEntry> {
        let key = cache_key(registry, pkg_name, version);
        let mut inner = self.inner.lock().unwrap();

        if let Some(entry) = inner.entries.get(&key) {
            let age = Utc::now() - entry.created_at;
            if age.to_std().unwrap_or_default() > self.ttl {
                let (_, removed) = inner.entries.pop_entry(&key).unwrap();
                inner.current_size -= removed.size;
                std::fs::remove_file(&removed.path).ok();
                return None;
            }
            let mut entry = entry.clone();
            entry.hit_count += 1;
            entry.accessed_at = Utc::now();
            inner.entries.put(key, entry.clone());
            return Some(entry);
        }
        None
    }

    /// Get cache statistics
    pub fn stats(&self) -> HashMap<String, u64> {
        let inner = self.inner.lock().unwrap();
        let mut stats = HashMap::new();
        stats.insert("entry_count".to_string(), inner.entries.len() as u64);
        stats.insert("current_size".to_string(), inner.current_size);
        stats.insert("max_size".to_string(), self.max_size);
        stats
    }
}

fn cache_key(registry: &str, pkg_name: &str, version: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{}:{}:{}", registry, pkg_name, version));
    let result = hasher.finalize();
    hex::encode(&result[..16])
}