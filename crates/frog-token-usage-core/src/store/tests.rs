#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::model::SkipReason;
use tempfile::TempDir;

fn record(seed: u64) -> UsageRecord {
    let digest = |salt: u64| hex_encode(&(seed * 31 + salt).to_le_bytes().repeat(2));
    UsageRecord {
        agent: AgentId::ALL[seed as usize % AgentId::ALL.len()],
        session_id: if seed.is_multiple_of(7) {
            format!("raw session {seed} é")
        } else {
            digest(1)
        },
        dedup_key: if seed.is_multiple_of(5) {
            "ABCDEF0123456789ABCDEF0123456789".to_string()
        } else {
            digest(2)
        },
        codex_mirror_turn: match seed % 4 {
            0 => Some((digest(3), digest(4))),
            1 => Some((String::new(), "turn".to_string())),
            _ => None,
        },
        model: format!("model-{}", seed % 3),
        timestamp_ms: if seed == 9 {
            -5
        } else {
            1_796_000_000_000 + seed as i64
        },
        tokens: TokenCounts {
            input: seed,
            cache_write: seed << 20,
            cache_read: u64::MAX - seed,
            output: 0,
            reasoning: 127 + seed,
        },
        cache_write_1h: if seed.is_multiple_of(2) {
            seed << 19
        } else {
            0
        },
        reported_cost_micros: match seed % 3 {
            0 => None,
            1 => Some(0),
            _ => Some(u64::MAX),
        },
        restamped_copies: match seed % 5 {
            0 | 1 => None,
            2 => Some(RestampedCopies::default()),
            3 => Some(RestampedCopies {
                only_at_its_own_time: true,
                forked_from: Some("raw parent é".to_string()),
            }),
            _ => Some(RestampedCopies {
                only_at_its_own_time: false,
                forked_from: Some(digest(5)),
            }),
        },
    }
}

fn as_json(records: &[UsageRecord]) -> String {
    serde_json::to_string(records).unwrap_or_default()
}

#[test]
fn layout_check_names_the_columns_the_layout_creates() {
    let conn = Connection::open_in_memory();
    assert!(conn.is_ok());
    let Ok(conn) = conn else {
        return;
    };
    assert_eq!(holds_only_our_layout(&conn).ok(), Some(false));
    assert!(conn.execute_batch(CREATE_LAYOUT).is_ok());
    assert_eq!(holds_only_our_layout(&conn).ok(), Some(true));
    assert!(conn
        .execute_batch("CREATE TABLE other (id INTEGER)")
        .is_ok());
    assert_eq!(holds_only_our_layout(&conn).ok(), Some(false));
}

#[test]
fn compact_record_encoding_round_trips_every_field() {
    for count in [0usize, 1, 2, 50] {
        let records: Vec<UsageRecord> = (0..count as u64).map(record).collect();
        let blob = encode_records(&records);
        let decoded = decode_records(&blob);
        assert_eq!(
            decoded.as_deref().map(as_json),
            Some(as_json(&records)),
            "{count} records"
        );
    }
    let digests: Vec<UsageRecord> = [11, 13, 17, 23].map(record).to_vec();
    assert!(
        encode_records(&digests).len() < as_json(&digests).len() / 3,
        "digest identifiers are stored as 16 bytes"
    );
}

#[test]
fn damaged_record_blobs_decode_to_nothing_instead_of_panicking() {
    let records: Vec<UsageRecord> = (0..20).map(record).collect();
    let blob = encode_records(&records);
    for cut in 0..blob.len() {
        assert!(decode_records(&blob[..cut]).is_none(), "cut at {cut}");
    }
    let mut trailing = blob.clone();
    trailing.push(0);
    assert!(decode_records(&trailing).is_none());
    let mut other_version = blob.clone();
    other_version[0] = RECORDS_ENCODING + 1;
    assert!(decode_records(&other_version).is_none());
    for index in 0..blob.len() {
        let mut flipped = blob.clone();
        flipped[index] ^= 0xFF;
        let _ = decode_records(&flipped);
    }
    assert!(decode_records(&[RECORDS_ENCODING, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F]).is_none());
}

