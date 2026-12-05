use frog_token_usage_core::{
    format_day_index, scan_budgeted, AgentId, BudgetedScan, LedgerProjection, NoStore,
    ProjectionOptions, ScanBudget, ScanConfig, ScanDiagnostics, ScanProgress, ScanStoreOpenError,
    SkipReason, SqliteScanStore,
};
use serde::Serialize;
use std::env;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const USAGE_TEXT: &str = "Usage: frog-token-usage [--days <1-3650|all>] [--by <agent|model|day>] [--agent <id>] [--root <agent>=<dir>]... [--tz-offset <minutes>] [--cache <file>] [--budget-ms <n>] [--json]
  --root <agent>=<dir>  also read the store <agent> keeps under <dir>, a second home of it: what its override
                        variable would be set to (codex=/w/.codex reads /w/.codex/sessions and archived_sessions).
                        A directory without the agent's default locations is read as a store itself. May be repeated";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupBy {
    Agent,
    Model,
    Day,
}

#[derive(Serialize)]
struct JsonReport {
    schema_version: u32,
    pricing_snapshot_date: String,
    ledger: LedgerProjection,
    diagnostics: ScanDiagnostics,
    progress: ScanProgress,
    hourly_rows: usize,
}

fn run_scan(
    cfg: &ScanConfig,
    cache_path: Option<&Path>,
    budget_ms: Option<u64>,
) -> Result<BudgetedScan, String> {
    let Some(path) = cache_path else {
        return scan_budgeted(cfg, &mut NoStore, ScanBudget::UNLIMITED).map_err(|e| e.to_string());
    };
    let budget = match budget_ms {
        Some(ms) if ms > 0 => ScanBudget::parse_for(Duration::from_millis(ms)),
        _ => ScanBudget::UNLIMITED,
    };
    let mut store = SqliteScanStore::try_open(path).map_err(|error| match error {
        ScanStoreOpenError::NotAScanCache => format!(
            "`{}` is not a frog-token-usage scan cache and was left unchanged; give --cache a file of its own",
            path.display()
        ),
        _ => format!("cannot open the scan cache `{}`", path.display()),
    })?;
    scan_budgeted(cfg, &mut store, budget).map_err(|e| e.to_string())
}

fn parse_agent(raw: &str) -> Result<AgentId, String> {
    AgentId::parse_slug(raw).ok_or_else(|| {
        let known: Vec<&str> = AgentId::ALL.iter().map(|agent| agent.slug()).collect();
        format!(
            "unknown agent `{raw}` (expected one of {})",
            known.join(", ")
        )
    })
}

