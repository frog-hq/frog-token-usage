#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use frog_token_usage_core::{scan, scan_budgeted, ScanBudget, ScanStoreOpenError, SqliteScanStore};
use rusqlite::Connection;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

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
fn file_that_cannot_be_a_cache_is_refused_and_left_unchanged() {
    let dir = TempDir::new().unwrap();
    assert!(SqliteScanStore::open(&dir.path().join("missing-dir/scan.db")).is_none());
    assert!(SqliteScanStore::open(dir.path()).is_none());

    let foreign = dir.path().join("notes.json");
    fs::write(&foreign, "{\"not\":\"a database\"}").unwrap();
    make_world_readable(&foreign);
    let before = (fs::read(&foreign).unwrap(), mode(&foreign));
    assert!(SqliteScanStore::open(&foreign).is_none());
    assert!((fs::read(&foreign).unwrap(), mode(&foreign)) == before);

    let damaged_foreign = dir.path().join("damaged-foreign.db");
    let mut bytes = b"SQLite format 3\0".to_vec();
    bytes.extend_from_slice(&[0xAB; 4_000]);
    fs::write(&damaged_foreign, &bytes).unwrap();
    assert_eq!(
        SqliteScanStore::try_open(&damaged_foreign).err(),
        Some(ScanStoreOpenError::NotAScanCache)
    );
    assert_eq!(fs::read(&damaged_foreign).unwrap(), bytes);
}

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
            "UPDATE scan_files SET schema = schema - 1, records = x'0100'",
            [],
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
