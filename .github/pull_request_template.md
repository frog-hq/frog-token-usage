What this changes:

How it was tested:

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --locked --workspace --all-targets -- -D warnings`
- [ ] `cargo test --locked --workspace`
- [ ] `cargo run --locked -p xtask -- pricing --check`
- [ ] `RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps -p frog-token-usage-core`
- [ ] Every fixture is synthetic: no real transcripts, prompts, paths, user names, session ids or keys.
- [ ] `CHANGELOG.md` has a line in its topmost section if behaviour or the public API changed.
