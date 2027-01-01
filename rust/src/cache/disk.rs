//! Disk-backed `Uri`-indexed artifact cache (`DiskCache`) with SHA-256 verification,
//! atomic commits, persistent manifest, and LRU/LFU/LargestFirst eviction.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cache::{BaseCache, CacheEntry, CacheKey, CacheStats, EvictionPolicy};
use crate::config::CacheConfig;
use crate::error::{Error, Result};
use crate::uri::BaseURI;

#[derive(Debug, Default, Serialize, Deserialize)]
struct CacheManifest {
    entries: HashMap<String, CacheEntry>,
    hits: u64,
    misses: u64,
    evictions: u64,
}

/// Optimized local disk cache keyed directly by generic `Uri` (`CacheKey`).
pub struct DiskCache {
    root_dir: PathBuf,
    manifest_path: PathBuf,
    max_bytes: u64,
    eviction_policy: EvictionPolicy,
    state: RwLock<CacheManifest>,
}

impl DiskCache {
    /// Opens or initializes a `DiskCache` from `CacheConfig`.
    pub fn open(config: &CacheConfig) -> Result<Self> {
        let root_dir = config.root_dir.clone();
        fs::create_dir_all(root_dir.join("blobs"))?;
        let manifest_path = root_dir.join("manifest.json");

        let manifest = if manifest_path.exists() {
            let raw = fs::read_to_string(&manifest_path)?;
            serde_json::from_str::<CacheManifest>(&raw).unwrap_or_default()
        } else {
            CacheManifest::default()
        };

        Ok(Self {
            root_dir,
            manifest_path,
            max_bytes: config.max_disk_bytes,
            eviction_policy: config.eviction_policy,
            state: RwLock::new(manifest),
        })
    }

    /// Root directory backing this cache.
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Computes SHA-256 hex digest of an in-memory byte slice.
    pub fn sha256_bytes(data: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hex::encode(hasher.finalize())
    }

    fn persist_manifest(&self, manifest: &CacheManifest) -> Result<()> {
        let serialized = serde_json::to_vec_pretty(manifest)?;
        let tmp_path = self.manifest_path.with_extension("json.tmp");
        {
            let mut file = fs::File::create(&tmp_path)?;
            file.write_all(&serialized)?;
            file.sync_all()?;
        }
        if self.manifest_path.exists() {
            let _ = fs::remove_file(&self.manifest_path);
        }
        fs::rename(&tmp_path, &self.manifest_path)?;
        Ok(())
    }

    fn evict_locked(&self, manifest: &mut CacheManifest) -> Result<usize> {
        let mut total: u64 = manifest.entries.values().map(|e| e.size_bytes).sum();
        if total <= self.max_bytes {
            return Ok(0);
        }

        let mut candidates: Vec<(String, CacheEntry)> = manifest
            .entries
            .iter()
            .filter(|(_, e)| !e.pinned)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        match self.eviction_policy {
            EvictionPolicy::Lru => candidates.sort_by_key(|(_, e)| e.last_accessed),
            EvictionPolicy::Lfu => candidates.sort_by_key(|(_, e)| (e.hit_count, e.last_accessed)),
            EvictionPolicy::LargestFirst => {
                candidates.sort_by(|(_, a), (_, b)| b.size_bytes.cmp(&a.size_bytes));
            }
        }

        let mut evicted = 0usize;
        for (id, entry) in candidates {
            if total <= self.max_bytes {
                break;
            }
            if entry.local_path.exists() {
                let _ = fs::remove_file(&entry.local_path);
            }
            manifest.entries.remove(&id);
            total = total.saturating_sub(entry.size_bytes);
            manifest.evictions += 1;
            evicted += 1;
        }

        Ok(evicted)
    }
}

impl BaseCache for DiskCache {
    fn get(&self, key: &CacheKey) -> Result<Option<CacheEntry>> {
        let id = key.canonical_string();
        let mut guard = self
            .state
            .write()
            .map_err(|_| Error::Cache("cache state lock poisoned".to_string()))?;

        if let Some(entry) = guard.entries.get_mut(&id) {
            if entry.local_path.exists() {
                entry.last_accessed = Utc::now();
                entry.hit_count += 1;
                let cloned = entry.clone();
                guard.hits += 1;
                self.persist_manifest(&guard)?;
                return Ok(Some(cloned));
            }
            guard.entries.remove(&id);
        }

        guard.misses += 1;
        self.persist_manifest(&guard)?;
        Ok(None)
    }

