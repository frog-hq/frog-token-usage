# Contributing

Parsers for more agents, fixes for agents that changed their file format, and price updates are welcome. Everything needed is in this repository. No agent has to be installed: every test builds its own store in a temporary directory.

## Set up

You need rustup and a C compiler (SQLite is compiled from source). `rust-toolchain.toml` pins the toolchain that formats and lints the code; rustup installs it the first time you run `cargo` here. The oldest supported compiler is the `rust-version` in `Cargo.toml`. Two of the procedures below also use `jq`, `curl` and `sqlite3`; the build and the tests do not.

```sh
git clone https://github.com/frog-hq/frog-token-usage
cd frog-token-usage
cargo test --locked --workspace
```

## The four checks

CI runs exactly these, on Linux and macOS with the pinned toolchain, and builds and tests once more with the `rust-version` compiler.

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo run --locked -p xtask -- pricing --check
```

`cargo test` stops at the first test binary that fails. While you are changing things, `cargo test --locked --workspace --no-fail-fast` shows every failure at once.

`unsafe` is forbidden, and clippy denies `unwrap`, `expect` and `panic!`; the integration test files opt out of the first two with an `#![allow(...)]` line.

One test, `repository_sources_contain_no_secrets_or_personal_paths`, reads every file in your working tree except `target/` and `.git/`, tracked or not, and fails if one contains the Linux or macOS home-directory prefix or the first characters of an Anthropic, OpenAI project or GitHub token (the five patterns are in the test; this file cannot spell them). It catches the commonest slips and nothing else, so a fixture still has to be read by a person. An untracked editor or tool file that holds your home path makes it fail.

## Layout

`crates/frog-token-usage-core` is the library. `src/providers/` has one parser per agent and `providers/mod.rs` runs them: it finds the files, asks the scan cache, calls the parser, and hashes identifiers. `src/lib.rs` folds the parsed records into hourly rows: deduplication, pricing, sums. `src/model.rs` has the types (`UsageRecord`, `HourlyRollup`, `ScanConfig`, `ScanDiagnostics`, `SkipReason`). `src/pricing.rs` and `src/model_id.rs` look up rates; `src/pricing_table.generated.rs` is generated. `src/store.rs` and `src/cursor.rs` are the scan cache. `src/util.rs` reads files: directory walk, bounded lines, zstd, read-only SQLite, timestamps. `crates/frog-token-usage` is the CLI. `crates/xtask` generates the price table. Tests are in `crates/*/tests/`; `tests/support/mod.rs` has the helpers that write synthetic stores (`write_file`, `write_db`, `lines`, `claude_event`, `golden_tree`).

## Rules every parser follows

1. **Five counts that do not overlap.** `input`, `cache_write`, `cache_read`, `output`, `reasoning` add up to all tokens of the event, each counted once. If the store reports cached input inside input, or reasoning inside output, subtract it.
2. **One event, one dedup key.** `UsageRecord::dedup_key` decides what counts once across files and agents. Build it from what identifies the event: a message or response id that is unique everywhere, or an id together with the event's own timestamp and usage when the id is only unique inside one session. Never use where the file is. If the store has no id at all, fall back to session id, line or row number and usage; such an event is counted again if the file is copied under another session. Most parsers use the file or directory name as the session id when the store names none, so for those events a renamed file is another session. The scan hashes session ids and dedup keys before they are cached or returned.
3. **The model comes from a structured field** or is `unknown`. Never take it from message text.
4. **The time comes from the store.** Use the event's own timestamp, else the previous timestamp in the same file or session (`TimeAnchor`), else drop the event and count `SkipReason::UntimestampedEvent`. Never use a file's modification time.
5. **Nothing is dropped without a count.** Read JSONL through `read_jsonl` and decode JSON through `decode_json` (both in `providers/mod.rs`), open SQLite only through `util::open_sqlite_snapshot`, and add everything else you drop to `ParsedFile::skipped`. Lines that are not usage events are not skips.
6. **Read only.** Never write, create or delete anything under an agent's directory.

