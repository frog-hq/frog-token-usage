#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use frog_token_usage_core::{
    scan, scan_budgeted, scan_with_cache, AgentId, ScanBudget, ScanCache, ScanOutput, ScanStore,
    SqliteScanStore,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;
use support::golden_files;
use tempfile::TempDir;

const BLESS_ENV: &str = "FROG_TOKEN_USAGE_BLESS";

fn golden_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/golden-scan.json")
}

fn pinned() -> String {
    fs::read_to_string(golden_path()).unwrap()
}

fn encoded(out: &ScanOutput) -> String {
    let mut text = serde_json::to_string_pretty(out).unwrap();
    text.push('\n');
    text
}

fn counting_cached_files_as_read(mut out: ScanOutput) -> ScanOutput {
    let diagnostics = &mut out.diagnostics;
    diagnostics.files_scanned += diagnostics.files_cached;
    diagnostics.files_cached = 0;
    for agent in &mut diagnostics.agents {
        agent.files_scanned += agent.files_cached;
        agent.files_cached = 0;
    }
    out
}

#[test]
fn cold_scan_of_the_golden_tree_matches_the_pinned_output() {
    let tmp = TempDir::new().unwrap();
    let cfg = support::golden_tree(tmp.path());
    let out = scan_with_cache(&cfg, &mut ScanCache::default()).unwrap();

    let agents: Vec<AgentId> = out.diagnostics.agents.iter().map(|a| a.agent).collect();
    assert_eq!(agents, AgentId::ALL);

    let actual = encoded(&out);
    if std::env::var_os(BLESS_ENV).is_some() {
        fs::write(golden_path(), &actual).unwrap();
    }
    assert!(
        actual == pinned(),
        "the scan of the fixture stores differs from tests/fixtures/golden-scan.json. If you changed a fixture or a parser on purpose, rerun with {BLESS_ENV}=1 and read `git diff` of that file: every changed line has to follow from your change.\n{actual}"
    );
}

#[test]
fn every_entry_point_and_store_gives_the_pinned_output_byte_for_byte() {
    let tmp = TempDir::new().unwrap();
    let cfg = support::golden_tree(tmp.path());
    let pinned = pinned();

    assert!(encoded(&scan(&cfg).unwrap()) == pinned, "scan");

    let mut cache = ScanCache::default();
    let budgeted = scan_budgeted(&cfg, &mut cache, ScanBudget::UNLIMITED).unwrap();
    assert!(encoded(&budgeted.output) == pinned, "in-memory store");
    assert!(budgeted.progress.complete);
    assert_eq!(budgeted.progress.files_total, golden_files());
    assert_eq!(budgeted.progress.files_done, golden_files());
    assert_eq!(cache.entries.len() as u64, golden_files());

    let store_dir = TempDir::new().unwrap();
    let store_path = store_dir.path().join("scan.db");
    let mut store = SqliteScanStore::open(&store_path).unwrap();
    let cold = scan_budgeted(&cfg, &mut store, ScanBudget::UNLIMITED).unwrap();
    assert!(encoded(&cold.output) == pinned, "sqlite store, cold");
    drop(store);

    let mut store = SqliteScanStore::open(&store_path).unwrap();
    let warm = scan_budgeted(&cfg, &mut store, ScanBudget::UNLIMITED).unwrap();
    assert_eq!(warm.output.diagnostics.files_cached, golden_files());
    assert_eq!(warm.output.diagnostics.files_scanned, 0);
    assert!(
        encoded(&counting_cached_files_as_read(warm.output)) == pinned,
        "sqlite store, warm: only the scanned/cached split may differ"
    );

    let warm_memory = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(warm_memory.diagnostics.files_cached, golden_files());
    assert!(encoded(&counting_cached_files_as_read(warm_memory)) == pinned);
}

fn resume_until_complete(
    cfg: &frog_token_usage_core::ScanConfig,
    mut open_store: impl FnMut() -> Box<dyn ScanStore>,
) -> ScanOutput {
    let mut calls = 0u64;
    loop {
        calls += 1;
        let mut store = open_store();
        let past_deadline = ScanBudget {
            parse_deadline: Some(Instant::now()),
        };
        let step = scan_budgeted(cfg, store.as_mut(), past_deadline).unwrap();
        assert_eq!(step.progress.files_total, golden_files());
        assert_eq!(
            step.progress.files_done, calls,
            "one more file is read on each call past the deadline"
        );
        assert_eq!(step.output.diagnostics.files_scanned, 1);
        assert_eq!(step.output.diagnostics.files_cached, calls - 1);
        if step.progress.complete {
            assert_eq!(calls, golden_files());
            return step.output;
        }
        assert_eq!(step.output.genesis_fingerprint, None);
    }
}

fn shared(cache: &std::rc::Rc<std::cell::RefCell<ScanCache>>) -> Box<dyn ScanStore> {
    struct Shared(std::rc::Rc<std::cell::RefCell<ScanCache>>);
    impl ScanStore for Shared {
        fn lookup(
            &mut self,
            key: frog_token_usage_core::FileCacheKey,
            size: u64,
            mtime_ns: i128,
        ) -> Option<frog_token_usage_core::CachedFileEntry> {
            ScanStore::lookup(&mut *self.0.borrow_mut(), key, size, mtime_ns)
        }
        fn store(
            &mut self,
            key: frog_token_usage_core::FileCacheKey,
            entry: &frog_token_usage_core::CachedFileEntry,
        ) {
            ScanStore::store(&mut *self.0.borrow_mut(), key, entry);
        }
        fn finish(&mut self, complete: bool, live: &[frog_token_usage_core::FileCacheKey]) {
            ScanStore::finish(&mut *self.0.borrow_mut(), complete, live);
        }
    }
    Box::new(Shared(cache.clone()))
}

fn open_sqlite(path: &Path) -> Box<dyn ScanStore> {
    Box::new(SqliteScanStore::open(path).unwrap())
}

#[test]
fn scan_resumed_one_file_per_call_newest_first_ends_at_the_pinned_output() {
    let tmp = TempDir::new().unwrap();
    let cfg = support::golden_tree(tmp.path());
    let pinned = pinned();

    let memory = std::rc::Rc::new(std::cell::RefCell::new(ScanCache::default()));
    let from_memory = resume_until_complete(&cfg, || shared(&memory));
    assert!(
        encoded(&counting_cached_files_as_read(from_memory)) == pinned,
        "files are read newest first and folded in discovery order"
    );

    let store_dir = TempDir::new().unwrap();
    let store_path = store_dir.path().join("scan.db");
    let from_sqlite = resume_until_complete(&cfg, || open_sqlite(&store_path));
    assert!(encoded(&counting_cached_files_as_read(from_sqlite)) == pinned);
}
