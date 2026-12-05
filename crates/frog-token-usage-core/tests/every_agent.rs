#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use frog_token_usage_core::{
    scan, scan_with_cache, AgentId, LedgerProjection, ProjectionOptions, ScanCache, ScanConfig,
    ScanOutput,
};
use std::path::Path;
use support::fixtures::{self, Planted};
use support::{
    agent_hours, agent_skips, agent_tokens, copy_tree, golden_files, golden_tree, settle,
    tree_state,
};
use tempfile::TempDir;

#[test]
fn every_agent_in_the_registry_has_one_fixture() {
    let agents: Vec<AgentId> = fixtures::all().iter().map(|f| f.agent).collect();
    assert_eq!(agents, AgentId::ALL);
}

#[test]
fn fixture_stores_scan_to_the_totals_stated_next_to_their_builders() {
    let tmp = TempDir::new().unwrap();
    let out = scan(&golden_tree(tmp.path())).unwrap();
    let mut events = 0u64;
    let mut duplicates = 0u64;
    for fixture in fixtures::all() {
        let slug = fixture.agent.slug();
        let read = out
            .diagnostics
            .agents
            .iter()
            .find(|a| a.agent == fixture.agent);
        assert!(read.is_some(), "{slug}: its store was not scanned");
        let read = read.unwrap();
        assert_eq!(read.files_scanned, fixture.expected.files, "{slug}: files");
        assert!(read.skipped.is_empty(), "{slug}: {:?}", read.skipped);
        let counted: u64 = out
            .hourly
            .iter()
            .filter(|row| row.agent == fixture.agent)
            .map(|row| u64::from(row.turn_count))
            .sum();
        assert_eq!(counted, fixture.expected.events, "{slug}: events");
        assert_eq!(
            agent_tokens(&out, fixture.agent),
            fixture.expected.tokens,
            "{slug}: tokens"
        );
        events += fixture.expected.events;
        duplicates += fixture.expected.duplicates;
    }
    assert_eq!(out.diagnostics.events_counted, events);
    assert_eq!(out.diagnostics.files_scanned, golden_files());
    assert_eq!(
        out.diagnostics.duplicates_dropped, duplicates,
        "the `duplicates` of the fixtures do not add up to what the scan dropped"
    );
}

#[test]
fn store_found_again_under_a_second_root_is_counted_once() {
    for fixture in fixtures::all() {
        let slug = fixture.agent.slug();
        let tmp = TempDir::new().unwrap();
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        let mut cfg = ScanConfig::empty();
        (fixture.store)(&first, &mut cfg);
        let once = scan(&cfg).unwrap();
        assert!(agent_tokens(&once, fixture.agent) > 0, "{slug}");

        copy_tree(&first, &second);
        let mut both = cfg.clone();
        for &agent in AgentId::ALL {
            for root in cfg.roots(agent) {
                both.add_root(agent, second.join(root.strip_prefix(&first).unwrap()));
            }
        }
        let twice = scan(&both).unwrap();
        assert_eq!(
            twice.hourly, once.hourly,
            "{slug}: a copy of the store under another directory changed the rows; a dedup key must not depend on where a file is"
        );
        assert_eq!(
            twice.genesis_fingerprint, once.genesis_fingerprint,
            "{slug}"
        );
        assert!(
            twice.diagnostics.duplicates_dropped > once.diagnostics.duplicates_dropped,
            "{slug}"
        );
    }
}

#[test]
fn scanning_leaves_every_store_as_it_was() {
    let tmp = TempDir::new().unwrap();
    let cfg = golden_tree(tmp.path());
    let before = tree_state(tmp.path());
    assert!(before.len() as u64 >= golden_files());

    scan(&cfg).unwrap();
    let mut cache = ScanCache::default();
    scan_with_cache(&cfg, &mut cache).unwrap();
    scan_with_cache(&cfg, &mut cache).unwrap();
    assert!(
        tree_state(tmp.path()) == before,
        "a scan wrote, created, removed or touched a file under an agent's directory"
    );
}

fn planted_prose() -> String {
    "PLANTED-PROMPT refactor /home/alice/secret-proj/src/billing.rs then export token=hunter2 sk-ant-api03-PLANTEDKEY alice@example.com".to_string()
}