fn parse_root(raw: &str) -> Result<(AgentId, PathBuf), String> {
    let (agent, dir) = raw
        .split_once('=')
        .filter(|(_, dir)| !dir.is_empty())
        .ok_or_else(|| format!("invalid --root `{raw}` (expected <agent>=<dir>)"))?;
    let agent = parse_agent(agent)?;
    let dir = PathBuf::from(dir);
    if !dir.exists() {
        return Err(format!("--root: `{}` does not exist", dir.display()));
    }
    Ok((agent, dir))
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            let _ = writeln!(io::stderr(), "frog-token-usage: {msg}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<(), String> {
    let mut window_days: Option<u32> = Some(30);
    let mut group_by = GroupBy::Agent;
    let mut agent_filter: Option<AgentId> = None;
    let mut tz_offset_minutes: i32 = 0;
    let mut json_out = false;
    let mut cache_path: Option<PathBuf> = None;
    let mut budget_ms: Option<u64> = None;
    let mut added_roots: Vec<(AgentId, PathBuf)> = Vec::new();

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                let _ = writeln!(io::stdout(), "{USAGE_TEXT}");
                return Ok(());
            }
            "--json" => json_out = true,
            "--days" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--days requires a value".to_string())?;
                if val == "all" {
                    window_days = None;
                } else {
                    let parsed = val
                        .parse::<u32>()
                        .map_err(|_| format!("invalid --days value `{val}`"))?;
                    if parsed == 0 || parsed > 3650 {
                        return Err("--days must be between 1 and 3650 or `all`".to_string());
                    }
                    window_days = Some(parsed);
                }
            }
            "--by" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--by requires a value".to_string())?;
                group_by = match val.as_str() {
                    "agent" => GroupBy::Agent,
                    "model" => GroupBy::Model,
                    "day" => GroupBy::Day,
                    _ => {
                        return Err(format!(
                            "invalid --by value `{val}` (expected agent|model|day)"
                        ))
                    }
                };
            }
            "--agent" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--agent requires an id".to_string())?;
                agent_filter = Some(parse_agent(&val)?);
            }
            "--root" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--root requires <agent>=<dir>".to_string())?;
                added_roots.push(parse_root(&val)?);
            }
            "--tz-offset" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--tz-offset requires minutes".to_string())?;
                tz_offset_minutes = val
                    .parse::<i32>()
                    .map_err(|_| format!("invalid --tz-offset `{val}`"))?;
                if !(-840..=840).contains(&tz_offset_minutes) {
                    return Err("--tz-offset must be within -840..=840".to_string());
                }
            }
            "--cache" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--cache requires a file path".to_string())?;
                cache_path = Some(PathBuf::from(val));
            }
            "--budget-ms" => {
                let val = args
                    .next()
                    .ok_or_else(|| "--budget-ms requires milliseconds".to_string())?;
                budget_ms = Some(
                    val.parse::<u64>()
                        .map_err(|_| format!("invalid --budget-ms `{val}`"))?,
                );
            }
            other => return Err(format!("unknown flag `{other}`\n{USAGE_TEXT}")),
        }
    }

    let mut cfg = ScanConfig::from_environment();
    for (agent, dir) in added_roots {
        cfg.add_home(agent, dir);
    }
    if let Some(a) = agent_filter {
        cfg.enabled_agents = Some(vec![a]);
    }
    if budget_ms.is_some_and(|ms| ms > 0) && cache_path.is_none() {
        return Err(
            "--budget-ms needs --cache: without a cache the next run starts over".to_string(),
        );
    }
    let BudgetedScan {
        output, progress, ..
    } = run_scan(&cfg, cache_path.as_deref(), budget_ms)?;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0));

    let ledger = LedgerProjection::from_rollups(
        &output.hourly,
        ProjectionOptions::new(now_ms)
            .with_tz_offset_minutes(tz_offset_minutes)
            .with_window_days(window_days)
            .with_agent_filter(agent_filter),
    );

    let mut stdout = io::stdout().lock();
    if json_out {
        let report = JsonReport {
            schema_version: output.schema_version,
            pricing_snapshot_date: output.pricing_snapshot_date,
            ledger,
            diagnostics: output.diagnostics,
            progress,
            hourly_rows: output.hourly.len(),
        };
        let encoded = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        writeln!(stdout, "{encoded}").map_err(|e| e.to_string())?;
        return Ok(());
    }

    let color = io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none();
    let mut rendered = render_human(&ledger, window_days, group_by, color);
    if let Some(line) = incomplete_summary(&progress) {
        rendered.push_str(&format!("  {line}\n\n"));
    }
    if let Some(line) = skipped_summary(&output.diagnostics) {
        let (dim, reset) = if color {
            ("\x1b[2m", "\x1b[0m")
        } else {
            ("", "")
        };
        rendered.push_str(&format!("  {dim}{line}{reset}\n\n"));
    }
    if let Some(line) = agent_reported_summary(&output.diagnostics) {
        let (dim, reset) = if color {
            ("\x1b[2m", "\x1b[0m")
        } else {
            ("", "")
        };
        rendered.push_str(&format!("  {dim}{line}{reset}\n\n"));
    }
    stdout
        .write_all(rendered.as_bytes())
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn render_human(
    ledger: &LedgerProjection,
    window_days: Option<u32>,
    group_by: GroupBy,
    color: bool,
) -> String {
    let mut s = String::new();
    let range_label = match window_days {
        Some(d) => format!("Last {d}d"),
        None => "All time".to_string(),
    };

    let green = if color { "\x1b[38;2;161;211;29m" } else { "" };
    let dim = if color { "\x1b[2m" } else { "" };
    let bold = if color { "\x1b[1m" } else { "" };
    let reset = if color { "\x1b[0m" } else { "" };

    s.push_str(&format!(
        "\n  {bold}Token Usage{reset} {dim}· {range_label}{reset}\n\n"
    ));
    s.push_str(&format!(
        "  {dim}API Value{reset}     {green}{bold}{:<16}{reset}  {dim}Total Tokens{reset}   {bold}{}{reset}\n",
        fmt_usd(ledger.summary.api_value_micros),
        fmt_tokens(ledger.summary.tokens.total()),
    ));
    s.push_str(&format!(
        "  {dim}Active Days{reset}   {:<16}  {dim}Cache Hit{reset}      {}\n\n",
        format!(
            "{}/{}d",
            ledger.summary.active_days, ledger.summary.window_days
        ),
        fmt_bps(ledger.summary.cache_hit_bps),
    ));

    if !ledger.daily.is_empty() {
        let spark: String = ledger
            .daily
            .iter()
            .rev()
            .take(30)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|d| match d.intensity {
                0 => '·',
                1 => '▂',
                2 => '▄',
                3 => '▆',
                _ => '█',
            })
            .collect();
        s.push_str(&format!("  {dim}Rhythm{reset}  {green}{spark}{reset}\n\n"));
    }

    match group_by {
        GroupBy::Agent => {
            s.push_str(&format!(
                "  {dim}{:<18} {:>10} {:>9} {:>12}  Share{reset}\n",
                "Agent", "Tokens", "Cache", "API Value"
            ));
            let shares: Vec<u32> = ledger.agents.iter().map(|a| a.share_bps).collect();
            for (a, share_tenths) in ledger.agents.iter().zip(share_tenths(&shares)) {
                let bar = bar_cells(a.share_bps, 14);
                let val_str =
                    fmt_value_or_unpriced(a.api_value_micros, a.unpriced_tokens, a.tokens.total());
                s.push_str(&format!(
                    "  {:<18} {:>10} {:>9} {:>12}  {green}{}{reset} {:>5}\n",
                    a.title,
                    fmt_tokens(a.tokens.total()),
                    fmt_bps(a.cache_hit_bps),
                    val_str,
                    bar,
                    fmt_tenths(share_tenths),
                ));
            }
        }
        GroupBy::Model => {
            s.push_str(&format!(
                "  {dim}{:<26} {:>10} {:>10} {:>10} {:>12}{reset}\n",
                "Model", "Input", "Cache R", "Output", "API Value"
            ));
            for m in &ledger.models {
                let val_str =
                    fmt_value_or_unpriced(m.api_value_micros, m.unpriced_tokens, m.tokens.total());
                s.push_str(&format!(
                    "  {:<26} {:>10} {:>10} {:>10} {:>12}\n",
                    truncate(&m.model, 26),
                    fmt_tokens(m.tokens.input),
                    fmt_tokens(m.tokens.cache_read),
                    fmt_tokens(m.tokens.billed_output_total()),
                    val_str,
                ));
            }
        }
        GroupBy::Day => {
            s.push_str(&format!(
                "  {dim}{:<12} {:>10} {:>10} {:>12}{reset}\n",
                "Date", "Turns", "Tokens", "API Value"
            ));
            for d in ledger.daily.iter().filter(|d| d.tokens.total() > 0) {
                s.push_str(&format!(
                    "  {:<12} {:>10} {:>10} {:>12}\n",
                    d.date,
                    d.turn_count,
                    fmt_tokens(d.tokens.total()),
                    fmt_usd(d.api_value_micros),
                ));
            }
        }
    }
    s.push('\n');
    s
}

