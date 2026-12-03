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
| `kilo` | Kilo Code (CLI & IDE) | `~/.local/share/kilo/kilo.db` and `kilocode.kilo-code/tasks` |
| `openclaw` | OpenClaw | `~/.openclaw/agents` (SQLite, zstd events, JSONL archives) |

## Guarantees

- **Zero network access**: All parsing and model pricing normalization run 100% offline against a pinned public rate snapshot.
- **Zero prompt or path leakage**: Prompts, responses, tool payloads, credentials, and workspace paths are never read into output structures.
- **Timezone-invariant rollups**: Events fold into `hour_utc` buckets and project into local calendar days only at query time.
- **Cross-store deduplication**: Streaming updates, moved transcripts, `/fork` history, shared `PI_CODING_AGENT_DIR` roots, and OpenClaw-driven Codex mirrors are deduplicated deterministically.

## CLI

```sh
cargo run -p frog-token-usage --
cargo run -p frog-token-usage -- --days 30 --by model
cargo run -p frog-token-usage -- --json
```

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
