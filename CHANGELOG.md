# Changelog

## 0.4.1

No change in behaviour.

### Fixed

- The scan store reads hex digests with `as_chunks`, which the `chunks_exact_to_as_chunks` lint of clippy 1.100 asks for; the workspace builds without warnings on the current stable toolchain again.

## 0.4.0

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

## 0.3.0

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
