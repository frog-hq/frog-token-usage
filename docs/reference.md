# Reference

The exact rules behind the numbers. `README.md` has the overview.

## Rows and `SCHEMA_VERSION`

A scan returns one row per UTC hour, agent and model. `SCHEMA_VERSION` (now 3) names two things about a row:

- its serialized shape: the fields of `HourlyRollup` and `TokenCounts` and what each counts;
- the rule that makes its key `(hour_utc, agent, model)`: `hour_utc` is the event's own time in whole hours since the Unix epoch, `agent` is the id in the README table, and `model` is the id produced by the rules under "Model ids" and "How value is computed" below (lower-cased, provider prefix, `@version` pin, effort suffixes and trailing date removed, the date kept where it is priced apart, `.` and `-` as written).

A release that changes either raises `SCHEMA_VERSION`. Rows of different versions must not be merged or summed, because the same usage can sit under different keys. An application that stored rows under another version discards them and scans the stores again. Usage whose files an agent has deleted cannot be rebuilt; an application that keeps such rows keeps them apart, labelled with their version.

Values are not covered: a parser fix or a new price snapshot changes token counts or `api_value_micros` without raising the version. `pricing_snapshot_date` names the prices and `CHANGELOG.md` names the fixes. New diagnostics counters, skip reasons and agents do not raise it either.

Version 3 is the shape and key rule of release 0.5.0; 0.6.0 changes neither and only gives them a number of their own. Version 2 was used from 0.2.0 to 0.5.0 while the key rule changed three times: 0.3.0 made `model` the model's own id instead of a family name, 0.4.0 kept `.` and `-` as written, and 0.5.0 kept the date of dated ids that are priced apart. A row labelled 2 can follow any of those rules.

## Where sessions are found

The table in `README.md` lists the default locations. In addition: Codex sessions under `~/.openclaw/agents/*/agent/codex-home/sessions` are read as Codex. `PI_CODING_AGENT_DIR` adds `<dir>/sessions` to `omp` if the path contains `.omp`, otherwise to `pi`. Default locations are built from `$HOME`. Other agents are not read.

## Model ids

A model id is copied from the agent's model field, lower-cased, only if it is at most 64 bytes of `a-z 0-9 . _ : / @ [ ] + -`, does not start with `/` or `.` and does not contain `//`. Anything else is reported as `unknown`.

## How tokens are counted

- An event is counted in the hour of its own timestamp. Without one it takes the previous timestamp in the same file or session. If there is none, it is dropped and counted in the diagnostics. File modification times are not used.
- An event dated 1970 or earlier, or more than 48 hours after the time of the scan, is dropped and counted in the diagnostics.
- Hermes stores totals per session, so a whole session is counted in the hour it started.
- Claude Code writes several lines per reply. Lines with the same message id and request id count once, with the largest usage.
- Codex writes running totals. The differences between consecutive totals are counted.
- An event found in several files is counted once. This covers resumed or archived sessions, hard links, a Pi or omp session forked with `/fork`, a directory listed under both Pi and omp, and OpenClaw's copy of a Codex turn.
- Where a store reports cached input inside input, or reasoning inside output, the part is subtracted so the five counts do not overlap.

## How value is computed

Prices are compiled into the library: 315 models, generated from LiteLLM's `model_prices_and_context_window.json` at the commit in `pricing/SOURCE.json` (2026-12-04). Nothing is downloaded at run time.

- A model is priced only if its id equals a table row after normalization. Normalization lower-cases the id and removes the provider prefix (everything up to the last `/`), an `@version` pin, a trailing date (`-YYYYMMDD` or `-YYYY-MM-DD`) and the suffixes `thinking`, `low`, `medium`, `high` and `xhigh`. `.` and `-` are treated alike. There is no fallback to a similar model.
- The trailing date is kept, in the report too, when LiteLLM prices the dated id differently from the undated one. In this snapshot those are `gpt-4o-2024-05-13`, `qwen3-coder-flash-2025-07-28` and `qwen3-coder-plus-2025-07-22`.
- A row is the price LiteLLM lists under the model's own vendor (`anthropic`, `openai`, `gemini`, `xai`, `deepseek`, `moonshot`, `zai`, `minimax`), else under `dashscope` or `mistral`, else under `openrouter`. Cloud resellers are not used. A model whose entries under that provider disagree has no row.
- Value = input × input price + cache write × cache-write price + cache read × cache-read price + (output + reasoning) × output price, rounded per event to a millionth of a dollar.
- Claude Code records which cache writes have a one-hour lifetime. Those are priced at LiteLLM's one-hour rate; they stay inside the `cache_write` count. For the other agents every cache write is priced at the five-minute rate.
- A model without a row is unpriced. Its tokens are reported in `unpriced_tokens` and add no value. Exception: if the agent's store recorded a cost for the event, that cost is used, and the diagnostics say how much of the total comes from such costs.
- Ids ending in `:free` or starting with `ollama/`, `lmstudio/` or `local/` have value zero and are not reported as unpriced.

The value is a list-price estimate, not a bill. It is too low where a provider charges more than its base price: long-context surcharges and priority tiers are ignored, and a model priced only in context-size tiers takes its lowest tier. Batch and flex discounts are ignored too. Where LiteLLM lists no cache price, the input price is used.

## The report

`Active Days` is the number of days with usage out of the days in the window. `Cache Hit` is `cache_read` divided by `input + cache_write + cache_read`. `Rhythm` has one mark per day, taller for a day with more value.

Without `--cache` every file is read on every run and nothing is kept between runs. `--cache <file>` stores what was parsed from each file in a SQLite file (mode `0600`) and reads only new or changed files next time. Give it a path of its own: a file that is not this tool's cache is refused and left unchanged. `--budget-ms <n>` (needs `--cache`) stops starting new files after `n` milliseconds. The report then covers only the most recent hours and says so. The next run continues.

## Budgeted scans

`scan_budgeted` stops starting new files at `ScanBudget::parse_deadline` and reads newest files first. While `progress.complete` is false, `output.hourly` holds only rows from `progress.sealed_from_hour` onward: two hours after the hour in which the newest unread file was modified. Those rows equal the rows of a complete scan as long as no unread file holds events later than its own modification time. Call again to continue.

## Files and limits

- Agent files are opened read-only. SQLite databases are opened with `mode=ro&immutable=1`.
- A database with a non-empty write-ahead log is copied, with the log, into a private directory under the system temporary directory, read there, and the copy is removed. A scan that is killed can leave a `frog-token-usage-*` directory there; a later scan removes it once it is a day old.
- Symlinks below a data directory are not followed.
- Limits: the newest 25,000 files per agent; 512 MiB per file; 16 GiB per SQLite database, or 512 MiB together with its log when the log is not empty; 4 MiB per JSONL line; 128 MiB decoded per zstd stream. An event with a token count above 100,000,000,000 is dropped.
- What these rules skip is counted per agent and reason in the diagnostics, and the CLI prints a `Skipped — …` line. A usage line or database row that is not valid JSON and a line that is not UTF-8 are counted there too. Lines that are not usage events are not counted.
- The cache file holds, per scanned file, its device and inode numbers, size, modification time and parsed events: hashed session and message ids, token counts, timestamps and model ids.