## Add an agent

`providers/claude.rs` is the smallest JSONL parser and `providers/hermes.rs` the smallest SQLite parser. Copy one.

1. `src/model.rs`: add the variant at the **end** of `AgentId` and of `AgentId::ALL` (the position is stored in the scan cache; the array length grows by one), and to `slug`, `title` and `parse_slug`. Add a `<agent>_roots` field to `ScanConfig`, to `ScanConfig::empty`, and its default location and environment override to `ScanConfig::from_environment`.
2. `src/providers/<agent>.rs`: a parser `fn(&Path, &ScanConfig) -> ParsedFile`, and a predicate `fn(&Path) -> bool` that recognises the agent's files. For plain `*.jsonl` files reuse `is_jsonl` in `providers/mod.rs`, as Claude does.
3. `src/providers/mod.rs`: declare the module and add one `source(...)` entry to `sources` (its array length grows by one).
4. Tests, all with invented data. Several tests state how many agents, files or records there are, so they fail until you update them:
   - `tests/support/mod.rs`, `golden_tree`: add a small store, including one event that also exists in a second file so deduplication is exercised, and raise `GOLDEN_FILES` there. Run `FROG_TOKEN_USAGE_BLESS_GOLDEN=1 cargo test -p frog-token-usage-core --test scan_equivalence cold_scan` and read the diff of `tests/fixtures/golden-scan.json`. Expected changes: your agent's rows and its diagnostics block, the totals `files_scanned`, `events_counted` and `duplicates_dropped`, and `genesis_fingerprint` (the tree has few events, so a new one moves it). Nothing else.
   - `tests/providers_and_privacy.rs`: `ten_agents_ingest_deduplicate_and_price_accurately` expects rows from every agent in `AgentId::ALL`; add a store and its expected totals there. In `planted_store`, add the store with the planted text in every free-text field it has (prompts, titles, paths, tool arguments); the two `planted_*` tests then prove none of it reaches the output or the cache. The number of planted records is asserted in `assert_store_text_never_reaches_output` and in `identifiers_leave_the_parsers_as_digests_that_do_not_depend_on_where_the_store_is`.
   - `tests/diagnostics.rs`: add the agent to `provider_fixtures`, to `ANCHORABLE_AGENTS` and to the expectations of the two tests that use them (an event without a timestamp is anchored or counted), and to `every_parser_counts_the_usage_records_it_cannot_decode`.
   - A test of whatever is particular to the format: running totals, streaming duplicates, a second file layout.
5. `README.md`: a row in "What it reads", and the count in "What it does not do". `.github/ISSUE_TEMPLATE/wrong-numbers.yml`: the agent in the list. `CHANGELOG.md`: an entry in the topmost section.

A new `AgentId` variant breaks consumers that match on it, so the release that contains it raises the minor version. Do not change the version in `Cargo.toml`; the maintainers do that when they release.

## Fix a parser when an agent changes its format

1. Look at the shape of a real record without copying its content. For JSONL this prints each distinct shape with every string blanked:

   ```sh
   jq -c 'walk(if type == "string" then "…" else . end)' session.jsonl | sort -u
   ```

   For SQLite, `sqlite3 file.db .schema` gives the tables; run the same `jq` filter over a JSON column.
2. Write the fixture by hand from that shape: keep the field names, the nesting and the types; invent the ids, use a fixed timestamp, a model id that is in the price table, and small round token counts. Do not paste a real line and edit it.
3. Add the fixture as a new test in `tests/parsing.rs` (format details), `tests/diagnostics.rs` (what is skipped and counted) or `tests/providers_and_privacy.rs` (whole-scan results), see it fail, then change the parser. Keep reading the old shape: old session files stay on disk. Where the old and the new field can both be present, take the larger value, as the existing parsers do.
4. Raise `PARSER_CACHE_SCHEMA` in `src/cursor.rs`. Scan caches hold parsed records; without the bump, files that did not change keep their old result. No test fails if you forget this.
5. If `tests/fixtures/golden-scan.json` changes, bless it as above and explain the diff in the PR.
6. Add an entry to the topmost section of `CHANGELOG.md`: what was miscounted, for which agent versions, and the new `PARSER_CACHE_SCHEMA`.

