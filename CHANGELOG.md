# Changelog

## 0.5.0 (unreleased)

Breaking for consumers of the library; see "Changed API". Rollup rows keep their shape and `SCHEMA_VERSION` stays 2. Scan-cache entries from 0.4.x are not reused (the parser cache schema is 6); a 0.4.x cache file is adopted in place.

Values and keys that change for existing stores:

- `api_value_micros` rises for Claude Code events with one-hour cache writes and changes for the three dated model ids below.
- Usage of `gpt-4o-2024-05-13`, `qwen3-coder-flash-2025-07-28` and `qwen3-coder-plus-2025-07-22` moves from the undated key (`gpt-4o`, …) to the dated key.
- Token totals of Pi and omp fall where a session was forked: the copied entries were counted once per file.
- `genesis_fingerprint` changes for a history whose 32 earliest events include Pi or omp events.
- Events dated more than 48 hours after the scan are no longer counted.

### Fixed

- Pi and omp: an entry that `/fork` copied into a new session file was counted in both files. An entry with an id and its own timestamp is now one event wherever it appears (key: entry type, id, timestamp, token counts).
- Lines and rows that could not be decoded were dropped without a count. `SkipReason::InvalidJson` counts text a parser tried to decode as JSON and could not (a JSONL line that carries a usage marker, the JSON column of a database row, a Kilo request payload); `SkipReason::InvalidUtf8` counts lines and compressed events that are not UTF-8. Lines without a usage marker are still ignored without a count: they are not usage.
- The last line of a file that does not end in a newline was parsed whenever it ended in `}`. It is parsed only when it is complete JSON, so a line an agent is still writing is neither counted as usage nor as invalid.
- Events stamped at or before 1970-01-01 were dropped without a count; they are counted as `SkipReason::PreEpochTimestamp`.
- Any timestamp up to the year 9999 was accepted. An event stamped more than 48 hours (`MAX_FUTURE_EVENT_SKEW_MS`) after the scan's clock is dropped and counted as `SkipReason::FutureTimestamp`. The check is made on every scan, so a cached event is counted once the clock has caught up.
- A dated model id was priced as its undated alias even when LiteLLM lists another price for it: `gpt-4o-2024-05-13` (5 / 15 USD per million) was priced as `gpt-4o` (2.50 / 10). Such ids have rows of their own (312 to 315 rows) and keep their date in the report. Dated ids priced like their alias collapse as before.
- One-hour Anthropic cache writes were priced at the five-minute rate. The Claude Code parser reads `usage.cache_creation.ephemeral_1h_input_tokens`, the table carries LiteLLM's one-hour rate for 23 models, and those tokens are priced at it. They stay inside `cache_write`. A line that has the split without the sum is counted from the split.
- `SqliteScanStore::open` and `--cache` altered any SQLite database they were pointed at (file mode, a dropped and created `scan_files` table, `user_version`). A scan cache now carries a SQLite application id, and a file that is not a scan cache is refused and left unchanged. A damaged file that only starts with the SQLite magic is no longer replaced.
- A scan that was killed left its `frog-token-usage-<pid>-<n>-<nanos>` copy of a database in the temporary directory for good. Every scan removes such directories once they are a day old.
- CLI: the usage text said `--days <7|30|365|all>`; the parser accepts 1 to 3650 or `all`. Percentages were cut to one decimal instead of rounded.
- `LICENSE-APACHE` carried another project's name in its appendix; it is the unmodified Apache-2.0 text. The pointer file `LICENSE` is removed so the dual licence is detected. `NOTICE` says what was adapted from tokscale, and tokscale's licence text is in `licenses/`.

### Changed API

- `SkipReason` gains `InvalidJson`, `InvalidUtf8`, `PreEpochTimestamp` and `FutureTimestamp` and is now `#[non_exhaustive]`: a `match` on it needs a wildcard arm. `SkipReason::ALL` is `[SkipReason; 14]` (was 10).
- `SkipCounts` gains `invalid_json`, `invalid_utf8`, `pre_epoch_timestamp` and `future_timestamp`. The serialized diagnostics gain the same four keys, in total and per agent.
- `UsageRecord` gains `cache_write_1h`, and `UsageRecord::model` keeps a trailing date; the date is resolved against the table when records are folded.
- `ScanConfig` gains `now_unix_ms: Option<i64>`, the scan's clock; `None` reads the system clock.
- `ModelRate` gains `cache_write_1h_micros_per_1m`; `ModelRate::micros` and `ModelRate::usd` set it to the five-minute rate.
- `util::LineScanStats` gains `invalid_utf8_lines`.
- `PricingCatalog::canonical_model` keeps the date of a dated id that has a row or a recorded conflict.
- Code that builds one of these structs with a struct literal has to name the new field or use `..`.

