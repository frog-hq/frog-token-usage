# frog-token-usage

Auditable, offline-first local token usage ledger and API-equivalent value normalizer for AI coding agents.

## Supported Agents

| ID | Agent | Local Data Roots |
| --- | --- | --- |
| `claude` | Claude Code | `$CLAUDE_CONFIG_DIR/projects` or `~/.claude/projects` |
| `codex` | Codex | `$CODEX_HOME/{sessions,archived_sessions}` or `~/.codex/{sessions,archived_sessions}` |
| `agy` | Antigravity (CLI & IDE) | `~/.gemini/antigravity-cli/conversations`, `~/.gemini/antigravity/conversations` |
| `pi` | Pi | `~/.pi/agent/sessions` |
| `omp` | Oh My Pi | `~/.omp/agent/sessions` |
| `opencode` | OpenCode | `$OPENCODE_DATA_DIR/opencode.db` or `~/.local/share/opencode` |
| `hermes` | Hermes Agent | `$HERMES_HOME/state.db` or `~/.hermes/state.db` |
| `dsh` | DeepSeek Harness | `$DSH_HOME/sessions` or `~/.dsh/sessions` (`.jsonl` & `.jsonl.zstd`) |
| `kilo` | Kilo Code (CLI & IDE) | `~/.local/share/kilo/kilo.db` and `kilocode.kilo-code/tasks/*/ui_messages.json` |
| `openclaw` | OpenClaw | `~/.openclaw/agents` (SQLite, zstd events, JSONL archives) |

## Guarantees

- **No network access**: parsing and pricing run offline against the rate table compiled into the crate. The table is generated at development time from a pinned commit of [LiteLLM](https://github.com/BerriAI/litellm)'s `model_prices_and_context_window.json` (`LITELLM_COMMIT`; `PRICING_SNAPSHOT_DATE` is that commit's UTC date); nothing is downloaded or parsed at run time.
- **Read-only on agent stores**: nothing is created, modified or deleted under an agent's data directory. SQLite databases are opened with `mode=ro&immutable=1`, so no `-wal` or `-shm` side files appear. A database with a non-empty write-ahead log is copied (database and log, at most `max_file_bytes` together) into a private directory (`0700` on Unix) under the system temporary directory, read there, and the copy is removed; a database with a pending rollback journal, or whose log cannot be copied consistently, is skipped and counted.
- **No store text in output**: output carries token counters, timestamps, agent ids and a model id. Session, message, request and turn identifiers leave the parsers only as SHA-256 digests. A model id is taken from the store's structured model field only, lowercased, and must consist of `a-z 0-9 . _ : / @ [ ] + -`, be at most 64 bytes and not look like a path; anything else is reported as `unknown`. A value in a structured model field that satisfies this rule is reported as written.
- **Honest pricing**: a model is priced only when its normalized id (provider prefix, `@version`, date suffix and effort suffix removed; `.` and `-` in version numbers treated alike) matches a row of the rate table exactly. There is no family or prefix fallback and a model is never renamed to another model; the `model` of a rollup is the normalized id in the spelling the agent wrote. Other models count as unpriced unless the agent's own store recorded a cost for the event, in which case that figure is used and `ScanDiagnostics::agent_reported_value_micros` (also per agent) says how much of the scan's value came from it; `:free` and local (`ollama/`, `lmstudio/`, `local/`) models are free.
- **Where the rates come from**: a table row is the standard pay-as-you-go rate LiteLLM lists for the model under its own vendor (`anthropic`, `openai`, `gemini`, `xai`, `deepseek`, `moonshot`, `zai`, `minimax`), else under `dashscope` or `mistral`, else under `openrouter`. Cloud resellers (Bedrock, Azure, Vertex and the rest) are never used. A model whose keys under the chosen provider disagree on the rate is left unpriced (`OMITTED_RATE_CONFLICTS`). Long-context surcharges (`*_above_200k_tokens` and similar) and batch, flex and priority tiers are ignored, and a model priced only in context-size tiers takes its lowest tier, so the value is a lower bound for long-context calls. Where LiteLLM lists no cache-read or cache-write rate, the input rate is used.
- **Stable hours**: an event without a timestamp of its own takes the previous timestamp in the same file or session; if there is none the event is dropped and counted. A file's modification time is never used as the time of an event. Events fold into `hour_utc` buckets and project into local calendar days only at query time.
- **Bounded work**: per agent the newest 25,000 files; 512 MiB per JSON or JSONL file; 16 GiB per SQLite database read in place; 4 MiB per JSONL line; 128 MiB decoded per zstd stream; 100,000,000,000 per token counter. Whole-document JSON files (Kilo `ui_messages.json`, OpenCode message files, Antigravity exports) are read into memory up to the per-file limit. Rows of a SQLite database are read one at a time and are not individually size-limited.
- **Symlinks**: a root that is itself a symlink is resolved once; symlinks below a root are never followed.
- **Nothing skipped silently**: `ScanDiagnostics` reports, per agent, how many files and events were skipped and why (`SkipReason`): over a size limit, over the file cap, unreadable, symlink not followed, unresolved symlinked root, busy database, oversize line, truncated zstd stream, event without a timestamp, implausible token count. Diagnostics hold counts only, never paths or error text.
- **Cross-store deduplication**: streaming updates, moved transcripts, `/fork` history, shared `PI_CODING_AGENT_DIR` roots, and OpenClaw-driven Codex mirrors are deduplicated deterministically.

A database or file that an agent rewrites while it is being read can yield a partial result for that scan; the next scan reads it again.

## CLI

```sh
cargo run -p frog-token-usage --
cargo run -p frog-token-usage -- --days 30 --by model
cargo run -p frog-token-usage -- --json
```

The human report ends with one `Skipped — …` line when anything was skipped and one `Agent-recorded cost …` line when part of the value is the agents' own figure; `--json` carries the full per-agent diagnostics.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