## Update the price snapshot

Rates are never edited by hand. `pricing/SOURCE.json` pins one commit of LiteLLM's `model_prices_and_context_window.json` by commit sha, commit date and the file's sha256. `pricing/litellm-reduced.json` is that file cut down to the providers and cost fields used here. `src/pricing_table.generated.rs` is generated from the reduced file.

1. Put the new 40-digit commit sha and its commit date in UTC (`curl -s https://api.github.com/repos/BerriAI/litellm/commits/<sha> | jq -r .commit.committer.date`) into `pricing/SOURCE.json`.
2. `sh pricing/fetch.sh` downloads the file at that commit (it needs `curl`). With the old sha256 still in `pricing/SOURCE.json` it fails and prints the sha256 of what it downloaded; put that into `pricing/SOURCE.json` and run it again. It prints where the file is.
3. `cargo run --locked -p xtask -- pricing reduce <file>` rewrites the reduced file. `cargo run --locked -p xtask -- pricing generate` rewrites the table. `cargo run --locked -p xtask -- pricing --check` must pass.
4. Review two diffs. `git diff pricing/litellm-reduced.json` is what LiteLLM changed. `git diff crates/frog-token-usage-core/src/pricing_table.generated.rs` is what changes for users: check a few changed rates against the provider's price page, and look at rows that disappeared and at `OMITTED_RATE_CONFLICTS`.
5. Make the tests pass again. `tests/pricing_snapshot.rs` pins the anchor rates, the conflict list and the dated ids; update them if they really changed. `docs/reference.md` states the model count, the snapshot date and the dated ids. `tests/fixtures/golden-scan.json` contains the snapshot date: bless it with `FROG_TOKEN_USAGE_BLESS_GOLDEN=1 cargo test -p frog-token-usage-core --test scan_equivalence cold_scan`; only that line may change unless the rate of a model in the golden tree moved.
6. Add an entry to the topmost section of `CHANGELOG.md` that names removed rows and changed rates.

A model that LiteLLM does not list under one of the providers in `crates/xtask/src/pricing.rs` stays unpriced. Fix its entry in LiteLLM instead of adding a row here.

## What a PR must not contain

- Real transcripts, prompts or replies, even shortened.
- Real paths, user names, host names, email addresses, session or message ids.
- Keys or tokens of any kind.
- Numbers copied from your own usage. Fixtures use invented counts.

## The consumer contract

Applications depend on the core crate by git tag and store the hourly rows. What they rely on:

- **The row shape.** The serialized fields of `HourlyRollup` and `TokenCounts`. Removing or renaming one, or changing what one counts, requires raising `SCHEMA_VERSION`; open an issue before you start.
- **Row keys.** `(hour_utc, agent, model)`. A change to model-id normalization moves stored usage to another key; say so in the changelog.
- **`genesis_fingerprint`.** It is derived from the dedup keys of the earliest events, so changing an agent's dedup key changes it for histories that contain that agent. Say so in the changelog.
- **The public API** documented in the crate docs: `scan`, `scan_with_cache`, `scan_budgeted`, `ScanConfig`, `ScanOutput`, `ScanDiagnostics`, `LedgerProjection`, the stores.

Versions follow semver for 0.x: a breaking change raises the minor version, anything else the patch version. Breaking means a consumer has to change code: removing or renaming a public item, changing a function signature, adding a field to a public struct that has public fields, adding a variant to an enum that is not `#[non_exhaustive]`. New `SkipReason`s and new diagnostics counters are not breaking.

`PARSER_CACHE_SCHEMA` is separate: it only invalidates scan caches and can be raised in any release.