fn skip_label(reason: SkipReason) -> &'static str {
    match reason {
        SkipReason::FileTooLarge => "files over the size limit",
        SkipReason::OverFileCap => "files over the per-agent file cap",
        SkipReason::Unreadable => "unreadable files",
        SkipReason::SymlinkNotFollowed => "symlinks not followed",
        SkipReason::SymlinkRootUnresolved => "unresolved symlinked roots",
        SkipReason::SqliteBusy => "databases busy with pending writes",
        SkipReason::TempCopyFailed => "databases whose temporary copy could not be written",
        SkipReason::OversizeLine => "oversize lines",
        SkipReason::TruncatedZstd => "truncated zstd streams",
        SkipReason::UntimestampedEvent => "events without a timestamp",
        SkipReason::ImplausibleTokenCount => "events with implausible token counts",
        SkipReason::InvalidJson => "lines or rows that are not valid JSON",
        SkipReason::InvalidUtf8 => "lines that are not valid UTF-8",
        SkipReason::PreEpochTimestamp => "events dated 1970 or earlier",
        SkipReason::FutureTimestamp => "events dated more than 48 hours ahead",
        _ => reason.slug(),
    }
}

fn incomplete_summary(progress: &ScanProgress) -> Option<String> {
    let from_hour = progress.sealed_from_hour?;
    let day = format_day_index(from_hour.div_euclid(24));
    Some(format!(
        "Scan incomplete — {} of {} files read; only usage from {day} {:02}:00 UTC on is shown. Run again to continue.",
        progress.files_done,
        progress.files_total,
        from_hour.rem_euclid(24),
    ))
}

fn agent_reported_summary(diagnostics: &ScanDiagnostics) -> Option<String> {
    if diagnostics.agent_reported_value_micros == 0 {
        return None;
    }
    let agents: Vec<&str> = diagnostics
        .agents
        .iter()
        .filter(|agent| agent.agent_reported_value_micros > 0)
        .map(|agent| agent.agent.slug())
        .collect();
    Some(format!(
        "Agent-recorded cost for models without a table rate, all time — {} ({})",
        fmt_usd(diagnostics.agent_reported_value_micros),
        agents.join(", ")
    ))
}