#[test]
fn record_encoding_names_agents_by_slug_and_refuses_a_slug_it_does_not_know() {
    let one = [record(1)];
    let slug = one[0].agent.slug();
    let blob = encode_records(&one);
    let named = blob.windows(slug.len()).position(|w| w == slug.as_bytes());
    assert_eq!(
        named,
        Some(3),
        "the slug follows the encoding version, the agent count and its own length"
    );
    assert_eq!(&blob[..3], &[RECORDS_ENCODING, 1, slug.len() as u8]);

    let mut unknown = blob.clone();
    unknown[3] ^= 0x01;
    assert!(
        decode_records(&unknown).is_none(),
        "an entry of an agent this build does not have is read again from its file"
    );

    let per_agent: Vec<UsageRecord> = (0..AgentId::ALL.len() as u64).map(record).collect();
    let decoded = decode_records(&encode_records(&per_agent)).unwrap_or_default();
    let agents: Vec<AgentId> = decoded.iter().map(|rec| rec.agent).collect();
    assert_eq!(agents, AgentId::ALL);
}

fn key(ino: u64) -> FileCacheKey {
    FileCacheKey {
        agent: AgentId::Claude,
        dev: 7,
        ino,
    }
}

fn entry(seed: u64) -> CachedFileEntry {
    let mut skipped = SkipCounts::default();
    skipped.add(SkipReason::OversizeLine, seed);
    CachedFileEntry {
        schema: PARSER_CACHE_SCHEMA,
        size: 1_000 + seed,
        mtime_ns: 1_796_000_000_000_000_000 + i128::from(seed),
        records: (0..seed % 4)
            .map(|n| UsageRecord {
                agent: AgentId::Claude,
                session_id: format!("{:032x}", seed * 100 + n),
                dedup_key: format!("{:032x}", seed * 1_000 + n),
                codex_mirror_turn: None,
                model: "claude-sonnet-4-6".to_string(),
                timestamp_ms: 1_796_000_000_000 + (seed * 10 + n) as i64,
                tokens: TokenCounts {
                    input: seed,
                    cache_write: seed,
                    output: n,
                    ..TokenCounts::default()
                },
                cache_write_1h: seed / 2,
                reported_cost_micros: (n == 1).then_some(seed),
                restamped_copies: None,
            })
            .collect(),
        skipped,
    }
}

fn json(entry: &CachedFileEntry) -> String {
    serde_json::to_string(entry).unwrap()
}

fn found(store: &mut SqliteScanStore, seed: u64) -> Option<String> {
    let wanted = entry(seed);
    store
        .lookup(key(seed), wanted.size, wanted.mtime_ns)
        .map(|entry| json(&entry))
}

fn stored_seeds(path: &Path, seeds: std::ops::Range<u64>) -> Vec<u64> {
    let mut store = SqliteScanStore::open(path).unwrap();
    seeds
        .filter(|&seed| found(&mut store, seed).is_some())
        .collect()
}

#[test]
fn store_file_is_private_and_entries_survive_reopening() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("scan-cache.db");
    let mut store = SqliteScanStore::open(&path).unwrap();
    for seed in 0..5 {
        store.store(key(seed), &entry(seed));
    }
    store.finish(false, &[]);
    drop(store);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in fs::read_dir(dir.path()).unwrap() {
            let file = file.unwrap();
            assert_eq!(
                file.metadata().unwrap().permissions().mode() & 0o777,
                0o600,
                "{:?}",
                file.file_name()
            );
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    let mut store = SqliteScanStore::open(&path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "an existing cache file is made private again"
        );
    }
    for seed in 0..5 {
        assert_eq!(found(&mut store, seed), Some(json(&entry(seed))), "{seed}");
    }
    let wanted = entry(3);
    assert!(store
        .lookup(key(3), wanted.size + 1, wanted.mtime_ns)
        .is_none());
    assert!(store
        .lookup(key(3), wanted.size, wanted.mtime_ns + 1)
        .is_none());
    assert!(store
        .lookup(key(99), wanted.size, wanted.mtime_ns)
        .is_none());

    let mut older_parser = entry(4);
    older_parser.schema = PARSER_CACHE_SCHEMA - 1;
    store.store(key(4), &older_parser);
    assert_eq!(
        found(&mut store, 4),
        None,
        "an entry written by another parser version is not served"
    );
    assert!(store.is_usable());
}