const PLANTED_MARKERS: [&str; 7] = [
    "planted",
    "hunter2",
    "alice",
    "secret-proj",
    "sk-ant",
    "example.com",
    "billing.rs",
];

fn assert_nothing_planted(label: &str, output: &str) {
    let lower = output.to_lowercase();
    for marker in PLANTED_MARKERS {
        assert!(
            !lower.contains(marker),
            "`{marker}` reached {label}: {output}"
        );
    }
}

struct PlantedScan {
    cached_records: Vec<serde_json::Value>,
    out: ScanOutput,
}

fn scan_planted_stores(root: &Path, planted: &Planted) -> PlantedScan {
    let mut cfg = ScanConfig::empty();
    let mut written = Vec::new();
    for fixture in fixtures::all() {
        written.push((fixture.agent, (fixture.planted)(root, planted, &mut cfg)));
    }
    settle(root);

    let mut cache = ScanCache::default();
    let out = scan_with_cache(&cfg, &mut cache).unwrap();
    let cache_json = serde_json::to_value(&cache).unwrap();
    let cached_records: Vec<serde_json::Value> = cache_json["entries"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|entry| entry["records"].as_array().unwrap().clone())
        .collect();
    for (agent, events) in written {
        let cached = cached_records
            .iter()
            .filter(|record| record["agent"] == agent.slug())
            .count() as u64;
        assert!(events > 0, "{}: the planted store is empty", agent.slug());
        assert_eq!(
            cached,
            events,
            "{}: events read from its planted store",
            agent.slug()
        );
    }

    let ledger =
        LedgerProjection::from_rollups(&out.hourly, ProjectionOptions::new(1_796_256_000_000));
    assert!(ledger.summary.tokens.total() > 0);

    assert_nothing_planted("scan cache", &cache_json.to_string());
    assert_nothing_planted("scan cache (debug)", &format!("{cache:?}"));
    assert_nothing_planted("rollups", &serde_json::to_string(&out).unwrap());
    assert_nothing_planted("rollups (debug)", &format!("{out:?}"));
    assert_nothing_planted("report", &serde_json::to_string(&ledger).unwrap());
    PlantedScan {
        cached_records,
        out,
    }
}

fn assert_every_model_is_unknown(out: &ScanOutput) {
    assert!(
        out.hourly.iter().all(|row| row.model == "unknown"),
        "text that is not a model id became a model: {:?}",
        out.hourly
    );
}

#[test]
fn planted_prompt_text_never_reaches_any_output() {
    let tmp = TempDir::new().unwrap();
    let scanned = scan_planted_stores(
        tmp.path(),
        &Planted {
            model: planted_prose(),
            id_seed: planted_prose(),
            text: planted_prose(),
            name: "PLANTED-alice-secret-proj",
        },
    );
    assert_every_model_is_unknown(&scanned.out);
}

#[test]
fn planted_paths_and_secrets_never_reach_any_output() {
    let tmp = TempDir::new().unwrap();
    let scanned = scan_planted_stores(
        tmp.path(),
        &Planted {
            model: "/home/alice/secret-proj".to_string(),
            id_seed: "sk-ant-api03-PLANTEDKEY-hunter2".to_string(),
            text: planted_prose(),
            name: "PLANTED-hunter2",
        },
    );
    assert_every_model_is_unknown(&scanned.out);
}

