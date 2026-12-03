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

## Adding or Updating a Model Rate

Add or change a row in `BUILTIN_RATES` (`crates/frog-token-usage-core/src/pricing.rs`) only from the provider's published price list, cite the source in the pull request, and update `PRICING_SNAPSHOT_DATE`. A model without a verified rate stays out of the table and is reported as unpriced.

## Verify before opening a PR

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```
