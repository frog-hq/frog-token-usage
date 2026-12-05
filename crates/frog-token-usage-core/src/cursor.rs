use crate::model::{SkipCounts, UsageRecord};
use crate::providers::AgentId;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::Metadata;
use std::path::Path;

/// Version of what the parsers return for a given file.
///
/// Cached entries written under another value are ignored and the file is
/// read again. Raise it whenever a parser would return different records or
/// skip counts for the same bytes, or the encoding of an entry changes.
pub const PARSER_CACHE_SCHEMA: u32 = 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileCacheKey {
    pub agent: AgentId,
    pub dev: u64,
    pub ino: u64,
}

impl FileCacheKey {
    #[must_use]
    pub fn storage_key(self) -> String {
        format!("{}:{:x}:{:x}", self.agent.slug(), self.dev, self.ino)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedFileEntry {
    pub schema: u32,
    pub size: u64,
    pub mtime_ns: i128,
    pub records: Vec<UsageRecord>,
    #[serde(default)]
    pub skipped: SkipCounts,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScanCache {
    pub entries: HashMap<String, CachedFileEntry>,
}

impl ScanCache {
    #[must_use]
    pub fn lookup(&self, key: FileCacheKey, size: u64, mtime_ns: i128) -> Option<&[UsageRecord]> {
        self.lookup_entry(key, size, mtime_ns)
            .map(|entry| entry.records.as_slice())
    }

    #[must_use]
    pub fn lookup_entry(
        &self,
        key: FileCacheKey,
        size: u64,
        mtime_ns: i128,
    ) -> Option<&CachedFileEntry> {
        self.entries.get(&key.storage_key()).filter(|entry| {
            entry.schema == PARSER_CACHE_SCHEMA && entry.size == size && entry.mtime_ns == mtime_ns
        })
    }

    pub fn store(
        &mut self,
        key: FileCacheKey,
        size: u64,
        mtime_ns: i128,
        records: Vec<UsageRecord>,
    ) {
        self.store_entry(key, size, mtime_ns, records, SkipCounts::default());
    }

    pub fn store_entry(
        &mut self,
        key: FileCacheKey,
        size: u64,
        mtime_ns: i128,
        records: Vec<UsageRecord>,
        skipped: SkipCounts,
    ) {
        self.entries.insert(
            key.storage_key(),
            CachedFileEntry {
                schema: PARSER_CACHE_SCHEMA,
                size,
                mtime_ns,
                records,
                skipped,
            },
        );
    }

    pub fn retain_max(&mut self, max_entries: usize) {
        if self.entries.len() <= max_entries {
            return;
        }
        let mut by_mtime: Vec<(String, i128)> = self
            .entries
            .iter()
            .map(|(k, v)| (k.clone(), v.mtime_ns))
            .collect();
        by_mtime.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let keep: std::collections::HashSet<String> = by_mtime
            .into_iter()
            .take(max_entries)
            .map(|(k, _)| k)
            .collect();
        self.entries.retain(|k, _| keep.contains(k));
    }
}

#[must_use]
pub fn file_identity(
    agent: AgentId,
    path: &Path,
    meta: &Metadata,
) -> (Option<FileCacheKey>, u64, i128) {
    let size = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i128::try_from(d.as_nanos()).unwrap_or(0));

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        let dev = meta.dev();
        let ino = meta.ino();
        (Some(FileCacheKey { agent, dev, ino }), size, mtime_ns)
    }

    #[cfg(not(unix))]
    {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(path.to_string_lossy().as_bytes());
        let digest = h.finalize();
        let mut dev_bytes = [0u8; 8];
        let mut ino_bytes = [0u8; 8];
        dev_bytes.copy_from_slice(&digest[0..8]);
        ino_bytes.copy_from_slice(&digest[8..16]);
        (
            Some(FileCacheKey {
                agent,
                dev: u64::from_le_bytes(dev_bytes),
                ino: u64::from_le_bytes(ino_bytes),
            }),
            size,
            mtime_ns,
        )
    }
}
