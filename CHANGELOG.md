# Changelog

## Unreleased

Added; no row changes for the same files, and `COUNTING_REVISION` stays 9. Totals rise on a machine where the stores below were not read before.

- Claude Code and Codex: the location named by `CLAUDE_CONFIG_DIR` or `CODEX_HOME` is read in addition to the default one, not instead of it. Claude Code is also read from `$XDG_CONFIG_HOME/claude/projects` (`~/.config/claude/projects`).
- Claude Code, Codex, Pi and omp: the profiles kept beside the default directory in the home directory are read, `~/.claude-*/projects`, `~/.codex-*/sessions`, `~/.codex-*/archived_sessions`, `~/.pi-*/agent/sessions` and `~/.omp-*/agent/sessions`. Only a real directory is a profile, a symbolic link is not followed, and a home named with `--root` or `ScanConfig::add_home` reads that home only.

## 0.6.1 (2026-12-05)

Added; no row changes, and `COUNTING_REVISION` stays 9.

- `AgentDiagnostics::recountable_from_hour`: after a complete scan, the first hour from which the scan holds an agent's usage completely. An application that stores rows, so that usage in files an agent deleted stays, can replace the agent's rows of that hour and later with the scan's when `COUNTING_REVISION` or `SCHEMA_VERSION` changes, instead of discarding every row; rows of earlier hours cannot be recomputed completely and stay (`docs/reference.md`, "Recounting stored rows"). For an agent that writes one file per session it is the first hour that begins at or after the oldest modification time among the files that gave an event, not the agent's earliest row: a resumed or forked session copies older events into a newer file. Where the files that gave an event are stores of the whole history (Hermes `state.db`, OpenCode `opencode.db`, Kilo `kilo.db`), it is the hour of the agent's earliest row. `None` for an agent no file of which gave an event, and for every agent while a budgeted scan is incomplete.
- The serialized diagnostics, the CLI's `--json` included, have the key `recountable_from_hour` in every entry of `agents`.
- `AgentDiagnostics::new(agent)` builds an entry with every count zero. The struct is `#[non_exhaustive]`, so no struct literal outside the crate existed to break.

## 0.6.0 (2026-12-05)

Breaking for consumers of the library, and numbers change: two cross-checks against a second machine's stores found the miscounts below.

Counting fixes:

- Codex 0.144 to 0.146, forked subagents: a fork starts with its parent's running total and a zero last usage, and that total was counted again in every fork. The usage of each response is counted now, also when it is zero; the running total is used only for an event without one.
- Codex 0.142 to 0.146 and one rollout of 0.116, forks made by subagents and from the CLI: the fork holds its parent's `token_count` history again, stamped with the time the fork was written, and every copy was counted as a response of that hour, some without a model. On the second machine that was about a quarter of all Codex tokens, and one long session's history was counted seven times. A response is now one event wherever its total and its usage are the same; it counts once, in the hour and under the model of its earliest record.
- Codex 0.77: a session recorded in two files that do not name each other was counted twice. The same rule counts it once.
- Not a miscount, and kept that way: unrelated Codex sessions that begin with the same prompt report identical first responses. Each still counts, unless the two carry the same timestamp to the millisecond.
- Codex: a running total that went down without starting a new session counted the whole new total, and growth of the total that no response accounts for (after `compacted`, `turn_aborted`) counted as usage. Both count the response's own usage now.
- Codex: `cache_write_input_tokens` was counted as plain input; it is `cache_write`.
- Codex: the model was `unknown`, and unpriced, in rollouts that name it only in `thread_settings_applied` or `world_state`.
- Every JSONL store: a file above 512 MiB was skipped whole. JSONL has no size limit now; a JSON document keeps it.
- Pi and omp: `model_usage` entries (titles, recaps and other calls outside a turn) were not counted.
- OpenCode, provider `opencode-go`: a negative `tokens.output` was read as 0 with reasoning kept whole. It is taken out of reasoning, and the counts add up to `tokens.total`.
- `openrouter/auto` was reported as a model named `auto`; it keeps its prefix. `SCHEMA_VERSION` 3 is defined with this rule.
- `progress.files_total` of the CLI counted files skipped whole when run without `--cache`.

`genesis_fingerprint` of a history whose 32 earliest events include a Codex response differs from the one 0.5.0 computed. While a budgeted scan has read a Codex fork and not the session it was forked from, `sealed_from_hour` stays after the fork's last counted event, so no hour is returned with copied history in it.

Added: `COUNTING_REVISION` (9) is raised by every release that counts the same files differently; an application that stores rows discards them and scans again when it changes, as for `SCHEMA_VERSION`. A new price snapshot does not raise it and is named by `PRICING_SNAPSHOT_DATE`. `--root <agent>=<dir>` (`ScanConfig::add_home`) reads a second home of an agent: `<dir>` is what the agent's override variable would be set to, and only the default locations below it are read; a directory without them is read as a store itself. `SkipReason::TempCopyFailed` and `SkipCounts::temp_copy_failed` name a database whose temporary copy could not be written (was `unreadable`). `NoStore` is the `ScanStore` that remembers nothing.

