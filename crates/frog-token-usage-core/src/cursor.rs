use crate::model::{SkipCounts, UsageRecord};
use crate::providers::AgentId;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::Metadata;
use std::path::Path;

/// Version of what a scan makes of a given file. It is public as
/// [`crate::COUNTING_REVISION`].
///
/// Cached entries written under another value are ignored and the file is
/// read again, and a consumer that stores rows discards them. Raise it
/// whenever the same files could give different rows or diagnostics: a
/// parser returns different records or skip counts for the same bytes, the
/// fold counts the same records differently, or the encoding of an entry
/// changes.
pub(crate) const PARSER_CACHE_SCHEMA: u32 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileCacheKey {
    pub(crate) agent: AgentId,
    pub(crate) dev: u64,
    pub(crate) ino: u64,
}

impl FileCacheKey {
    pub(crate) fn storage_key(self) -> String {
        format!("{}:{:x}:{:x}", self.agent.slug(), self.dev, self.ino)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedFileEntry {
    pub(crate) schema: u32,
    pub(crate) size: u64,
    pub(crate) mtime_ns: i128,
    pub(crate) records: Vec<UsageRecord>,
    #[serde(default)]
    pub(crate) skipped: SkipCounts,
}

/// What a [`crate::ScanStore`] does for a scan. A store may fail silently: a
/// `lookup` that returns `None` and a `store` that does nothing only make the
/// scan read the file again.
pub trait FileStore {
    fn lookup(&mut self, key: FileCacheKey, size: u64, mtime_ns: i128) -> Option<CachedFileEntry>;
    fn store(&mut self, key: FileCacheKey, entry: &CachedFileEntry);
    fn finish(&mut self, complete: bool, live: &[FileCacheKey]);
}

/// A scan cache kept in memory.
///
/// It holds, per scanned file, the file's device and inode numbers, size and
/// modification time and the events parsed from it: hashed session and
/// message ids, token counts, timestamps and model ids. It can be serialized
/// to keep it between runs; entries written by a release with other parsers
/// are ignored.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScanCache {
    entries: HashMap<String, CachedFileEntry>,
}

impl ScanCache {
    /// The number of files the cache holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache holds no file.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl FileStore for ScanCache {
    fn lookup(&mut self, key: FileCacheKey, size: u64, mtime_ns: i128) -> Option<CachedFileEntry> {
        self.entries
            .get(&key.storage_key())
            .filter(|entry| {
                entry.schema == PARSER_CACHE_SCHEMA
                    && entry.size == size
                    && entry.mtime_ns == mtime_ns
            })
            .cloned()
    }

    fn store(&mut self, key: FileCacheKey, entry: &CachedFileEntry) {
        self.entries.insert(key.storage_key(), entry.clone());
    }

    fn finish(&mut self, complete: bool, live: &[FileCacheKey]) {
        if complete {
            let keep: HashSet<String> = live.iter().map(|key| key.storage_key()).collect();
            self.entries.retain(|key, _| keep.contains(key));
        }
    }
}

pub(crate) fn file_identity(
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
