# Reference

The exact rules behind the numbers. `README.md` has the overview.

## Rows and `SCHEMA_VERSION`

A scan returns one row per UTC hour, agent and model. `SCHEMA_VERSION` (3) covers two things:

- the serialized shape of a row: the fields of `HourlyRollup` and `TokenCounts` and what each counts;
- the rule that makes its key `(hour_utc, agent, model)`: `hour_utc` is the event's own time in whole hours since the Unix epoch, `agent` is the id in the README table, and `model` is the id that "Model ids" and "How value is computed" below produce.

A release that changes either raises it. Rows of different versions must not be merged or summed: the same usage can sit under different keys. An application whose stored rows carry another version discards them and scans the stores again. Rows it keeps because the agent's files are gone stay apart, labelled with their version.

Values are not covered. A parser fix or a new price snapshot changes token counts or `api_value_micros` without raising the version. New diagnostics counters, skip reasons and agents do not raise it.

`COUNTING_REVISION` covers the counts. Every release that can make different rows of the same stored files raises it: a parser, the deduplication or the fold changed, and `CHANGELOG.md` names the fix. An application that keeps rows and merges later scans into them, so that usage in deleted files stays, never receives a fix that lowers a count; when the revision differs from the one its rows were made with, it discards them and scans again, as for another `SCHEMA_VERSION`, or replaces only what the scan holds completely (next paragraph). The revision is also the version of the scan cache, so it can rise without a row changing.

Recounting stored rows. An application that keeps rows because an agent deletes its files loses the usage of those files when it discards every row. After a complete scan, `diagnostics.agents[].recountable_from_hour` is the first hour, in the unit of `hour_utc`, from which the scan holds that agent's usage completely: the agent's stored rows of that hour and later can be replaced by the scan's rows, and its stored rows of earlier hours cannot be recomputed completely and stay. For an agent that writes one file per session the hour is the first one that begins at or after the oldest modification time among the files that gave an event: an event is only in files modified at or after its time, and a file the agent deleted for its age was modified before every file that is left. It is not the agent's earliest row, because a resumed or forked session copies older events into a newer file; the scan's rows before the hour are such copies, a part of what the stored rows count, under the same key only if the key rule did not change. Where the files that gave an event are stores of the whole history (Hermes `state.db`, OpenCode `opencode.db`, Kilo `kilo.db`), the hour is that of the agent's earliest row. It is `null` for an agent no file of which gave an event, and for every agent while a budgeted scan is incomplete; such an agent keeps every stored row. A file the scan skipped whole is not part of it, as in any scan, and a session file removed out of turn, by hand, takes its usage out of the replaced hours.

Prices are covered by neither. A new price snapshot changes `api_value_micros` only; `pricing_snapshot_date` names it, and an application that wants every stored value at current prices rebuilds when that date changes.

Version 3 is the shape and key rule of release 0.6.0: those of 0.5.0, except that a router's `auto` keeps its prefix. Version 2 was used from 0.2.0 to 0.5.0 while the key rule changed three times: 0.3.0 made `model` the model's own id instead of a family name, 0.4.0 kept `.` and `-` as written, and 0.5.0 kept the date of dated ids that are priced apart. A row labelled 2 can follow any of those rules.

## Where sessions are found

The table in `README.md` lists the default locations. In addition: Codex sessions under `~/.openclaw/agents/*/agent/codex-home/sessions` are read as Codex. `PI_CODING_AGENT_DIR` adds `<dir>/sessions` to `omp` if the path contains `.omp`, otherwise to `pi`. Default locations are built from `$HOME`. Directories next to the default ones are not searched for. Other agents are not read.

`--root <agent>=<dir>` (`ScanConfig::add_home` in the library) reads a second home of an agent. `<dir>` is what the agent's override variable, the first one in the table, would be set to, and the agent's default locations below it are read: `--root codex=/w/.codex` reads `/w/.codex/sessions` and `/w/.codex/archived_sessions`, `--root claude=/w/.claude` reads `/w/.claude/projects`. Nothing else in the home is opened. If `<dir>` holds none of those locations, or the agent has no override variable (`agy`, `openclaw`), `<dir>` itself is searched like a default location (`ScanConfig::add_root`), so a directory of sessions can be named directly. An event found under several roots counts once.