| Before (0.5.0) | After |
| --- | --- |
| `SCHEMA_VERSION` 2, unchanged while 0.3.0 to 0.5.0 changed the `model` key | 3. It covers the row shape and the rule that makes the key `(hour_utc, agent, model)`. Rows of two versions must not be merged: discard stored rows and scan again (`docs/reference.md`) |
| `model::`, `store::`, `pricing::`, `cursor::` paths | only the 37 items the crate root re-exports are public (was 105) |
| `providers::*`, `util::*`, `model_id::*`, `fold_records`, `UsageRecord`, `FileCacheKey`, `CachedFileEntry`, `price_event`, `PricingResolution`, `PricingCatalog::resolve`, `ModelRate::micros`, `usd` and `with_cache_write_1h`, `OMITTED_RATE_CONFLICTS`, `PARSER_CACHE_SCHEMA`, `PARTIAL_SEAL_MARGIN_HOURS`, `DEFAULT_MAX_*` | private or removed |
| `util::format_day_index` | `format_day_index` at the crate root |
| `cfg.claude_roots.push(p)` and the other nine `*_roots` fields | `cfg.add_root(AgentId::Claude, p)`, `cfg.roots(agent)`, `cfg.set_roots(agent, roots)` |
| `cfg.home_dir`, `xdg_data_dir`, `xdg_config_dir` | removed; nothing read them |
| `AgentId::ALL: [AgentId; 10]`, `SkipReason::ALL: [SkipReason; 14]` | slices; `AgentId` is `#[non_exhaustive]`; `SkipReason::ALL` has a 15th entry |
| `ScanOutput { .. }` | `ScanOutput::new(hourly)`, then set fields |
| `ScanProgress { .. }` | `ScanProgress::finished(files)`, then set fields |
| `BudgetedScan { output, progress }` | `BudgetedScan::new(output, progress)`; a pattern needs `..` |
| `ScanBudget { parse_deadline: Some(t) }` | `ScanBudget::until(t)` |
| `ProjectionOptions { now_ms, tz_offset_minutes, window_days, agent_filter }` | `ProjectionOptions::new(now_ms).with_tz_offset_minutes(m).with_window_days(d).with_agent_filter(a)` |
| struct literals of the diagnostics, `SkipCounts`, `ModelRate`, `LedgerProjection` and its parts | not possible: `#[non_exhaustive]`. `HourlyRollup` and `TokenCounts` stay plain structs |
| `cache.entries`, `ScanCache::lookup`, `store`, `retain_max` | `cache.len()`, `cache.is_empty()` |
| `impl ScanStore for …` outside the crate | not possible; `ScanCache` and `SqliteScanStore` implement it |
| `ScanError::Sqlite` | removed; no scan returned it |
| scan cache entries name their agent by position in `AgentId::ALL` | by slug; entries of 0.5.0 are read again once (parser cache schema 9, public as `COUNTING_REVISION`) |

Also: the "What it reads" table of the README is rendered from the code and tested against it. An agent is one provider module with an `AgentSpec`, one line in `registry!` and one fixture; `tests/every_agent.rs` runs every fixture. The check for keys and personal paths reads only files in git and knows more shapes. The core crate denies missing docs.

## 0.5.0 (2026-12-05)

- Pi and omp: entries copied by `/fork` were counted once per file.
- One-hour Anthropic cache writes are priced at the one-hour rate.
- A dated model id that LiteLLM prices apart from its alias (`gpt-4o-2024-05-13`, `qwen3-coder-flash-2025-07-28`, `qwen3-coder-plus-2025-07-22`) keeps its date as its key and its own price.
- Undecodable lines, events dated 1970 or earlier and events more than 48 hours ahead are dropped and counted (`InvalidJson`, `InvalidUtf8`, `PreEpochTimestamp`, `FutureTimestamp`). An unfinished last line is no longer parsed.
- `--cache` and `SqliteScanStore::open` refuse a file that is not a scan cache instead of altering it. Scratch directories of killed scans are removed after a day.
- Parser cache schema 6. Pinned toolchain, MSRV and macOS in CI, contributor guide.

## 0.4.1 (2026-12-04)

- Builds without warnings on clippy 1.100. No change in behaviour.

## 0.4.0 (2026-12-04)

- The rate table is generated from a pinned LiteLLM commit (312 models instead of 60 written by hand); values change, and some 0.3.0 rows are gone.
- A model id keeps the spelling of `.` and `-` it was written in.
- `scan_budgeted`, `ScanStore`, `SqliteScanStore`; CLI `--cache` and `--budget-ms`.
- Parser cache schema 5.

## 0.3.0 (2026-12-03)

- The `model` of a row is the model's own normalized id, never a family name, and pricing requires an exact table match.
- Prompt text could become a model name (Kilo); ids that are not model ids are `unknown`.
- Scanning no longer creates `-wal` and `-shm` files next to agents' databases.
- Events take their own time: Antigravity per generation, and never a file's modification time.
- Per-agent diagnostics with skip reasons. Identifiers leave the parsers as SHA-256 digests.
- Parser cache schema 4; `rust-version` 1.89.

## 0.2.1 (2026-12-03)

- `ruzstd` 0.9.1 (RUSTSEC-2026-0344).

## 0.2.0 (2026-12-03)

First public release: parsers for ten agents, hourly rollups with five token counts, a hand-written rate table, an in-memory scan cache.