#[test]
fn batches_committed_before_the_process_dies_are_kept() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("scan-cache.db");
    let mut store = SqliteScanStore::open(&path).unwrap();
    for seed in 0..200 {
        store.store(key(seed), &entry(seed));
    }
    std::mem::forget(store);

    let kept = stored_seeds(&path, 0..200);
    assert!(
        kept.len() >= 137,
        "a batch is committed at least every 64 files, so fewer than 64 of 200 can be lost; found {}",
        kept.len()
    );
    assert_eq!(kept, (0..kept.len() as u64).collect::<Vec<_>>());
}

#[test]
fn complete_scan_drops_entries_of_files_that_no_longer_exist() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("scan-cache.db");
    let live = [key(1), key(3), key(1_000)];

    let mut store = SqliteScanStore::open(&path).unwrap();
    for seed in 0..5 {
        store.store(key(seed), &entry(seed));
    }
    store.finish(false, &live);
    drop(store);
    assert_eq!(stored_seeds(&path, 0..5), vec![0, 1, 2, 3, 4]);

    let mut store = SqliteScanStore::open(&path).unwrap();
    store.finish(true, &live);
    assert!(store.is_usable());
    drop(store);
    assert_eq!(stored_seeds(&path, 0..5), vec![1, 3]);
}

#[test]
fn store_that_cannot_be_used_is_refused_without_touching_foreign_files() {
    let dir = TempDir::new().unwrap();
    assert!(SqliteScanStore::open(&dir.path().join("missing-dir/scan.db")).is_none());
    assert!(SqliteScanStore::open(dir.path()).is_none());

    let foreign = dir.path().join("notes.json");
    fs::write(&foreign, "{\"not\":\"a database\"}").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&foreign, fs::Permissions::from_mode(0o644)).unwrap();
    }
    assert!(SqliteScanStore::open(&foreign).is_none());
    assert_eq!(
        fs::read_to_string(&foreign).unwrap(),
        "{\"not\":\"a database\"}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&foreign).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    let damaged_foreign = dir.path().join("damaged-foreign.db");
    let mut bytes = b"SQLite format 3\0".to_vec();
    bytes.extend_from_slice(&[0xAB; 4_000]);
    fs::write(&damaged_foreign, &bytes).unwrap();
    assert_eq!(
        SqliteScanStore::try_open(&damaged_foreign).err(),
        Some(ScanStoreOpenError::NotAScanCache)
    );
    assert_eq!(fs::read(&damaged_foreign).unwrap(), bytes);

    let damaged = dir.path().join("damaged.db");
    let mut store = SqliteScanStore::open(&damaged).unwrap();
    for seed in 0..40 {
        store.store(key(seed), &entry(seed));
    }
    store.finish(false, &[]);
    drop(store);
    let mut bytes = fs::read(&damaged).unwrap();
    assert!(bytes.len() > 4_096);
    bytes[100..].fill(0xAB);
    fs::write(&damaged, bytes).unwrap();
    let mut store = SqliteScanStore::open(&damaged).unwrap();
    assert_eq!(
        found(&mut store, 1),
        None,
        "a damaged cache of ours is replaced"
    );
    store.store(key(1), &entry(1));
    store.finish(false, &[]);
    assert_eq!(found(&mut store, 1), Some(json(&entry(1))));
}

fn mode(path: &Path) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        0
    }
}

fn make_world_readable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    #[cfg(not(unix))]
    let _ = path;
}

