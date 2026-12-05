# Contributing

Parsers for more agents, format fixes and price updates are welcome. Tests build their own stores; none needs installing.

## Set up and check

You need rustup and a C compiler; `rust-toolchain.toml` pins the toolchain. CI runs five checks on Linux and macOS, and tests with `rust-version` from `Cargo.toml`:

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo run --locked -p xtask -- pricing --check
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps -p frog-token-usage-core
```

`unsafe`, and outside tests `unwrap`, `expect` and `panic!`, are denied; public items need doc comments.

Paths are relative to `crates/frog-token-usage-core/`.

## Rules every parser follows

1. **Five counts that do not overlap.** `input`, `cache_write`, `cache_read`, `output` and `reasoning` add up to all tokens of the event. Subtract cached input the store reports inside input, and reasoning it reports inside output.
2. **One event, one dedup key.** `UsageRecord::dedup_key` decides what counts once across files and agents. Build it from an id unique everywhere, or an id plus the event's timestamp and usage; without an id, from session id, line or row number and usage. Only a file or directory name may replace a missing session id, never a path. Where a store copies an event into another session under a new timestamp (a Codex fork), build the key from what the copy keeps and set `UsageRecord::restamped_copies`: the earliest record is then the one kept, and a key that cannot tell two events apart is matched only at the same millisecond.
3. **The model comes from a structured field** or is `unknown`, never from message text.
4. **The time comes from the store**: the event's own timestamp, else the previous one in the same file or session (`TimeAnchor`), else count `SkipReason::UntimestampedEvent`. Never a file's modification time.
5. **Nothing is dropped without a count.** Use `read_jsonl`, `decode_json` and `open_sqlite_snapshot`; add everything else you drop to `ParsedFile::skipped`. Lines that are not usage are not skips.
6. **Read only.** Never write, create or delete anything under an agent's directory.

## Add an agent

1. `src/providers/<agent>.rs`: an `AgentSpec` and its parser. Copy `claude.rs` (JSONL), `dsh.rs` (JSONL, session line) or `hermes.rs` (SQLite). Its `holds_whole_history` says which kind of store each file is: `no_file` when every file is one session, a predicate for a file that holds every session, like Hermes's `state.db`; when unsure, one session. List it in `registry!` in `src/providers/mod.rs`.
2. `tests/support/fixtures/<agent>.rs`: a `Fixture` of invented stores; copy the same-named file. List it in `FIXTURES` in `tests/support/fixtures/mod.rs`.
3. `FROG_TOKEN_USAGE_BLESS=1 cargo test -p frog-token-usage-core` rewrites the README table and `tests/fixtures/golden-scan.json`. The diff may show only your agent's table row, its rows and diagnostics block, the totals `files_scanned`, `events_counted` and `duplicates_dropped`, and `genesis_fingerprint`.
4. Add a bullet to the top section of `CHANGELOG.md`: agent and what is read.

Agents not read yet, with what a parser would read:

- Gemini CLI: `~/.gemini/tmp/<project-hash>/chats/session-*.json`, JSON; `messages[].tokens.{input,output,cached,thoughts,tool,total}` and `messages[].model`.
- Kimi Code: `~/.kimi-code/sessions/**/*.jsonl`, JSONL events; `usage.record` events with `usage.{inputOther,inputCacheRead,inputCacheCreation,output}`, `usageScope` and `model`.

A format with only per-session totals (Factory Droid, Goose) or partial counts (Cursor) needs a note in `docs/reference.md` on what it cannot report.

## Fix a parser

1. See a record's shape, not its content: `jq -c 'walk(if type == "string" then "…" else . end)' session.jsonl | sort -u`, or `sqlite3 file.db .schema`.
2. Write a fixture by hand from that shape, with invented ids and counts.
3. Add it as a test in `tests/parsing.rs`, see it fail, change the parser. Keep reading the old shape.
4. Raise `PARSER_CACHE_SCHEMA` in `src/cursor.rs`, or unchanged files keep their cached result and applications keep the rows they stored: it is public as `COUNTING_REVISION`. The same holds for a change to how records are folded. No test notices.
5. Bless the golden file if it changed and explain every changed line; `CHANGELOG.md` says what was miscounted, for which agent versions.

## Update the prices

Rates are never edited by hand: `pricing/SOURCE.json` pins a LiteLLM commit and the file's sha256.

1. Put the new sha and its UTC commit date into `pricing/SOURCE.json`.
2. `sh pricing/fetch.sh` downloads the file and prints its sha256; put it into `SOURCE.json` and run again.
3. `cargo run --locked -p xtask -- pricing reduce <file>`, then `pricing generate`.
4. Review the diffs of `pricing/litellm-reduced.json` and `src/pricing_table.generated.rs` against providers' price pages.
5. Update what the tests pin (`src/pricing/snapshot_tests.rs`, `docs/reference.md`), bless the golden file, and name removed rows and changed rates in `CHANGELOG.md`.

## What a PR must not contain

Real transcripts, prompts or replies, even shortened. Real paths, user names, host names, e-mail addresses, session or message ids. Keys or tokens. Numbers from your own usage. A test checks tracked files for the commonest.

## The consumer contract

Applications pin the core crate by tag and store rows.

- **`SCHEMA_VERSION`** covers the serialized shape of `HourlyRollup` and `TokenCounts` and the rule that makes a row's key `(hour_utc, agent, model)`. A change to either raises it; consumers discard stored rows and scan again, never merging two versions (`docs/reference.md`). Open an issue first.
- **Values** can move without it; the changelog says which, and when `genesis_fingerprint` moves. A release that counts the same files differently raises **`COUNTING_REVISION`**, and consumers that store rows scan again; a new price snapshot changes `PRICING_SNAPSHOT_DATE` instead.
- **The public API** is what `src/lib.rs` re-exports. Changing it raises the minor version, which maintainers set.