### Added

- `SqliteScanStore::try_open` and `ScanStoreOpenError` (`NotAScanCache`, `Unusable`); `open` is `try_open(..).ok()`.
- `price_event(tokens, cache_write_1h, rate)` and `ModelRate::with_cache_write_1h`.
- `MAX_FUTURE_EVENT_SKEW_MS`, `model_id::dated_model_id`, `model_id::canonical_model_id_with`, `model_id::normalize_model_id_with`, `util::remove_stale_scratch_dirs`.
- Crate documentation and doc comments on the entry points, the row, the diagnostics and the skip reasons. The README's library example is compiled as a doctest.
- `rust-toolchain.toml` pins the toolchain for formatting and linting. CI uses it on Linux and macOS, builds and tests with the `rust-version` compiler, and has read-only permissions.
- `CONTRIBUTING.md` explains how to add an agent, fix a parser, update prices and what the consumer contract is. A pull-request template and an issue form for wrong numbers.

## 0.4.1 (2026-12-04)

No change in behaviour.

### Fixed

- The scan store reads hex digests with `as_chunks`, which the `chunks_exact_to_as_chunks` lint of clippy 1.100 asks for; the workspace builds without warnings on the current stable toolchain again.

## 0.4.0 (2026-12-04)

Rollup values change in this release because the rate table changes: rows of models that had no rate gain a value, and a few rates differ from the hand-written 0.3.0 table. Rollup keys change only for ids written with the other of `.` and `-` than the 0.3.0 table used (`gpt-5-4` stays `gpt-5-4` instead of becoming `gpt-5.4`). Scan-cache entries from 0.3.0 are not reused (the cache schema is 5).

### Added

- `scan_budgeted(config, store, budget) -> BudgetedScan { output, progress }`: a scan that stops reading files at `ScanBudget::parse_deadline`, keeps what it read in the store and returns the hours that are already final. `ScanProgress` carries `complete`, `files_total`, `files_done` and `sealed_from_hour`; an incomplete `output.hourly` holds only rows with `hour_utc >= sealed_from_hour`, each equal to the row of the complete scan, and `genesis_fingerprint` is `None` until the scan is complete. Files are read newest first and at least one more cacheable file is read per call.
- `ScanStore` (`lookup` / `store` / `finish`), implemented by `ScanCache` and by the new `SqliteScanStore::open(path)`: one row per file in a `0600` SQLite file, committed every 64 files or every second, never failing the scan.
- SQLite sources without a live write-ahead log are cached like other files instead of being read on every scan.
- `LITELLM_COMMIT`, `pricing::OMITTED_RATE_CONFLICTS` and `ModelRate::micros`.
- CLI: `--cache <file>` and `--budget-ms <n>`; `--json` gains `progress` and `hourly_rows`.
- `crates/xtask` (not published): `pricing reduce`, `pricing generate`, `pricing --check`.

### Changed

- The rate table is generated from a pinned commit of LiteLLM's `model_prices_and_context_window.json` instead of being written by hand: 312 models instead of 60. A row is the model's rate under its own vendor, else under `dashscope` or `mistral`, else under `openrouter`; cloud resellers are never used; a model whose keys disagree is left unpriced. Long-context, batch, flex and priority tiers are ignored. `PRICING_SNAPSHOT_DATE` is the UTC date of the pinned commit (`2026-12-04`).
- Rows the 0.3.0 table had and the snapshot does not are gone, and those models are unpriced: `claude-opus-4-1`, `claude-opus-4`, `claude-sonnet-4`, `claude-3-7-sonnet`, `claude-3-5-sonnet`, `claude-3-5-haiku`, `codex-mini`, `gemini-3-pro`, `gemini-3-flash`, `gemini-3-flash-lite`, `deepseek-v3.1`, `kimi-k2`, `qwen3-coder`, `grok-4`.
- `PricingCatalog::canonical_model` returns the normalized id in the spelling it was written in and no longer re-spells it to the table's spelling, so a table update cannot change the keys of rollups a consumer already stored. `PricingCatalog::rate` still finds the row under either spelling.
- `scan_with_cache` is `scan_budgeted` without a deadline and returns the same `ScanOutput` as before. After a complete scan of all agents it now drops cache entries of files that no longer exist, which replaces calling `ScanCache::retain_max`.
- `pricing::UNKNOWN_MODEL` and `MAX_MODEL_ID_BYTES` are re-exported from the new `model_id` module.
- Folding no longer computes a SHA-256 per event or normalizes the model id per event; a scan served entirely from the cache is several times faster. Output is unchanged.