const LAYOUT_BEFORE_THE_APPLICATION_ID: &str = "CREATE TABLE scan_files (key TEXT PRIMARY KEY, schema INTEGER NOT NULL, size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL, min_ts INTEGER, max_ts INTEGER, skipped TEXT NOT NULL, records BLOB NOT NULL);";

#[test]
fn cache_written_before_the_application_id_existed_is_adopted() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("scan-cache.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(&format!(
        "{LAYOUT_BEFORE_THE_APPLICATION_ID} PRAGMA user_version = 1;"
    ))
    .unwrap();
    conn.execute(
        "INSERT INTO scan_files VALUES ('claude:7:1', ?1, 1, 1, NULL, NULL, '{}', x'0100')",
        [PARSER_CACHE_SCHEMA - 1],
    )
    .unwrap();
    drop(conn);
    make_world_readable(&path);
    let application_id = |path: &Path| fs::read(path).unwrap()[68..72].to_vec();
    assert_eq!(application_id(&path), [0, 0, 0, 0]);

    let mut store = SqliteScanStore::try_open(&path).unwrap();
    assert!(store.lookup(key(1), 1, 1).is_none());
    store.store(key(2), &entry(2));
    store.finish(false, &[]);
    drop(store);
    assert_ne!(application_id(&path), [0, 0, 0, 0]);
    #[cfg(unix)]
    assert_eq!(mode(&path), 0o600);

    let fresh = dir.path().join("fresh.db");
    drop(SqliteScanStore::open(&fresh).unwrap());
    assert_eq!(application_id(&fresh), application_id(&path));
    assert_eq!(stored_seeds(&path, 0..5), vec![2]);
}

#[test]
fn cache_that_another_process_is_writing_is_left_intact_and_this_scan_runs_uncached() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("scan-cache.db");
    let mut store = SqliteScanStore::open(&path).unwrap();
    for seed in 0..5 {
        store.store(key(seed), &entry(seed));
    }
    store.finish(false, &[]);
    drop(store);

    let other_process = Connection::open(&path).unwrap();
    other_process.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    assert!(
        SqliteScanStore::open(&path).is_none(),
        "a locked cache is not opened, and it is not mistaken for a damaged one"
    );
    other_process.execute_batch("COMMIT;").unwrap();
    drop(other_process);

    assert_eq!(stored_seeds(&path, 0..5), vec![0, 1, 2, 3, 4]);
}

#[test]
fn memory_cache_serves_an_entry_until_its_file_changes_and_drops_entries_of_files_that_are_gone() {
    let mut cache = ScanCache::default();
    assert!(cache.is_empty());
    cache.store(key(2), &entry(2));
    cache.store(key(3), &entry(3));
    assert_eq!(cache.len(), 2);
    let found = cache.lookup(key(2), entry(2).size, entry(2).mtime_ns);
    assert_eq!(found.map(|e| json(&e)), Some(json(&entry(2))));
    assert!(cache
        .lookup(key(2), entry(2).size + 1, entry(2).mtime_ns)
        .is_none());
    assert!(cache
        .lookup(key(2), entry(2).size, entry(2).mtime_ns + 1)
        .is_none());

    let mut older_parser = entry(4);
    older_parser.schema = PARSER_CACHE_SCHEMA - 1;
    cache.store(key(4), &older_parser);
    assert!(cache
        .lookup(key(4), entry(4).size, entry(4).mtime_ns)
        .is_none());

    cache.finish(false, &[key(2)]);
    assert_eq!(cache.len(), 3, "an incomplete scan drops nothing");
    cache.finish(true, &[key(2)]);
    assert_eq!(cache.len(), 1);
    cache.finish(true, &[]);
    assert!(cache.is_empty());

    let mut decoded: ScanCache = {
        let mut cache = ScanCache::default();
        cache.store(key(1), &entry(1));
        serde_json::from_str(&serde_json::to_string(&cache).unwrap()).unwrap()
    };
    let found = decoded.lookup(key(1), entry(1).size, entry(1).mtime_ns);
    assert_eq!(found.map(|e| json(&e)), Some(json(&entry(1))));
}