fn skipped_summary(diagnostics: &ScanDiagnostics) -> Option<String> {
    let parts: Vec<String> = diagnostics
        .skipped
        .nonzero()
        .map(|(reason, count)| {
            let agents: Vec<&str> = diagnostics
                .agents
                .iter()
                .filter(|agent| agent.skipped.get(reason) > 0)
                .map(|agent| agent.agent.slug())
                .collect();
            format!("{}: {count} ({})", skip_label(reason), agents.join(", "))
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(format!("Skipped — {}", parts.join("; ")))
    }
}

fn fmt_value_or_unpriced(micros: u64, unpriced_tokens: u64, total_tokens: u64) -> String {
    if micros == 0 && unpriced_tokens > 0 && unpriced_tokens == total_tokens {
        "—".to_string()
    } else {
        fmt_usd(micros)
    }
}

fn fmt_usd(micros: u64) -> String {
    let cents = micros.saturating_add(5_000) / 10_000;
    let dollars = cents / 100;
    let rem = cents % 100;
    format!("${dollars}.{rem:02}")
}

fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", (n as f64) / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.1}M", (n as f64) / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", (n as f64) / 1_000.0)
    } else {
        n.to_string()
    }
}

fn fmt_tenths(tenths: u32) -> String {
    format!("{}.{}%", tenths / 10, tenths % 10)
}

fn fmt_bps(bps: u32) -> String {
    fmt_tenths(bps.saturating_add(5) / 10)
}

fn share_tenths(shares_bps: &[u32]) -> Vec<u32> {
    let total_bps: u32 = shares_bps.iter().sum();
    let mut tenths: Vec<u32> = shares_bps.iter().map(|bps| bps / 10).collect();
    let missing = (total_bps.saturating_add(5) / 10).saturating_sub(tenths.iter().sum());
    let mut largest_remainder_first: Vec<usize> = (0..shares_bps.len()).collect();
    largest_remainder_first.sort_by_key(|&row| (std::cmp::Reverse(shares_bps[row] % 10), row));
    for &row in largest_remainder_first.iter().take(missing as usize) {
        tenths[row] += 1;
    }
    tenths
}

fn bar_cells(share_bps: u32, width: usize) -> String {
    let filled = ((usize::try_from(share_bps).unwrap_or(0) * width) + 5_000) / 10_000;
    let filled = filled.min(width);
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentages_are_rounded_to_one_decimal() {
        for (bps, shown) in [
            (0, "0.0%"),
            (4, "0.0%"),
            (5, "0.1%"),
            (3_333, "33.3%"),
            (3_334, "33.3%"),
            (6_666, "66.7%"),
            (8_925, "89.3%"),
            (9_994, "99.9%"),
            (9_995, "100.0%"),
            (10_000, "100.0%"),
        ] {
            assert_eq!(fmt_bps(bps), shown, "{bps} basis points");
        }
    }

    #[test]
    fn shares_shown_with_one_decimal_add_up_to_the_whole() {
        for (shares_bps, shown) in [
            (vec![5_155, 4_845], vec![516, 484]),
            (vec![3_333, 3_333, 3_334], vec![333, 333, 334]),
            (vec![3_333, 3_333, 3_333], vec![334, 333, 333]),
            (vec![6_666, 3_334], vec![667, 333]),
            (vec![10_000], vec![1_000]),
            (vec![9_995, 3, 2], vec![1_000, 0, 0]),
            (vec![0, 0], vec![0, 0]),
            (vec![], vec![]),
        ] {
            let tenths = share_tenths(&shares_bps);
            assert_eq!(tenths, shown, "{shares_bps:?}");
            let whole = (shares_bps.iter().sum::<u32>() + 5) / 10;
            assert_eq!(tenths.iter().sum::<u32>(), whole, "{shares_bps:?}");
        }
        assert_eq!(fmt_tenths(516), "51.6%");
    }

    #[test]
    fn every_skip_reason_has_a_label_of_its_own() {
        let labels: std::collections::BTreeSet<&str> =
            SkipReason::ALL.iter().copied().map(skip_label).collect();
        assert_eq!(labels.len(), SkipReason::ALL.len());
        for &reason in SkipReason::ALL {
            assert_ne!(
                skip_label(reason),
                reason.slug(),
                "{} is printed as its slug; add its wording to skip_label",
                reason.slug()
            );
        }
    }
}
