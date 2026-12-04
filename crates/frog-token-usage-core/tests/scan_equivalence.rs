#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use frog_token_usage_core::{scan_with_cache, AgentId, ScanCache, ScanOutput};
use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;

const BLESS_ENV: &str = "FROG_TOKEN_USAGE_BLESS_GOLDEN";

fn golden_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/golden-scan.json")
}

fn encoded(out: &ScanOutput) -> String {
    let mut text = serde_json::to_string_pretty(out).unwrap();
    text.push('\n');
    text
}

#[test]
fn cold_scan_of_the_golden_tree_matches_the_pinned_output() {
    let tmp = TempDir::new().unwrap();
    let cfg = support::golden_tree(tmp.path());
    let out = scan_with_cache(&cfg, &mut ScanCache::default()).unwrap();

    let agents: Vec<AgentId> = out.diagnostics.agents.iter().map(|a| a.agent).collect();
    assert_eq!(agents, AgentId::ALL.to_vec());
    assert!(out.diagnostics.duplicates_dropped >= 6);

    let actual = encoded(&out);
    if std::env::var_os(BLESS_ENV).is_some() {
        fs::write(golden_path(), &actual).unwrap();
    }
    let pinned = fs::read_to_string(golden_path()).unwrap();
    assert!(
        actual == pinned,
        "scan output differs from tests/fixtures/golden-scan.json; if the change is intended rerun with {BLESS_ENV}=1 and review the diff\n{actual}"
    );
}