## Model ids

A model id is copied from the agent's model field, lower-cased, only if it is at most 64 bytes of `a-z 0-9 . _ : / @ [ ] + -`, does not start with `/` or `.` and does not contain `//`. Anything else is reported as `unknown`.

## How tokens are counted

- An event is counted in the hour of its own timestamp. Without one it takes the previous timestamp in the same file or session. If there is none, it is dropped and counted in the diagnostics. File modification times are not used.
- An event dated 1970 or earlier, or more than 48 hours after the time of the scan, is dropped and counted in the diagnostics.
- Hermes stores totals per session, so a whole session is counted in the hour it started.
- Claude Code writes several lines per reply. Lines with the same message id and request id count once, with the largest usage.
- Codex writes, with each response, the usage of that response (`last_token_usage`) and the running total of its thread (`total_token_usage`). The usage of the response is counted, also when it is zero. An event whose total equals the previous one in its file is a repeat and counts nothing. A total that grows by more than the response used (seen after `compacted` and `turn_aborted`, and where a fork starts at its parent's total) adds nothing: the file does not record the responses behind that growth. Only an event without `last_token_usage` is counted from the total: the difference to the previous total, or the whole total if there is none or it went down.
- A Codex rollout forked from another, by a spawned subagent or from the CLI, can hold its parent's history: CLI 0.142 to 0.146, and one rollout of 0.116, wrote the parent's `token_count` events into the fork again, with the same total and usage and the time the fork was written. So a response is one event wherever its total and its `last_token_usage` are both the same, in any file and under any session id. It counts once, at the earliest timestamp it carries in any file: that is the original, in its own hour and under the model named there. At the same millisecond the event whose model is known is kept.
- The first response of a thread is the exception: its total equals its usage, and unrelated sessions that begin with the same prompt in the same context report the same numbers. In a rollout whose `session_meta` lines name no `forked_from_id`, such a response is a copy only of an event at the same millisecond, which is how a session recorded in two files looks (seen with CLI 0.77); at any other time it counts. In a rollout that names the session it was forked from, a first response is matched like every other response.
- If the rollout a fork was copied from is gone, the copied responses count once: in the fork written first, in the hour that fork was written, and under the model that fork names for them, which is `unknown` where the copies precede any `turn_context`.
- A Codex event without `last_token_usage` is matched only inside its own session.
- In Codex, `cached_input_tokens` and `cache_write_input_tokens` are parts of `input_tokens`, and reasoning is part of `output_tokens`. The model is the one the event's turn names in `turn_context`; where the turn names none, the latest one in `thread_settings_applied` or `world_state`.
- Pi and omp: assistant messages and `model_usage` entries (calls outside a turn, such as titles and recaps) are counted. Reasoning is inside `output` when `totalTokens` is the sum of the other four counts.
- OpenCode: a negative `tokens.output` counts as 0 and is taken out of `tokens.reasoning`, so the five counts add up to `tokens.total`.
- An event found in several files is counted once. This covers resumed or archived sessions, hard links, two homes that hold the same session, the history a Codex fork copied from its parent, a Pi or omp session forked with `/fork`, a directory listed under both Pi and omp, and OpenClaw's copy of a Codex turn.
- Where a store reports cached input inside input, or reasoning inside output, the part is subtracted so the five counts do not overlap.

## How value is computed

Prices are compiled into the library: 315 models, generated from LiteLLM's `model_prices_and_context_window.json` at the commit in `pricing/SOURCE.json` (2026-12-04). Nothing is downloaded at run time.

- A model is priced only if its id equals a table row after normalization. Normalization lower-cases the id and removes the provider prefix (everything up to the last `/`), an `@version` pin, a trailing date (`-YYYYMMDD` or `-YYYY-MM-DD`) and the suffixes `thinking`, `low`, `medium`, `high` and `xhigh`. `.` and `-` are treated alike. A router's `auto` keeps its prefix (`openrouter/auto`): it is the router's choice, not a model, and has no price. There is no fallback to a similar model.
- The trailing date is kept, in the report too, when LiteLLM prices the dated id differently from the undated one. In this snapshot those are `gpt-4o-2024-05-13`, `qwen3-coder-flash-2025-07-28` and `qwen3-coder-plus-2025-07-22`.
- A row is the price LiteLLM lists under the model's own vendor (`anthropic`, `openai`, `gemini`, `xai`, `deepseek`, `moonshot`, `zai`, `minimax`), else under `dashscope` or `mistral`, else under `openrouter`. Cloud resellers are not used. A model whose entries under that provider disagree has no row.
- Value = input × input price + cache write × cache-write price + cache read × cache-read price + (output + reasoning) × output price, rounded per event to a millionth of a dollar.
- Claude Code records which cache writes have a one-hour lifetime. Those are priced at LiteLLM's one-hour rate; they stay inside the `cache_write` count. For the other agents every cache write is priced at the five-minute rate.
- A model without a row is unpriced. Its tokens are reported in `unpriced_tokens` and add no value. Exception: if the agent's store recorded a cost for the event, that cost is used, and the diagnostics say how much of the total comes from such costs.
- Ids ending in `:free` or starting with `ollama/`, `lmstudio/` or `local/` have value zero and are not reported as unpriced. A `-free` suffix is not read that way: `kimi-k2.5-free` and `minimax-m2.1-free`, which OpenCode writes, are not rows of the snapshot and stay unpriced, like `grok-code`, which is not `grok-code-fast-1`.

The value is a list-price estimate, not a bill. It is too low where a provider charges more than its base price: long-context surcharges and priority tiers are ignored, and a model priced only in context-size tiers takes its lowest tier. Batch and flex discounts are ignored too. Where LiteLLM lists no cache price, the input price is used.

## The report

`Active Days` is the number of days with usage out of the days in the window. `Cache Hit` is `cache_read` divided by `input + cache_write + cache_read`. `Rhythm` has one mark per day, taller for a day with more value.

Without `--cache` every file is read on every run and nothing is kept between runs. `--cache <file>` stores what was parsed from each file in a SQLite file (mode `0600`) and reads only new or changed files next time. Give it a path of its own: a file that is not this tool's cache is refused and left unchanged. `--budget-ms <n>` (needs `--cache`) stops starting new files after `n` milliseconds. The report then covers only the most recent hours and says so. The next run continues.

## Budgeted scans

`scan_budgeted` stops starting new files at `ScanBudget::parse_deadline` and reads newest files first. While `progress.complete` is false, `output.hourly` holds only rows from `progress.sealed_from_hour` onward: two hours after the hour in which the newest unread file was modified. Those rows equal the rows of a complete scan as long as no unread file holds events later than its own modification time. Call again to continue.

A Codex fork is newer than its parent and is usually read first, and until the parent is read the history it copied looks like usage of the hour the fork was written. So while a rollout that names the session it was forked from has been read and no rollout of that session has, `sealed_from_hour` stays after the last event counted from the fork, and its hours are returned once the parent is read or, if the parent is gone, once the scan is complete.

## Files and limits

- Agent files are opened read-only. SQLite databases are opened with `mode=ro&immutable=1`.
- A database with a non-empty write-ahead log is copied, with the log, into a private directory under the system temporary directory, read there, and the copy is removed. If the copy cannot be written, the database is skipped as `temp_copy_failed`; `unreadable` means the database itself could not be read. A scan that is killed can leave a `frog-token-usage-*` directory there; a later scan removes it once it is a day old.
- Symlinks below a data directory are not followed.
- Limits: the newest 25,000 files per agent; 512 MiB per JSON document, which is loaded whole; 16 GiB per SQLite database, or 512 MiB together with its log when the log is not empty; 4 MiB per JSONL line; 128 MiB decoded per zstd stream. A JSONL file is read line by line and has no size limit. An event with a token count above 100,000,000,000 is dropped.
- What these rules skip is counted per agent and reason in the diagnostics, and the CLI prints a `Skipped — …` line. A usage line or database row that is not valid JSON and a line that is not UTF-8 are counted there too. Lines that are not usage events are not counted.
- The cache file holds, per scanned file, its device and inode numbers, size, modification time and parsed events: hashed session and message ids, token counts, timestamps and model ids.