#[test]
fn identifiers_leave_the_parsers_as_digests_that_do_not_depend_on_where_the_store_is() {
    type Ids = (
        String,
        String,
        String,
        Option<(String, String)>,
        Option<String>,
    );
    let observe = |root: &Path| -> (Vec<Ids>, Option<String>) {
        let planted = Planted {
            model: "claude-sonnet-4-6".to_string(),
            id_seed: "session-A".to_string(),
            text: planted_prose(),
            name: "store",
        };
        let scanned = scan_planted_stores(root, &planted);
        let text = |value: &serde_json::Value| value.as_str().unwrap().to_string();
        let mut ids: Vec<Ids> = scanned
            .cached_records
            .iter()
            .map(|record| {
                let mirror = record["codex_mirror_turn"]
                    .as_array()
                    .map(|pair| (text(&pair[0]), text(&pair[1])));
                (
                    text(&record["agent"]),
                    text(&record["session_id"]),
                    text(&record["dedup_key"]),
                    mirror,
                    record["restamped_copies"]["forked_from"]
                        .as_str()
                        .map(str::to_string),
                )
            })
            .collect();
        ids.sort();
        (ids, scanned.out.genesis_fingerprint)
    };
    let first_home = TempDir::new().unwrap();
    let second_home = TempDir::new().unwrap();
    let (ids, fingerprint) = observe(first_home.path());
    assert_eq!(
        (ids.clone(), fingerprint.clone()),
        observe(&second_home.path().join("moved/elsewhere")),
        "the same history under another path gives the same identifiers"
    );
    assert!(fingerprint.is_some());
    assert!(ids.len() >= AgentId::ALL.len());

    let is_digest = |id: &str| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit());
    let mut mirrored = 0;
    let mut forked = 0;
    for (_, session_id, dedup_key, mirror, forked_from) in &ids {
        assert!(is_digest(session_id) && is_digest(dedup_key));
        if let Some((thread, turn)) = mirror {
            assert!(is_digest(thread) && is_digest(turn));
            mirrored += 1;
        }
        if let Some(parent) = forked_from {
            assert!(is_digest(parent));
            forked += 1;
        }
    }
    assert!(
        mirrored >= 2,
        "Codex turns and their OpenClaw mirror carry digests too"
    );
    assert!(
        forked >= 1,
        "and so does the session a Codex rollout was forked from"
    );
}

#[test]
fn every_parser_counts_the_usage_records_it_cannot_decode() {
    let mut built = 0;
    for fixture in fixtures::all() {
        let Some(build) = fixture.undecodable else {
            continue;
        };
        built += 1;
        let slug = fixture.agent.slug();
        let tmp = TempDir::new().unwrap();
        let mut cfg = ScanConfig::empty();
        let expected = build(tmp.path(), &mut cfg);
        let out = scan(&cfg).unwrap();
        assert!(out.hourly.is_empty(), "{slug}: {:?}", out.hourly);
        let skipped = agent_skips(&out, fixture.agent);
        assert_eq!(skipped.invalid_json, expected.invalid_json, "{slug}");
        assert_eq!(skipped.invalid_utf8, expected.invalid_utf8, "{slug}");
        assert_eq!(
            skipped.total(),
            expected.invalid_json + expected.invalid_utf8,
            "{slug}: a line that is not usage is not a skip"
        );
        assert_eq!(out.diagnostics.skipped, skipped, "{slug}");
        assert_eq!(out.diagnostics.files_skipped, 0, "{slug}");
    }
    assert!(built > 0);
}

#[test]
fn events_without_any_timestamp_in_their_store_are_dropped_and_counted() {
    let mut built = 0;
    for fixture in fixtures::all() {
        let Some(build) = fixture.untimestamped else {
            continue;
        };
        built += 1;
        let slug = fixture.agent.slug();
        let tmp = TempDir::new().unwrap();
        let mut cfg = ScanConfig::empty();
        build(tmp.path(), false, &mut cfg);
        let out = scan(&cfg).unwrap();
        assert!(out.hourly.is_empty(), "{slug}: {:?}", out.hourly);
        let skipped = agent_skips(&out, fixture.agent);
        assert_eq!(
            skipped.untimestamped_event, 1,
            "{slug} must report its dropped event"
        );
        assert_eq!(skipped.total(), 1, "{slug}");
        assert_eq!(out.diagnostics.files_skipped, 0, "{slug}");
    }
    assert!(built > 0);
}

#[test]
fn events_without_their_own_timestamp_take_the_time_given_before_them() {
    for fixture in fixtures::all() {
        let Some(build) = fixture.untimestamped else {
            continue;
        };
        let slug = fixture.agent.slug();
        let tmp = TempDir::new().unwrap();
        let mut cfg = ScanConfig::empty();
        let expected = build(tmp.path(), true, &mut cfg);
        let out = scan(&cfg).unwrap();
        assert!(
            out.diagnostics.skipped.is_empty(),
            "{slug}: {:?}",
            out.diagnostics
        );
        assert_eq!(
            agent_hours(&out, fixture.agent),
            vec![(expected.hour_utc, expected.tokens)],
            "{slug}"
        );
        assert_eq!(out.hourly.len(), 1, "{slug}");
    }
}
