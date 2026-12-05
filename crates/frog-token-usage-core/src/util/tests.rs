#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use rusqlite::Connection;
use ruzstd::encoding::{compress_to_vec, CompressionLevel};
use tempfile::TempDir;

fn zstd(bytes: &[u8]) -> Vec<u8> {
    compress_to_vec(bytes, CompressionLevel::Fastest)
}

fn collect_lines(path: &Path, max_line: usize, max_decoded: usize) -> (Vec<String>, u64, bool) {
    let mut lines = Vec::new();
    let stats = scan_jsonl_lines(path, max_line, max_decoded, |_, line| {
        lines.push(line.to_string());
    })
    .unwrap();
    (lines, stats.oversize_lines, stats.zstd_truncated)
}

#[test]
fn oversize_line_does_not_swallow_the_lines_after_it() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("s.jsonl");
    let mut body = String::new();
    body.push_str(r#"{"type":"user","message":{"content":""#);
    body.push_str(&"x".repeat(5 * 1024 * 1024));
    body.push_str("\"}}\n");
    for line in [r#"{"n":1}"#, r#"{"n":2}"#, r#"{"n":3}"#] {
        body.push_str(line);
        body.push('\n');
    }
    fs::write(&file, &body).unwrap();

    let (lines, oversize, truncated) = collect_lines(&file, 4 * 1024 * 1024, 1 << 20);
    assert_eq!(
        lines,
        vec![r#"{"n":1}"#, r#"{"n":2}"#, r#"{"n":3}"#],
        "the three lines after the oversize line must be delivered"
    );
    assert_eq!(oversize, 1);
    assert!(!truncated);
}

#[test]
fn oversize_final_line_without_newline_is_counted_and_dropped() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("a.jsonl");
    fs::write(&file, format!("{{\"a\":1}}\n{}", "y".repeat(4_096))).unwrap();
    let (lines, oversize, _) = collect_lines(&file, 1_024, 1 << 20);
    assert_eq!(lines, vec![r#"{"a":1}"#.to_string()]);
    assert_eq!(oversize, 1);
}

#[test]
fn unterminated_final_line_is_delivered_only_when_it_closes_its_object() {
    let tmp = TempDir::new().unwrap();
    let complete = tmp.path().join("complete.jsonl");
    fs::write(&complete, "{\"a\":1}\n{\"b\":2}").unwrap();
    assert_eq!(collect_lines(&complete, 1_024, 1 << 20).0.len(), 2);

    let partial = tmp.path().join("partial.jsonl");
    fs::write(&partial, "{\"a\":1}\n{\"b\":").unwrap();
    assert_eq!(collect_lines(&partial, 1_024, 1 << 20).0.len(), 1);

    let closes_an_inner_object = tmp.path().join("inner.jsonl");
    fs::write(&closes_an_inner_object, "{\"a\":1}\n{\"b\":{\"c\":2}").unwrap();
    assert_eq!(
        collect_lines(&closes_an_inner_object, 1_024, 1 << 20)
            .0
            .len(),
        1,
        "a line the agent is still writing can end in a brace"
    );
}

#[test]
fn zstd_input_reads_every_frame_and_skippable_frames() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("multi.jsonl.zst");
    let mut bytes = zstd(b"{\"n\":1}\n{\"n\":2}\n");
    bytes.extend_from_slice(&0x184D_2A50u32.to_le_bytes());
    bytes.extend_from_slice(&5u32.to_le_bytes());
    bytes.extend_from_slice(b"SKIP!");
    bytes.extend_from_slice(&zstd(b"{\"n\":3}\n"));
    bytes.extend_from_slice(&zstd(b"{\"n\":4}"));
    fs::write(&file, &bytes).unwrap();

    let (lines, oversize, truncated) = collect_lines(&file, 1_024, 1 << 20);
    assert_eq!(
        lines,
        vec![r#"{"n":1}"#, r#"{"n":2}"#, r#"{"n":3}"#, r#"{"n":4}"#]
    );
    assert_eq!(oversize, 0);
    assert!(!truncated);

    assert_eq!(
        decode_zstd_slice(&bytes, 1 << 20).unwrap(),
        b"{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n{\"n\":4}".to_vec()
    );
}

#[test]
fn zstd_input_over_the_decoded_cap_is_reported_as_truncated() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("big.jsonl.zst");
    let line = "{\"n\":1}\n";
    let payload = line.repeat(100);
    fs::write(&file, zstd(payload.as_bytes())).unwrap();

    let cap = line.len() * 10 + 3;
    let (lines, _, truncated) = collect_lines(&file, 1_024, cap);
    assert_eq!(
        lines.len(),
        10,
        "only whole lines inside the cap are delivered"
    );
    assert!(truncated);

    let (all, _, truncated_at_exact_size) = collect_lines(&file, 1_024, payload.len());
    assert_eq!(all.len(), 100);
    assert!(!truncated_at_exact_size);

    assert!(decode_zstd_slice(&zstd(payload.as_bytes()), cap).is_none());
}

#[test]
fn corrupt_zstd_keeps_decoded_lines_and_reports_truncation() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("corrupt.jsonl.zst");
    let mut bytes = zstd(b"{\"n\":1}\n");
    bytes.extend_from_slice(b"\x28\xB5\x2F\xFD\xFF\xFF\xFF\xFF garbage");
    fs::write(&file, &bytes).unwrap();
    let (lines, _, truncated) = collect_lines(&file, 1_024, 1 << 20);
    assert_eq!(lines, vec![r#"{"n":1}"#]);
    assert!(truncated);
}

#[test]
fn malformed_timestamps_are_rejected_without_panicking() {
    let rejected = [
        "2026-12-02T10:00:00+9999999999999999:00",
        "2026-12-02T10:00:00+24:00",
        "2026-12-02T10:00:00+23:60",
        "2026-12-02T10:00:00+2:00",
        "2026-12-02T10:00:00+-1:00",
        "2026-12-02T10:00:00+0100:00",
        "2026-12-02T10:00:00+",
        "2026-12-02T10:00:00.Z",
        "2026-12-02T10:00:00 UTC",
        "2026-12-02T24:00:00Z",
        "2026-12-02T10:60:00Z",
        "2026-12-02T10:00:61Z",
        "2026-12-02T+1:00:00Z",
        "2026-13-02T10:00:00Z",
        "2026-12-32T10:00:00Z",
        "2026-00-10T10:00:00Z",
        "+026-12-02T10:00:00Z",
        "-026-12-02",
        "2026-1２-02T10:00:00Z",
        "2026-12-02X10:00:00Z",
        "2026-12-02T10:00",
        "",
        "   ",
        "not a timestamp",
        "-9223372036854775808",
        "99999999999999999999999999999999",
        "1e400",
        "NaN",
        "inf",
    ];
    for raw in rejected {
        assert_eq!(parse_timestamp_str(raw), None, "`{raw}` must be rejected");
        assert_eq!(
            parse_timestamp_ms(&serde_json::Value::String(raw.to_string())),
            None,
            "`{raw}` must be rejected"
        );
    }

    for number in ["-1", "0", "1e400", "-1e30", "1e30"] {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(number) {
            let _ = parse_timestamp_ms(&value);
        }
    }
    assert_eq!(parse_timestamp_ms(&serde_json::json!(-1)), None);
    assert_eq!(parse_timestamp_ms(&serde_json::json!(0)), None);
    assert_eq!(parse_timestamp_ms(&serde_json::json!(1e30)), None);
    assert_eq!(parse_timestamp_ms(&serde_json::json!(null)), None);
    assert_eq!(parse_timestamp_ms(&serde_json::json!({"t": 1})), None);
}

#[test]
fn well_formed_timestamps_keep_their_meaning() {
    let base = 1_796_205_600_000i64;
    assert_eq!(parse_rfc3339_ms("2026-12-02T10:00:00Z"), Some(base));
    assert_eq!(parse_rfc3339_ms("2026-12-02t10:00:00z"), Some(base));
    assert_eq!(parse_rfc3339_ms("2026-12-02 10:00:00"), Some(base));
    assert_eq!(
        parse_rfc3339_ms("2026-12-02T10:00:00.123456Z"),
        Some(base + 123)
    );
    assert_eq!(parse_rfc3339_ms("2026-12-02T10:00:00.5Z"), Some(base + 500));
    assert_eq!(parse_rfc3339_ms("2026-12-02T18:00:00+08:00"), Some(base));
    assert_eq!(parse_rfc3339_ms("2026-12-02T18:00:00+0800"), Some(base));
    assert_eq!(parse_rfc3339_ms("2026-12-02T18:00:00+08"), Some(base));
    assert_eq!(parse_rfc3339_ms("2026-12-02T04:30:00-05:30"), Some(base));
    assert_eq!(parse_rfc3339_ms("2026-12-02"), Some(base - 10 * 3_600_000));
    assert_eq!(parse_timestamp_str("1796205600"), Some(base));
    assert_eq!(parse_timestamp_str("1796205600000"), Some(base));
    assert_eq!(parse_timestamp_str("1796205600.25"), Some(base + 250));
    assert_eq!(
        parse_timestamp_ms(&serde_json::json!(1_796_205_600)),
        Some(base)
    );
    assert_eq!(
        parse_timestamp_ms(&serde_json::json!(1_796_205_600.5)),
        Some(base + 500)
    );
}

#[test]
fn day_formatting_never_overflows() {
    assert_eq!(format_day_index(0), "1970-01-01");
    assert_eq!(format_day_index(20_789), "2026-12-02");
    let _ = format_day_index(i64::MAX);
    let _ = format_day_index(i64::MIN);
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn wal_snapshot_scratch_directory_is_private_and_removed() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("state.db");
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    writer
        .execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY); INSERT INTO sessions VALUES ('s1');",
        )
        .unwrap();

    let snapshot = open_sqlite_snapshot(&path, 1 << 20).unwrap();
    let scratch = snapshot.scratch_dir().unwrap().to_path_buf();
    assert!(scratch.is_dir());
    assert!(!scratch.starts_with(tmp.path()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&scratch).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
    let rows: i64 = snapshot
        .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1);
    drop(snapshot);
    assert!(!scratch.exists());

    drop(writer);
    let immutable = open_sqlite_snapshot(&path, 0).unwrap();
    assert!(immutable.scratch_dir().is_none());
}

