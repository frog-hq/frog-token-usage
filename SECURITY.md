# Security & Privacy Policy

`frog-token-usage` is an offline, read-only parser of local agent stores:

1. **No network access**: neither `frog-token-usage-core` nor `frog-token-usage` includes an HTTP client or opens network sockets.
2. **No store text in output**: parsers emit a timestamp, token and cost counters, a model id, and SHA-256 digests of session, message, request and turn identifiers. Prompt text, assistant replies, tool arguments, environment variables, file names and workspace paths are never copied into events, rollups, reports, the scan cache or diagnostics. The model id comes from the store's structured model field only and is reported as `unknown` unless it is at most 64 bytes of `a-z 0-9 . _ : / @ [ ] + -` and does not look like a path. A structured model field whose content satisfies that rule is reported as written.
3. **Read-only on agent stores**: nothing is written under an agent's data directory. SQLite databases are opened immutable (`mode=ro&immutable=1`), which creates no `-wal` or `-shm` files. A database with a non-empty write-ahead log is copied into a private scratch directory (`0700` on Unix) under the system temporary directory and read there; the scratch directory is removed when the read ends. A process killed mid-scan can leave a `frog-token-usage-*` scratch directory behind.
4. **Filesystem bounds**: a symlinked root is resolved once and symlinks below a root are never followed. File counts, per-file byte limits (separately for SQLite databases), the write-ahead-log copy size, zstd decompression output, JSONL line sizes and individual token counters are bounded; everything skipped by a bound is counted in `ScanDiagnostics` by reason, without paths or error text.
5. **Memory safety and overflow**: `#![forbid(unsafe_code)]`, `deny(clippy::unwrap_used)`, `deny(clippy::expect_used)`, and `deny(clippy::panic)` are enforced across the workspace, and timestamp and counter arithmetic is checked or saturating.

To report a security or privacy issue, open a GitHub Security Advisory on `frog-hq/frog-token-usage`.
