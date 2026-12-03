use frog_token_usage_core::{
    scan, AgentId, LedgerProjection, ProjectionOptions, ScanConfig, ScanDiagnostics, SkipReason,
};
use serde::Serialize;
use std::env;
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

const USAGE_TEXT: &str = "Usage: frog-token-usage [--days <7|30|365|all>] [--by <agent|model|day>] [--agent <id>] [--tz-offset <minutes>] [--json]";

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
                let id =
                    AgentId::parse_slug(&val).ok_or_else(|| format!("unknown agent `{val}`"))?;
                agent_filter = Some(id);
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
            other => return Err(format!("unknown flag `{other}`\n{USAGE_TEXT}")),
        }
    }

    let mut cfg = ScanConfig::from_environment();
    if let Some(a) = agent_filter {
        cfg.enabled_agents = Some(vec![a]);
    }
    let output = scan(&cfg).map_err(|e| e.to_string())?;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0));

    let ledger = LedgerProjection::from_rollups(
        &output.hourly,
        ProjectionOptions {
            now_ms,
            tz_offset_minutes,
            window_days,
            agent_filter,
        },
    );

    let mut stdout = io::stdout().lock();
    if json_out {
        let report = JsonReport {
            schema_version: output.schema_version,
            pricing_snapshot_date: output.pricing_snapshot_date,
            ledger,
            diagnostics: output.diagnostics,
        };
        let encoded = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        writeln!(stdout, "{encoded}").map_err(|e| e.to_string())?;
        return Ok(());
    }

    let color = io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none();
    let mut rendered = render_human(&ledger, window_days, group_by, color);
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
            for a in &ledger.agents {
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
                    fmt_bps(a.share_bps),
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
        SkipReason::OversizeLine => "oversize lines",
        SkipReason::TruncatedZstd => "truncated zstd streams",
        SkipReason::UntimestampedEvent => "events without a timestamp",
        SkipReason::ImplausibleTokenCount => "events with implausible token counts",
    }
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

fn fmt_bps(bps: u32) -> String {
    format!("{}.{}%", bps / 100, (bps % 100) / 10)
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