#[test]
fn wal_snapshot_that_cannot_be_copied_is_told_apart_from_an_unreadable_database() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("state.db");
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    writer
        .execute_batch("CREATE TABLE sessions (id TEXT PRIMARY KEY);")
        .unwrap();
    let before = names(tmp.path());

    let no_such_directory = tmp.path().join("missing");
    let refused = open_sqlite_snapshot_copying_into(&path, 1 << 20, &no_such_directory);
    assert_eq!(refused.err(), Some(SkipReason::TempCopyFailed));

    let not_a_directory = tmp.path().join("state.db");
    let refused = open_sqlite_snapshot_copying_into(&path, 1 << 20, &not_a_directory);
    assert_eq!(refused.err(), Some(SkipReason::TempCopyFailed));
    assert_eq!(names(tmp.path()), before);

    let garbage = tmp.path().join("garbage.db");
    fs::write(&garbage, b"this is not a sqlite database at all").unwrap();
    let refused = open_sqlite_snapshot_copying_into(&garbage, 1 << 20, &no_such_directory);
    assert_eq!(refused.err(), Some(SkipReason::Unreadable));

    assert!(open_sqlite_snapshot_copying_into(&path, 1 << 20, tmp.path()).is_ok());
}

#[cfg(unix)]
#[test]
fn only_stale_scratch_directories_of_this_tool_are_removed_from_the_temp_directory() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let base = TempDir::new().unwrap();
    let now = SystemTime::now();
    let two_days_ago = now - Duration::from_secs(2 * 86_400);
    let make = |name: &str, files: &[&str], mode: u32, modified: SystemTime| -> PathBuf {
        let dir = base.path().join(name);
        fs::create_dir(&dir).unwrap();
        for file in files {
            fs::write(dir.join(file), b"synthetic").unwrap();
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
        fs::File::open(&dir)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        dir
    };
    let snapshot = ["snapshot.db", "snapshot.db-wal", "snapshot.db-shm"];

    let stale = make(
        "frog-token-usage-4242-0-123456789",
        &snapshot,
        0o700,
        two_days_ago,
    );
    let stale_and_empty = make("frog-token-usage-4242-1-5", &[], 0o700, two_days_ago);
    let kept = [
        make("frog-token-usage-4242-2-123456789", &snapshot, 0o700, now),
        make(
            "frog-token-usage-4242-3-1",
            &["snapshot.db", "notes.txt"],
            0o700,
            two_days_ago,
        ),
        make("frog-token-usage-4242-4-1", &snapshot, 0o755, two_days_ago),
        make("frog-token-usage-4242-5", &snapshot, 0o700, two_days_ago),
        make(
            "frog-token-usage-4242-6-7-8",
            &snapshot,
            0o700,
            two_days_ago,
        ),
        make(
            "frog-token-usage-4242-9-12x",
            &snapshot,
            0o700,
            two_days_ago,
        ),
        make(
            "frog-token-usage-cli-test-4242-json",
            &snapshot,
            0o700,
            two_days_ago,
        ),
        make("frog-token-usage--1-2", &snapshot, 0o700, two_days_ago),
        make(
            "other-frog-token-usage-1-2-3",
            &snapshot,
            0o700,
            two_days_ago,
        ),
    ];
    let holds_a_directory = base.path().join("frog-token-usage-4242-10-1");
    fs::create_dir_all(holds_a_directory.join("snapshot.db")).unwrap();
    fs::set_permissions(&holds_a_directory, fs::Permissions::from_mode(0o700)).unwrap();
    fs::File::open(&holds_a_directory)
        .unwrap()
        .set_modified(two_days_ago)
        .unwrap();
    let plain_file = base.path().join("frog-token-usage-4242-11-1");
    fs::write(&plain_file, b"synthetic").unwrap();
    fs::File::options()
        .write(true)
        .open(&plain_file)
        .unwrap()
        .set_modified(two_days_ago)
        .unwrap();
    let link_target = make("link-target", &snapshot, 0o700, two_days_ago);
    let link = base.path().join("frog-token-usage-4242-12-1");
    symlink(&link_target, &link).unwrap();

    assert_eq!(remove_stale_scratch_dirs(base.path(), now), 2);
    assert!(!stale.exists());
    assert!(!stale_and_empty.exists());
    for dir in kept.iter().chain([&holds_a_directory, &link_target]) {
        assert!(dir.is_dir(), "{} must be left alone", dir.display());
    }
    assert!(plain_file.is_file());
    assert!(fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(names(&link_target).len(), 3);
    assert_eq!(
        names(&kept[1]),
        ["notes.txt", "snapshot.db"],
        "a directory holding anything else is not touched, not even its snapshot file"
    );

    assert_eq!(remove_stale_scratch_dirs(base.path(), now), 0);
    assert_eq!(
        remove_stale_scratch_dirs(&base.path().join("missing"), now),
        0
    );
}
