# Security and privacy

**What is read.** The session files of the agents in the README table, read-only. SQLite databases are opened immutable; one with a non-empty write-ahead log is copied into a private (`0700`) temporary directory, read there and removed. Symlinks below a data directory are not followed. File, line and decompressed sizes are bounded.

**What is taken from them.** Per event: a timestamp, token counts, a recorded cost, the model id from the store's model field, and session, message and turn identifiers. Identifiers are replaced by SHA-256 digests before anything is kept. A model field that is not a model id (at most 64 bytes of `a-z 0-9 . _ : / @ [ ] + -`) becomes `unknown`. Prompts, replies, tool arguments and paths are never read into events.

**What is written.** Nothing under an agent's directory. The temporary copy above, under the system temporary directory: a killed scan can leave it behind, and later scans remove it after a day. A scan cache, only where the caller asks for one (`--cache <file>`, `SqliteScanStore`): a `0600` SQLite file holding, per scanned file, its device and inode numbers, size, modification time and the events above, never a path. A file that is not such a cache is refused and left unchanged.

**What leaves the machine.** Nothing. Neither crate opens a network connection; prices are compiled in. `pricing/fetch.sh` downloads a price file; a maintainer runs it by hand.

**Reporting.** Open a GitHub Security Advisory on `frog-hq/frog-token-usage`.