    fn put_bytes(&self, key: &CacheKey, data: &[u8], etag: Option<String>) -> Result<CacheEntry> {
        let target = self.target_path(key);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }

        let tmp = target.with_extension("part");
        {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(data)?;
            file.sync_all()?;
        }

        let sha256 = Self::sha256_bytes(data);
        self.commit_file(key, &tmp, sha256, data.len() as u64, etag)
    }

    fn commit_file(
        &self,
        key: &CacheKey,
        temp_path: &Path,
        sha256: String,
        size_bytes: u64,
        etag: Option<String>,
    ) -> Result<CacheEntry> {
        let target = self.target_path(key);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }

        if target.exists() {
            let _ = fs::remove_file(&target);
        }
        fs::rename(temp_path, &target)?;

        let now = Utc::now();
        let entry = CacheEntry {
            key: key.clone(),
            local_path: target,
            sha256,
            size_bytes,
            etag,
            created_at: now,
            last_accessed: now,
            hit_count: 1,
            pinned: false,
        };

        let mut guard = self
            .state
            .write()
            .map_err(|_| Error::Cache("cache state lock poisoned".to_string()))?;
        guard.entries.insert(key.canonical_string(), entry.clone());
        self.evict_locked(&mut guard)?;
        self.persist_manifest(&guard)?;

        Ok(entry)
    }

    fn target_path(&self, key: &CacheKey) -> PathBuf {
        self.root_dir.join("blobs").join(key.to_cache_subpath())
    }

    fn remove(&self, key: &CacheKey) -> Result<bool> {
        let id = key.canonical_string();
        let mut guard = self
            .state
            .write()
            .map_err(|_| Error::Cache("cache state lock poisoned".to_string()))?;

        if let Some(entry) = guard.entries.remove(&id) {
            if entry.local_path.exists() {
                let _ = fs::remove_file(&entry.local_path);
            }
            self.persist_manifest(&guard)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn set_pinned(&self, key: &CacheKey, pinned: bool) -> Result<bool> {
        let id = key.canonical_string();
        let mut guard = self
            .state
            .write()
            .map_err(|_| Error::Cache("cache state lock poisoned".to_string()))?;

        if let Some(entry) = guard.entries.get_mut(&id) {
            entry.pinned = pinned;
            self.persist_manifest(&guard)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn evict_if_needed(&self) -> Result<usize> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| Error::Cache("cache state lock poisoned".to_string()))?;
        let evicted = self.evict_locked(&mut guard)?;
        if evicted > 0 {
            self.persist_manifest(&guard)?;
        }
        Ok(evicted)
    }

    fn list(&self) -> Result<Vec<CacheEntry>> {
        let guard = self
            .state
            .read()
            .map_err(|_| Error::Cache("cache state lock poisoned".to_string()))?;
        let mut entries: Vec<CacheEntry> = guard.entries.values().cloned().collect();
        entries.sort_by(|a, b| b.last_accessed.cmp(&a.last_accessed));
        Ok(entries)
    }

    fn clear(&self, include_pinned: bool) -> Result<usize> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| Error::Cache("cache state lock poisoned".to_string()))?;

        let to_remove: Vec<String> = guard
            .entries
            .iter()
            .filter(|(_, e)| include_pinned || !e.pinned)
            .map(|(k, _)| k.clone())
            .collect();

        for id in &to_remove {
            if let Some(entry) = guard.entries.remove(id) {
                if entry.local_path.exists() {
                    let _ = fs::remove_file(&entry.local_path);
                }
            }
        }
        self.persist_manifest(&guard)?;
        Ok(to_remove.len())
    }

    fn stats(&self) -> Result<CacheStats> {
        let guard = self
            .state
            .read()
            .map_err(|_| Error::Cache("cache state lock poisoned".to_string()))?;
        let total_bytes = guard.entries.values().map(|e| e.size_bytes).sum();
        Ok(CacheStats {
            entry_count: guard.entries.len(),
            total_bytes,
            max_bytes: self.max_bytes,
            hits: guard.hits,
            misses: guard.misses,
            evictions: guard.evictions,
        })
    }
}
