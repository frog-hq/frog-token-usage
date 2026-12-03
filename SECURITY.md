# Security & Privacy Policy

`frog-token-usage` is an offline, read-only local telemetry parser:

1. **Zero network access**: Neither `frog-token-usage-core` nor `frog-token-usage` includes an HTTP client or opens network sockets.
2. **Zero prompt or secret extraction**: Parsers extract only timestamp, session identifier, model identifier, and numeric token/cost counters. Prompt text, assistant replies, tool arguments, environment variables, API keys, emails, and workspace paths are never emitted in reports or rollups.
3. **Filesystem bounds**: Symlinks are never traversed. File counts, per-file byte limits, SQLite busy timeouts, zstd decompression output sizes, and JSONL line sizes are strictly bounded.
4. **Memory safety**: `#![forbid(unsafe_code)]`, `deny(clippy::unwrap_used)`, `deny(clippy::expect_used)`, and `deny(clippy::panic)` are enforced across the workspace.

To report a security or privacy issue, open a GitHub Security Advisory on `frog-hq/frog-token-usage`.
