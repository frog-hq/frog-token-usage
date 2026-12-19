# frog-token-usage

Reads the session files that AI coding agents keep on your machine. Reports how many tokens each agent and model used per hour, and what those tokens cost at public API list prices.

It is a Rust library (`frog-token-usage-core`) and a command-line tool (`frog-token-usage`). It makes no network requests and does not modify the agents' files. Linux and macOS; Windows is untested.

## What it reads

| Id | Agent | Default location | Override |
| --- | --- | --- | --- |
| `claude` | Claude Code | `~/.claude/projects`, `~/.config/claude/projects` (`*.jsonl`) | `CLAUDE_CONFIG_DIR`, `XDG_CONFIG_HOME` |
| `codex` | Codex | `~/.codex/sessions`, `~/.codex/archived_sessions` (`*.jsonl`, `*.jsonl.zst`, `*.jsonl.zstd`) | `CODEX_HOME` |
| `agy` | Antigravity | `~/.gemini/antigravity-cli/conversations`, `~/.gemini/antigravity/conversations` (`*.db`, `*.json`) | none |
| `pi` | Pi | `~/.pi/agent/sessions` (`*.jsonl`) | `PI_CODING_AGENT_DIR` |
| `omp` | omp | `~/.omp/agent/sessions` (`*.jsonl`) | `PI_CODING_AGENT_DIR` |
| `opencode` | OpenCode | `~/.local/share/opencode/opencode.db`, `~/.local/share/opencode/storage/message` (`*.json`) | `OPENCODE_DATA_DIR`, `XDG_DATA_HOME` |
| `hermes` | Hermes Agent | `~/.hermes/state.db` | `HERMES_HOME` |
| `dsh` | DeepSeek Harness | `~/.dsh/sessions` (`session.jsonl`, `session.jsonl.zst`, `*.jsonl.zstd`) | `DSH_HOME` |
| `kilo` | Kilo Code | `~/.local/share/kilo/kilo.db`, `~/.config/Code/User/globalStorage/kilocode.kilo-code/tasks`, `~/.config/Cursor/User/globalStorage/kilocode.kilo-code/tasks`, `~/Library/Application Support/Code/User/globalStorage/kilocode.kilo-code/tasks`, `~/Library/Application Support/Cursor/User/globalStorage/kilocode.kilo-code/tasks` (`ui_messages.json`) | `XDG_DATA_HOME`, `XDG_CONFIG_HOME` |
| `openclaw` | OpenClaw | `~/.openclaw/agents` (`openclaw-agent.sqlite`, `*.jsonl` and their archived copies) | none |

Every location in a row is read, a variable in `Override` adds its location to the default ones, and a store found twice is counted once. Claude Code, Codex, Pi and omp are also read from the profiles kept beside the default directory in the home directory, `~/.claude-*/projects`, `~/.codex-*/sessions`, `~/.codex-*/archived_sessions`, `~/.pi-*/agent/sessions` and `~/.omp-*/agent/sessions`; a symbolic link there is not followed.

Other agents are not read.

## What it outputs

One row per UTC hour, agent and model:

- five token counts that do not overlap: `input`, `cache_write`, `cache_read`, `output`, `reasoning`;
- `api_value_micros`: the value in millionths of a US dollar;
- `unpriced_tokens`: tokens of models that have no price;
- `turn_count`, `session_count` and `active_seconds`.

The output contains no prompt text, replies, file names or paths.

## Install

Requires Rust 1.89 or newer and a C compiler. The crates are not on crates.io.

```sh
git clone https://github.com/frog-hq/frog-token-usage
cd frog-token-usage
cargo install --locked --path crates/frog-token-usage
```

As a library:

```toml
frog-token-usage-core = { git = "https://github.com/frog-hq/frog-token-usage", tag = "v0.6.1" }
```

## Run

```sh
frog-token-usage                       # last 30 days, by agent
frog-token-usage --days 7 --by model   # --by agent | model | day
frog-token-usage --days all --json
frog-token-usage --agent codex
frog-token-usage --root codex=/work/.codex   # also read a second home of an agent; repeatable
frog-token-usage --tz-offset 480       # days in UTC+8; the default is UTC
frog-token-usage --cache usage.db      # read only new or changed files next time
```

```text
  Token Usage · Last 7d

  API Value     $0.32             Total Tokens   547.4K
  Active Days   2/7d              Cache Hit      92.6%

  Rhythm  ····▄█·

  Model                           Input    Cache R     Output    API Value
  gpt-5.4                         30.0K     120.0K       4.0K        $0.17
  claude-sonnet-4-6                1.2K     380.0K       2.5K        $0.16
  my-local-model                   9.0K          0        700            —
```

`—` means the model has no price.

## How the numbers are made

- An event is counted in the hour of its own timestamp, once, even if it appears in several files.
- Prices are compiled in from a pinned LiteLLM snapshot. Nothing is downloaded at run time.
- A model is priced only when its id matches a row of that table. There is no fallback to a similar model: an unknown model is unpriced and its tokens are reported as `unpriced_tokens`.
- The value is a list-price estimate, not a bill. Subscriptions, discounts and surcharges are not considered.
- What a scan drops (oversized files, lines it cannot decode, events without a usable time) is counted per agent and reason in the diagnostics.

`docs/reference.md` has the exact rules: deduplication per agent, id normalization, the value formula, limits, the cache file and budgeted scans.

## Library

```rust,no_run
use frog_token_usage_core::{scan, ScanConfig, ScanError};

fn main() -> Result<(), ScanError> {
    let output = scan(&ScanConfig::from_environment())?;
    for row in &output.hourly {
        println!("{} {} {} {}", row.hour_utc, row.agent.slug(), row.model, row.api_value_micros);
    }
    Ok(())
}
```

`hour_utc` is hours since the Unix epoch. `scan_with_cache` and `scan_budgeted` skip files that have not changed. The serialized rows are the contract between releases; `SCHEMA_VERSION` names their shape and the rule that makes their key, and rows of different versions must not be merged. `COUNTING_REVISION` rises when a release counts the same files differently; an application that stores rows then scans again (`docs/reference.md`).

## What it does not do

- It does not send anything anywhere.
- It does not know what you paid.
- It does not keep history. Usage in files an agent has deleted is no longer counted.
- It does not read agents other than those in the table above.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo run --locked -p xtask -- pricing --check
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps -p frog-token-usage-core
```

`CONTRIBUTING.md` explains how to add an agent, fix a parser and update the prices.

## Related

- **[Frog](https://usefrog.app)** — Run Claude Code, Codex, Gemini CLI, Antigravity CLI, OpenCode, and any CLI coding agent on your own machine over SSH, and view synced hourly token rollups and live quota windows from iOS, Android, or the browser (`frog usage` · [Token usage docs](https://usefrog.app/docs/usage)).
- **[`frog-hq/frog-token-limits`](https://github.com/frog-hq/frog-token-limits)** — Read-only subscription rate-limit, quota-window, reset-timer, and gateway balance probe for AI coding agents.
- **[`frog-hq/frog-releases`](https://github.com/frog-hq/frog-releases)** — Signed `frog` CLI and host releases (`curl -fsSL https://usefrog.app/install | sh`).

## License

MIT or Apache-2.0, at your option. Third-party notices are in `NOTICE`.
