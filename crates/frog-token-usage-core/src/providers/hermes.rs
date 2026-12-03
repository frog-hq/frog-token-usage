use crate::model::{AgentId, TokenCounts, UsageRecord};
use crate::util::{
    cost_usd_to_micros, file_mtime_ms, open_readonly_sqlite, parse_timestamp_str,
    sqlite_table_exists,
};
use std::collections::HashSet;
use std::fs::Metadata;
use std::path::Path;

pub fn is_hermes_db(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()) == Some("state.db")
}

pub fn parse_db(path: &Path, metadata: &Metadata) -> Vec<UsageRecord> {
    let fallback_ts = file_mtime_ms(metadata);
    let Some(conn) = open_readonly_sqlite(path) else {
        return Vec::new();
    };
    if !sqlite_table_exists(&conn, "sessions") {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut covered_sessions: HashSet<String> = HashSet::new();

    if sqlite_table_exists(&conn, "session_model_usage") {
        let sql = "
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
        if let Ok(mut stmt) = conn.prepare(sql) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0).unwrap_or_default(),
                    r.get::<_, String>(1).unwrap_or_default(),
                    r.get::<_, String>(2).unwrap_or_default(),
                    r.get::<_, String>(3).unwrap_or_default(),
                    r.get::<_, i64>(4).unwrap_or(0),
                    r.get::<_, i64>(5).unwrap_or(0),
                    r.get::<_, i64>(6).unwrap_or(0),
                    r.get::<_, i64>(7).unwrap_or(0),
                    r.get::<_, i64>(8).unwrap_or(0),
                    r.get::<_, f64>(9).unwrap_or(0.0),
                ))
            }) {
                for row in rows.flatten() {
                    let (sess_id, model, prov, started_at, inp, out_t, cr, cw, reas, cost) = row;
                    let tokens = TokenCounts {
                        input: u64::try_from(inp.max(0)).unwrap_or(0),
                        cache_write: u64::try_from(cw.max(0)).unwrap_or(0),
                        cache_read: u64::try_from(cr.max(0)).unwrap_or(0),
                        output: u64::try_from(out_t.max(0)).unwrap_or(0),
                        reasoning: u64::try_from(reas.max(0)).unwrap_or(0),
                    };
                    if tokens.total() == 0 {
                        continue;
                    }
                    covered_sessions.insert(sess_id.clone());
                    let ts_ms = parse_timestamp_str(&started_at).unwrap_or(fallback_ts);
                    out.push(UsageRecord {
                        agent: AgentId::Hermes,
                        session_id: sess_id.clone(),
                        dedup_key: format!("hermes:smu:{sess_id}:{model}:{prov}"),
                        codex_mirror_turn: None,
                        model,
                        timestamp_ms: ts_ms,
                        tokens,
                        reported_cost_micros: cost_usd_to_micros(cost),
                    });
                }
            }
        }
    }

    let fallback_sql = "
        SELECT
            id,
            COALESCE(model, 'unknown'),
            COALESCE(CAST(started_at AS TEXT), ''),
            COALESCE(input_tokens, 0),
            COALESCE(output_tokens, 0),
            COALESCE(cache_read_tokens, 0),
            COALESCE(cache_write_tokens, 0),
            COALESCE(reasoning_tokens, 0),
            COALESCE(NULLIF(actual_cost_usd, 0), estimated_cost_usd, 0.0)
        FROM sessions
    ";
    if let Ok(mut stmt) = conn.prepare(fallback_sql) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, String>(1).unwrap_or_default(),
                r.get::<_, String>(2).unwrap_or_default(),
                r.get::<_, i64>(3).unwrap_or(0),
                r.get::<_, i64>(4).unwrap_or(0),
                r.get::<_, i64>(5).unwrap_or(0),
                r.get::<_, i64>(6).unwrap_or(0),
                r.get::<_, i64>(7).unwrap_or(0),
                r.get::<_, f64>(8).unwrap_or(0.0),
            ))
        }) {
            for row in rows.flatten() {
                let (sess_id, model, started_at, inp, out_t, cr, cw, reas, cost) = row;
                if covered_sessions.contains(&sess_id) {
                    continue;
                }
                let tokens = TokenCounts {
                    input: u64::try_from(inp.max(0)).unwrap_or(0),
                    cache_write: u64::try_from(cw.max(0)).unwrap_or(0),
                    cache_read: u64::try_from(cr.max(0)).unwrap_or(0),
                    output: u64::try_from(out_t.max(0)).unwrap_or(0),
                    reasoning: u64::try_from(reas.max(0)).unwrap_or(0),
                };
                if tokens.total() == 0 {
                    continue;
                }
                let ts_ms = parse_timestamp_str(&started_at).unwrap_or(fallback_ts);
                out.push(UsageRecord {
                    agent: AgentId::Hermes,
                    session_id: sess_id.clone(),
                    dedup_key: format!("hermes:sess:{sess_id}"),
                    codex_mirror_turn: None,
                    model,
                    timestamp_ms: ts_ms,
                    tokens,
                    reported_cost_micros: cost_usd_to_micros(cost),
                });
            }
        }
    }

    out
}
