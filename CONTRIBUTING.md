# Contributing

Contributions adding or updating local coding-agent parsers and public model rates are welcome.

## Adding or Updating an Agent Adapter

1. Implement a parser module under `crates/frog-token-usage-core/src/providers/` and register its `AgentId` in `providers/mod.rs`.
2. Normalize token counters into the 5 disjoint physical buckets (`input`, `cache_write`, `cache_read`, `output`, `reasoning`) so `input + cache_write + cache_read + output + reasoning` equals total tokens without double-counting reasoning inside `output`.
3. Emit a deterministic deduplication key derived from event content (`agent`, `session_id`, `message_id`/`response_id`, `timestamp_ms`), never from file paths, so moved or archived transcripts are never double-counted. Identifiers are hashed before they leave the provider layer.
4. Take the model from the store's structured model field or use `unknown`; never derive it from conversation text.
5. Stamp an event with its own timestamp, else the previous timestamp in the same file or session, else drop it and count `SkipReason::UntimestampedEvent`. Never use a file's modification time.
6. Open SQLite databases only through `util::open_sqlite_snapshot`, and report every file or event you skip through `ParsedFile::skipped`.
7. Add a minimal, **fully sanitized** fixture test in `crates/frog-token-usage-core/tests/`:
   - Never include real API keys, bearer tokens, emails, usernames, or real workspace paths.
   - `repository_sources_contain_no_secrets_or_personal_paths` rejects unsanitized strings anywhere in the repository.
   - Extend the planted store used by `planted_prompt_text_never_reaches_any_output` and `planted_paths_and_secrets_never_reach_any_output` with every textual field of the new store.

## Updating Model Rates

Rates are not edited by hand. `crates/frog-token-usage-core/src/pricing_table.generated.rs` is generated from a pinned commit of LiteLLM's `model_prices_and_context_window.json`:

1. Put the new full commit sha, its commit date (UTC) and the file's sha256 in `pricing/SOURCE.json`.
2. `sh pricing/fetch.sh` downloads the file at that commit and refuses it when the sha256 differs.
3. `cargo run -p xtask -- pricing reduce <downloaded file>` rewrites `pricing/litellm-reduced.json`, then `cargo run -p xtask -- pricing generate` rewrites the table.
4. Review the diff of the reduced file and the table, then update the anchors and the pinned conflict list in `crates/frog-token-usage-core/tests/pricing_snapshot.rs` if they moved.

A model that LiteLLM does not list under one of the providers in `crates/xtask/src/pricing.rs` stays unpriced; fix its entry upstream instead of adding a row here.

## Verify before opening a PR

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo run --locked -p xtask -- pricing --check
```
