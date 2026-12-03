# Contributing

Contributions adding or updating local coding-agent parsers and public model rates are welcome.

## Adding or Updating an Agent Adapter

1. Implement a parser module under `crates/frog-token-usage-core/src/providers/` and register its `AgentId` in `providers/mod.rs`.
2. Normalize token counters into the 5 disjoint physical buckets (`input`, `cache_write`, `cache_read`, `output`, `reasoning`) so `input + cache_write + cache_read + output + reasoning` equals total tokens without double-counting reasoning inside `output`.
3. Emit a deterministic deduplication key derived from event content (`agent`, `session_id`, `message_id`/`response_id`, `timestamp_ms`), never from file paths, so moved or archived transcripts are never double-counted.
4. Add a minimal, **fully sanitized** fixture test in `crates/frog-token-usage-core/tests/`:
   - Never include real API keys, bearer tokens, emails, usernames, or real workspace paths.
   - The `fixtures_contain_no_secrets_or_personal_paths` test runs on every PR and rejects unsanitized strings.
5. Verify before opening a PR:

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
