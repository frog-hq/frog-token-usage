#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use frog_token_usage_core::cursor::PARSER_CACHE_SCHEMA;
use frog_token_usage_core::{
    scan, scan_budgeted, AgentId, CachedFileEntry, FileCacheKey, ScanBudget, ScanCache, ScanStore,
    ScanStoreOpenError, SkipCounts, SkipReason, SqliteScanStore, TokenCounts, UsageRecord,
};
use rusqlite::Connection;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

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

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

const SCAN_FILES_TABLE: &str = "CREATE TABLE scan_files (key TEXT PRIMARY KEY, schema INTEGER NOT NULL, size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL, min_ts INTEGER, max_ts INTEGER, skipped TEXT NOT NULL, records BLOB NOT NULL);";

#[test]
fn sqlite_database_of_another_application_is_refused_and_left_unchanged() {
    let foreign_databases = [
        ("plain", "CREATE TABLE notes (body TEXT); INSERT INTO notes VALUES ('kept');".to_string()),
        (
            "same-user-version",
            "CREATE TABLE notes (body TEXT); INSERT INTO notes VALUES ('kept'); PRAGMA user_version = 1;".to_string(),
        ),
        (
            "same-user-version-and-table-name",
            "CREATE TABLE scan_files (key TEXT PRIMARY KEY, body TEXT); INSERT INTO scan_files VALUES ('', 'kept'); PRAGMA user_version = 1;".to_string(),
        ),
        (
            "our-table-among-others",
            format!("{SCAN_FILES_TABLE} CREATE TABLE notes (body TEXT); PRAGMA user_version = 1;"),
        ),
        (
            "our-table-under-another-application-id",
            format!("{SCAN_FILES_TABLE} PRAGMA user_version = 1; PRAGMA application_id = 1234;"),
        ),
        (
            "write-ahead-log",
            "PRAGMA journal_mode = WAL; CREATE TABLE notes (body TEXT); PRAGMA user_version = 1;".to_string(),
        ),
    ];
    for (name, sql) in foreign_databases {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("app.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(&sql)
            .unwrap();
        make_world_readable(&path);
        let before = (fs::read(&path).unwrap(), mode(&path), names(dir.path()));

        assert_eq!(
            SqliteScanStore::try_open(&path).err(),
            Some(ScanStoreOpenError::NotAScanCache),
            "{name}"
        );
        assert!(SqliteScanStore::open(&path).is_none(), "{name}");
        let after = (fs::read(&path).unwrap(), mode(&path), names(dir.path()));
        assert!(before == after, "{name} was altered");
    }
}

#[test]
fn cache_written_before_the_application_id_existed_is_adopted() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("scan-cache.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(&format!("{SCAN_FILES_TABLE} PRAGMA user_version = 1;"))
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
fn store_failing_in_the_middle_of_a_scan_degrades_to_an_uncached_scan() {
    let tmp = TempDir::new().unwrap();
    let cfg = support::golden_tree(tmp.path());
    let expected = scan(&cfg).unwrap();

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("scan-cache.db");
    let mut store = SqliteScanStore::open(&path).unwrap();
    Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TABLE scan_files;")
        .unwrap();

    let first = scan_budgeted(&cfg, &mut store, ScanBudget::UNLIMITED).unwrap();
    assert!(!store.is_usable());
    assert_eq!(first.output, expected);
    assert!(first.progress.complete);
    let second = scan_budgeted(&cfg, &mut store, ScanBudget::UNLIMITED).unwrap();
    assert_eq!(second.output, expected);
}

#[test]
fn entries_written_under_an_earlier_cache_schema_are_read_again_from_their_files() {
    let tmp = TempDir::new().unwrap();
    let cfg = support::golden_tree(tmp.path());
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("scan-cache.db");

    let mut store = SqliteScanStore::open(&path).unwrap();
    let cold = scan_budgeted(&cfg, &mut store, ScanBudget::UNLIMITED).unwrap();
    drop(store);
    let files = cold.progress.files_total;
    assert!(files > 0);

    let downgraded = Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE scan_files SET schema = ?1, records = x'0100'",
            [PARSER_CACHE_SCHEMA - 1],
        )
        .unwrap();
    assert_eq!(downgraded as u64, files);

    let mut store = SqliteScanStore::open(&path).unwrap();
    let rebuilt = scan_budgeted(&cfg, &mut store, ScanBudget::UNLIMITED).unwrap();
    assert_eq!(rebuilt.output, cold.output);
    assert_eq!(rebuilt.output.diagnostics.files_cached, 0);
    let warm = scan_budgeted(&cfg, &mut store, ScanBudget::UNLIMITED).unwrap();
    assert_eq!(warm.output.diagnostics.files_cached, files);
    assert_eq!(warm.output.hourly, cold.output.hourly);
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
fn scan_cache_keeps_its_own_lookup_and_store_when_the_store_trait_is_in_scope() {
    let mut cache = ScanCache::default();
    cache.store(key(1), 10, 100, entry(3).records);
    let records: Option<&[UsageRecord]> = cache.lookup(key(1), 10, 100);
    assert_eq!(records.map(<[UsageRecord]>::len), Some(3));
    assert!(cache.lookup(key(1), 11, 100).is_none());
    cache.retain_max(0);
    assert!(cache.entries.is_empty());

    ScanStore::store(&mut cache, key(2), &entry(2));
    let through_trait = ScanStore::lookup(&mut cache, key(2), entry(2).size, entry(2).mtime_ns);
    assert_eq!(through_trait.map(|e| json(&e)), Some(json(&entry(2))));
    ScanStore::finish(&mut cache, false, &[]);
    assert_eq!(cache.entries.len(), 1);
    ScanStore::finish(&mut cache, true, &[]);
    assert!(cache.entries.is_empty());
}