## 0.3.0 (2026-12-03)

Rollup keys change in this release: the `model` of a rollup is now the model's own normalized id. Rows written by 0.2.x under a family name (for example `claude-opus-4` for Opus 4.6, 4.7 and 4.8 usage) do not line up with rows from 0.3.0. Antigravity events also move from the session-creation hour to their own hour, and events that used to be stamped with a file's modification time are re-anchored or dropped. A consumer that merges rollups across versions should rebuild its ledger. `genesis_fingerprint` values and scan-cache entries from 0.2.x are not carried over (the cache schema is 4).

### Fixed

- Prompt text could become a model name: Kilo tasks took the first `<model>…</model>` in the conversation history. The model now comes from the structured request payload only, and any model id that is not at most 64 bytes of `a-z 0-9 . _ : / @ [ ] + -` is reported as `unknown`.
- Scanning created `-shm` and `-wal` files next to other agents' WAL-mode SQLite databases. Databases are opened immutable; a database with a live write-ahead log is read from a private temporary copy.
- A JSONL line over the line limit swallowed up to 8191 bytes of the lines after it.
- A timestamp with an out-of-range timezone offset caused an arithmetic overflow panic.
- Unknown models were renamed to a family alias and priced at that model's rates (Opus 4.6 to 4.8 at three times their rate, `gpt-5.5` as `gpt-5`, `deepseek-v4-*` as `deepseek-chat`, and so on). Pricing now requires an exact table match.
- Antigravity events all landed on the session-creation hour; the per-generation time is read from the `steps` table.
- Events without a timestamp were stamped with the file's modification time, which moved them between hours whenever the file changed.
- Codex usage after a cumulative-counter reset was dropped; Codex subagent rollouts were keyed under the parent session.
- Hermes reasoning tokens were counted on top of an output count that already contains them.
- zstd input stopped after the first frame.
- Events whose store names no model were given a guessed one (`gpt-5-codex` for Codex, `deepseek-v3.2` for DeepSeek Harness, `gemini-3-pro` for an Antigravity JSON export) and priced at its rates; they are now `unknown`.

### Added

- `ScanDiagnostics::skipped` and `ScanDiagnostics::agents`: per-agent counts of skipped files and events by `SkipReason`. The CLI prints them as one line and includes them in `--json`.
- `ScanDiagnostics::agent_reported_value_micros`, in total and per agent: how much of `api_value_micros` is the agent's own recorded cost for models without a table rate, as opposed to value computed from the rate table. It covers the whole scan; `HourlyRollup` keeps its 0.2.x fields and does not carry the split. The CLI prints it as one line.
- `ScanConfig::max_sqlite_bytes` (16 GiB): SQLite databases read in place are no longer subject to the 512 MiB `max_file_bytes`.
- A root directory that is a symlink is resolved once.
- Token counters above 100,000,000,000 (`MAX_PLAUSIBLE_TOKENS`) drop the event.
- Rate rows for `claude-opus-4-8`, `claude-opus-4-7`, `claude-fable-5`, `claude-mythos-5` and `claude-sonnet-5`.

### Changed

- `claude-opus-4-6` is priced at 5 / 6.25 / 0.50 / 25 USD per million input / cache-write / cache-read / output tokens (was 15 / 18.75 / 1.50 / 75).
- The `claude-opus-4-5` row is removed until its rate is verified; Opus 4.5 usage is reported as unpriced.
- `UsageRecord::session_id`, `dedup_key` and `codex_mirror_turn` hold SHA-256 digests (the first 16 bytes, hex), and `UsageRecord::model` holds the canonical model id. Equal identifiers give equal digests, so deduplication is unchanged: streaming updates, moved or archived transcripts, a session file reachable through both the Pi and the OMP root, and OpenClaw mirrors of Codex turns collapse exactly as before. `genesis_fingerprint` is derived from the digests and therefore differs from the 0.2.x value for the same history.
- Provider parse functions return `ParsedFile` (records plus skip counts) and take the `ScanConfig`.
- `PRICING_SNAPSHOT_DATE` is `2026-12-03`.
- `rust-version` is 1.89 (required by `rusqlite` 0.41) and `ruzstd` must be at least 0.9.1 (RUSTSEC-2026-0344).

## 0.2.1 (2026-12-03)

- `ruzstd` 0.9.1 (RUSTSEC-2026-0344). No change in behaviour.

## 0.2.0 (2026-12-03)

First public release: the core library and the CLI, with parsers for Claude Code, Codex, Antigravity, Pi, omp, OpenCode, Hermes Agent, DeepSeek Harness, Kilo Code and OpenClaw, hourly rollups with five token counts, a hand-written rate table, and an in-memory scan cache.
