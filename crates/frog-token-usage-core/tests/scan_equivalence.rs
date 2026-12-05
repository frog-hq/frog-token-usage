#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use frog_token_usage_core::{
    scan, scan_budgeted, scan_with_cache, AgentId, BudgetedScan, ScanBudget, ScanCache, ScanOutput,
    SqliteScanStore,
};
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Instant;
use support::golden_files;
use tempfile::TempDir;

const BLESS_ENV: &str = "FROG_TOKEN_USAGE_BLESS";

fn golden_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/golden-scan.json")
}

fn encoded(out: &ScanOutput) -> String {
    let mut text = serde_json::to_string_pretty(out).unwrap();
    text.push('\n');
    text
}

fn pinned() -> &'static str {
    static PINNED: OnceLock<String> = OnceLock::new();
    PINNED.get_or_init(|| {
        if std::env::var_os(BLESS_ENV).is_some() {
            let tmp = TempDir::new().unwrap();
            let blessed = encoded(&scan(&support::golden_tree(tmp.path())).unwrap());
            let staged = golden_path().with_extension("json.blessing");
            fs::write(&staged, blessed).unwrap();
            fs::rename(&staged, golden_path()).unwrap();
        }
        fs::read_to_string(golden_path()).unwrap()
    })
}

fn assert_pinned(what: &str, out: &ScanOutput) {
    let actual = encoded(out);
    let pinned = pinned();
    let first_difference = actual
        .lines()
        .zip(pinned.lines())
        .position(|(now, then)| now != then)
        .unwrap_or_else(|| actual.lines().count().min(pinned.lines().count()));
    assert!(
        actual == pinned,
        "{what}: the scan of the fixture stores differs from tests/fixtures/golden-scan.json, first at line {}: `{}` was `{}`. If you changed a fixture or a parser on purpose, rerun the tests with {BLESS_ENV}=1 and read `git diff` of that file: every changed line has to follow from your change.",
        first_difference + 1,
        actual.lines().nth(first_difference).unwrap_or("").trim(),
        pinned.lines().nth(first_difference).unwrap_or("").trim(),
    );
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

    assert_pinned("scan with an empty cache", &out);
}

#[test]
fn every_entry_point_and_store_gives_the_pinned_output_byte_for_byte() {
    let tmp = TempDir::new().unwrap();
    let cfg = support::golden_tree(tmp.path());

    assert_pinned("scan", &scan(&cfg).unwrap());

    let mut cache = ScanCache::default();
    let budgeted = scan_budgeted(&cfg, &mut cache, ScanBudget::UNLIMITED).unwrap();
    assert_pinned("in-memory store", &budgeted.output);
    assert!(budgeted.progress.complete);
    assert_eq!(budgeted.progress.files_total, golden_files());
    assert_eq!(budgeted.progress.files_done, golden_files());
    assert_eq!(cache.len() as u64, golden_files());

    let store_dir = TempDir::new().unwrap();
    let store_path = store_dir.path().join("scan.db");
    let mut store = SqliteScanStore::open(&store_path).unwrap();
    let cold = scan_budgeted(&cfg, &mut store, ScanBudget::UNLIMITED).unwrap();
    assert_pinned("sqlite store, cold", &cold.output);
    drop(store);

    let mut store = SqliteScanStore::open(&store_path).unwrap();
    let warm = scan_budgeted(&cfg, &mut store, ScanBudget::UNLIMITED).unwrap();
    assert_eq!(warm.output.diagnostics.files_cached, golden_files());
    assert_eq!(warm.output.diagnostics.files_scanned, 0);
    assert_pinned(
        "sqlite store, warm, where only the scanned/cached split may differ",
        &counting_cached_files_as_read(warm.output),
    );

    let warm_memory = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(warm_memory.diagnostics.files_cached, golden_files());
    assert_pinned(
        "in-memory store, warm",
        &counting_cached_files_as_read(warm_memory),
    );
}

fn resume_until_complete(
    mut scan_past_deadline: impl FnMut(ScanBudget) -> BudgetedScan,
) -> ScanOutput {
    let mut calls = 0u64;
    loop {
        calls += 1;
        let step = scan_past_deadline(ScanBudget::until(Instant::now()));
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

#[test]
fn scan_resumed_one_file_per_call_newest_first_ends_at_the_pinned_output() {
    let tmp = TempDir::new().unwrap();
    let cfg = support::golden_tree(tmp.path());

    let mut memory = ScanCache::default();
    let from_memory =
        resume_until_complete(|budget| scan_budgeted(&cfg, &mut memory, budget).unwrap());
    assert_pinned(
        "in-memory store, resumed: files are read newest first and folded in discovery order",
        &counting_cached_files_as_read(from_memory),
    );

    let store_dir = TempDir::new().unwrap();
    let store_path = store_dir.path().join("scan.db");
    let from_sqlite = resume_until_complete(|budget| {
        let mut store = SqliteScanStore::open(&store_path).unwrap();
        scan_budgeted(&cfg, &mut store, budget).unwrap()
    });
    assert_pinned(
        "sqlite store, resumed",
        &counting_cached_files_as_read(from_sqlite),
    );
}
