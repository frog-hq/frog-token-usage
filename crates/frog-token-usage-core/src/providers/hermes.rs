use super::{AgentId, AgentSpec, Env, ParsedFile};
use crate::model::{ScanConfig, SkipReason, TokenCounts, UsageRecord};
use crate::util::{
    cost_usd_to_micros, open_sqlite_snapshot, parse_timestamp_str, sqlite_table_exists,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub(super) const SPEC: AgentSpec = AgentSpec {
    id: AgentId::Hermes,
    slug: "hermes",
    aliases: &["hermes-agent"],
    title: "Hermes Agent",
    env: &["HERMES_HOME"],
    default_roots,
    extra_roots: None,
    files: "",
    is_candidate: is_hermes_db,
    holds_whole_history: is_hermes_db,
    parse: parse_db,
};

fn default_roots(env: &Env) -> Vec<PathBuf> {
    env.dir_or_home("HERMES_HOME", ".hermes")
        .map(|home| vec![home.join("state.db")])
        .unwrap_or_default()
}

fn is_hermes_db(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()) == Some("state.db")
}

const MODEL_USAGE_SQL: &str = "
    SELECT
        smu.session_id,
        smu.model,
        COALESCE(smu.billing_provider, ''),
        COALESCE(CAST(s.started_at AS TEXT), ''),
        COALESCE(SUM(smu.input_tokens), 0),
        COALESCE(SUM(smu.output_tokens), 0),
        COALESCE(SUM(smu.cache_read_tokens), 0),
        COALESCE(SUM(smu.cache_write_tokens), 0),
        COALESCE(SUM(smu.reasoning_tokens), 0),
        COALESCE(SUM(COALESCE(NULLIF(smu.actual_cost_usd, 0), smu.estimated_cost_usd, 0)), 0.0)
    FROM session_model_usage smu
    JOIN sessions s ON s.id = smu.session_id
    WHERE smu.model IS NOT NULL AND TRIM(smu.model) != ''
    GROUP BY smu.session_id, smu.model, smu.billing_provider, s.started_at
";

const SESSION_USAGE_SQL: &str = "
    SELECT
        id,
        COALESCE(model, 'unknown'),
        '',
        COALESCE(CAST(started_at AS TEXT), ''),
        COALESCE(input_tokens, 0),
        COALESCE(output_tokens, 0),
        COALESCE(cache_read_tokens, 0),
        COALESCE(cache_write_tokens, 0),
        COALESCE(reasoning_tokens, 0),
        COALESCE(NULLIF(actual_cost_usd, 0), estimated_cost_usd, 0.0)
    FROM sessions
";

struct UsageRow {
    session_id: String,
    model: String,
    billing_provider: String,
    started_at: String,
    tokens: TokenCounts,
    cost_usd: f64,
}

fn read_usage_rows(
    conn: &rusqlite::Connection,
    sql: &str,
    parsed: &mut ParsedFile,
) -> Vec<UsageRow> {
    let Ok(mut stmt) = conn.prepare(sql) else {
        parsed.skipped.add(SkipReason::Unreadable, 1);
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok(UsageRow {
            session_id: r.get::<_, String>(0).unwrap_or_default(),
            model: r.get::<_, String>(1).unwrap_or_default(),
            billing_provider: r.get::<_, String>(2).unwrap_or_default(),
            started_at: r.get::<_, String>(3).unwrap_or_default(),
            tokens: hermes_tokens(
                r.get::<_, i64>(4).unwrap_or(0),
                r.get::<_, i64>(5).unwrap_or(0),
                r.get::<_, i64>(6).unwrap_or(0),
                r.get::<_, i64>(7).unwrap_or(0),
                r.get::<_, i64>(8).unwrap_or(0),
            ),
            cost_usd: r.get::<_, f64>(9).unwrap_or(0.0),
        })
    }) else {
        parsed.skipped.add(SkipReason::Unreadable, 1);
        return Vec::new();
    };
    let mut out = Vec::new();
    for row in rows {
        match row {
            Ok(row) => out.push(row),
            Err(_) => {
                parsed.skipped.add(SkipReason::Unreadable, 1);
                break;
            }
        }
    }
    out
}

fn push_row(parsed: &mut ParsedFile, row: UsageRow, dedup_key: String) {
    let Some(ts_ms) = parse_timestamp_str(&row.started_at) else {
        parsed.skipped.add(SkipReason::UntimestampedEvent, 1);
        return;
    };
    parsed.records.push(UsageRecord {
        agent: AgentId::Hermes,
        session_id: row.session_id,
        dedup_key,
        codex_mirror_turn: None,
        model: row.model,
        timestamp_ms: ts_ms,
        tokens: row.tokens,
        cache_write_1h: 0,
        reported_cost_micros: cost_usd_to_micros(row.cost_usd),
        restamped_copies: None,
    });
}

fn parse_db(path: &Path, config: &ScanConfig) -> ParsedFile {
    let conn = match open_sqlite_snapshot(path, config.max_file_bytes) {
        Ok(conn) => conn,
        Err(reason) => return ParsedFile::skipped_for(reason),
    };
    if !sqlite_table_exists(&conn, "sessions") {
        return ParsedFile::default();
    }

    let mut parsed = ParsedFile::default();
    let mut covered_sessions: HashSet<String> = HashSet::new();

    if sqlite_table_exists(&conn, "session_model_usage") {
        for row in read_usage_rows(&conn, MODEL_USAGE_SQL, &mut parsed) {
            if row.tokens.total() == 0 {
                continue;
            }
            covered_sessions.insert(row.session_id.clone());
            let dedup_key = format!(
                "hermes:smu:{}:{}:{}",
                row.session_id, row.model, row.billing_provider
            );
            push_row(&mut parsed, row, dedup_key);
        }
    }

    for row in read_usage_rows(&conn, SESSION_USAGE_SQL, &mut parsed) {
        if row.tokens.total() == 0 || covered_sessions.contains(&row.session_id) {
            continue;
        }
        let dedup_key = format!("hermes:sess:{}", row.session_id);
        push_row(&mut parsed, row, dedup_key);
    }

    parsed
}

fn hermes_tokens(
    input: i64,
    output_including_reasoning: i64,
    cache_read: i64,
    cache_write: i64,
    reasoning: i64,
) -> TokenCounts {
    let count = |v: i64| u64::try_from(v.max(0)).unwrap_or(0);
    let total_output = count(output_including_reasoning);
    let reasoning = count(reasoning).min(total_output);
    TokenCounts {
        input: count(input),
        cache_write: count(cache_write),
        cache_read: count(cache_read),
        output: total_output - reasoning,
        reasoning,
    }
}
