# frog-token-usage

Reads the session files that AI coding agents keep on your machine. Reports how many tokens each agent and model used per hour, and what those tokens cost at public API list prices.

It is a Rust library (`frog-token-usage-core`) and a command-line tool (`frog-token-usage`). It makes no network requests and does not modify the agents' files. It is developed on Linux, and CI runs the tests on Linux and macOS. Windows is untested.

## What it reads

| Id | Agent | Default location | Override |
| --- | --- | --- | --- |
| `claude` | Claude Code | `~/.claude/projects/**/*.jsonl` | `CLAUDE_CONFIG_DIR` |
| `codex` | Codex | `~/.codex/sessions`, `~/.codex/archived_sessions` (`*.jsonl`, `*.jsonl.zst`, `*.jsonl.zstd`) | `CODEX_HOME` |
| `agy` | Antigravity | `~/.gemini/antigravity-cli/conversations`, `~/.gemini/antigravity/conversations` (`*.db`, `*.json`) | none |
| `pi` | Pi | `~/.pi/agent/sessions/**/*.jsonl` | `PI_CODING_AGENT_DIR` |
| `omp` | Oh My Pi (omp) | `~/.omp/agent/sessions/**/*.jsonl` | `PI_CODING_AGENT_DIR` |
| `opencode` | OpenCode | `~/.local/share/opencode/opencode.db`, `~/.local/share/opencode/storage/message/**/*.json` | `OPENCODE_DATA_DIR`, `XDG_DATA_HOME` |
| `hermes` | Hermes Agent | `~/.hermes/state.db` | `HERMES_HOME` |
| `dsh` | DeepSeek Harness | `~/.dsh/sessions/**/session.jsonl`, `session.jsonl.zst`, `*.jsonl.zstd` | `DSH_HOME` |
| `kilo` | Kilo Code | `~/.local/share/kilo/kilo.db`; `ui_messages.json` under `kilocode.kilo-code/tasks` in the VS Code and Cursor global storage | `XDG_DATA_HOME`, `XDG_CONFIG_HOME` |
| `openclaw` | OpenClaw | `~/.openclaw/agents` (`openclaw-agent.sqlite`, `*.jsonl` and their archived copies) | none |

Codex sessions under `~/.openclaw/agents/*/agent/codex-home/sessions` are read as Codex. `PI_CODING_AGENT_DIR` adds `<dir>/sessions` to `omp` if the path contains `.omp`, otherwise to `pi`. Default locations are built from `$HOME`. Other agents are not read.

## What it outputs

One row per UTC hour, agent and model:

- five token counts that do not overlap: `input`, `cache_write`, `cache_read`, `output`, `reasoning`;
- `api_value_micros`: the value in millionths of a US dollar;
- `unpriced_tokens`: tokens of models that have no price;
- `turn_count`, `session_count`, and `active_seconds` (an estimate from the gaps between events).

The library returns these rows with scan diagnostics. The CLI sums them into days, agents and models.

Output contains no prompt text, replies, file names or paths. A model id is copied from the agent's model field, lower-cased, only if it is at most 64 bytes of `a-z 0-9 . _ : / @ [ ] + -`, does not start with `/` or `.` and does not contain `//`. Anything else is reported as `unknown`.

## Install

Requires Rust 1.89 or newer and a C compiler (SQLite is compiled in). The crates are not on crates.io.

```sh
git clone https://github.com/frog-hq/frog-token-usage
cd frog-token-usage
cargo install --locked --path crates/frog-token-usage
```

The clone has a `rust-toolchain.toml`, so a `cargo` installed through rustup builds with the toolchain pinned there and downloads it on first use.

As a library:

```toml
frog-token-usage-core = { git = "https://github.com/frog-hq/frog-token-usage", tag = "v0.5.0" }
```

## Run

```sh
frog-token-usage                       # last 30 days, by agent
frog-token-usage --days 7 --by model   # --by agent | model | day
frog-token-usage --days all --json
frog-token-usage --agent codex
frog-token-usage --tz-offset 480       # days in UTC+8; the default is UTC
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

`Active Days` is the number of days with usage out of the days in the window. `Cache Hit` is `cache_read` divided by `input + cache_write + cache_read`. `Rhythm` has one mark per day, taller for a day with more value.

`--days` takes 1 to 3650 or `all`. `—` means the model has no price. `--json` prints the day, agent and model totals, the diagnostics and the scan progress. It does not print the hourly rows.

Without `--cache` every file is read on every run and nothing is kept between runs. `--cache <file>` stores what was parsed from each file in a SQLite file (mode `0600`) and reads only new or changed files next time. Give it a path of its own: a file that is not this tool's cache is refused and left unchanged. `--budget-ms <n>` (needs `--cache`) stops starting new files after `n` milliseconds. The report then covers only the most recent hours and says so. The next run continues.

## How tokens are counted

- An event is counted in the hour of its own timestamp. Without one it takes the previous timestamp in the same file or session. If there is none, it is dropped and counted in the diagnostics. File modification times are not used.
- An event dated 1970 or earlier, or more than 48 hours after the time of the scan, is dropped and counted in the diagnostics.
- Hermes stores totals per session, so a whole session is counted in the hour it started.
- Claude Code writes several lines per reply. Lines with the same message id and request id count once, with the largest usage.
- Codex writes running totals. The differences between consecutive totals are counted.
- An event found in several files is counted once. This covers resumed or archived sessions, hard links, a Pi or omp session forked with `/fork`, a directory listed under both Pi and omp, and OpenClaw's copy of a Codex turn.
- Where a store reports cached input inside input, or reasoning inside output, the part is subtracted so the five counts do not overlap.

## How value is computed

Prices are compiled into the library: 315 models, generated from LiteLLM's `model_prices_and_context_window.json` at the commit in `pricing/SOURCE.json` (2026-12-04). Nothing is downloaded at run time.

- A model is priced only if its id equals a table row after normalization. Normalization lower-cases the id and removes the provider prefix (everything up to the last `/`), an `@version` pin, a trailing date (`-YYYYMMDD` or `-YYYY-MM-DD`) and the suffixes `thinking`, `low`, `medium`, `high` and `xhigh`. `.` and `-` are treated alike. There is no fallback to a similar model.
- The trailing date is kept, in the report too, when LiteLLM prices the dated id differently from the undated one. In this snapshot those are `gpt-4o-2024-05-13`, `qwen3-coder-flash-2025-07-28` and `qwen3-coder-plus-2025-07-22`.
- A row is the price LiteLLM lists under the model's own vendor (`anthropic`, `openai`, `gemini`, `xai`, `deepseek`, `moonshot`, `zai`, `minimax`), else under `dashscope` or `mistral`, else under `openrouter`. Cloud resellers are not used. A model whose entries under that provider disagree has no row.
- Value = input × input price + cache write × cache-write price + cache read × cache-read price + (output + reasoning) × output price, rounded per event to a millionth of a dollar.
- Claude Code records which cache writes have a one-hour lifetime. Those are priced at LiteLLM's one-hour rate; they stay inside the `cache_write` count. For the other agents every cache write is priced at the five-minute rate.
- A model without a row is unpriced. Its tokens are reported in `unpriced_tokens` and add no value. Exception: if the agent's store recorded a cost for the event, that cost is used, and the diagnostics say how much of the total comes from such costs.
- Ids ending in `:free` or starting with `ollama/`, `lmstudio/` or `local/` have value zero and are not reported as unpriced.

The value is a list-price estimate, not a bill. It is too low where a provider charges more than its base price: long-context surcharges and priority tiers are ignored, and a model priced only in context-size tiers takes its lowest tier. Batch and flex discounts are ignored too. Where LiteLLM lists no cache price, the input price is used.

## Files and limits

- Agent files are opened read-only. SQLite databases are opened with `mode=ro&immutable=1`.
- A database with a non-empty write-ahead log is copied, with the log, into a private directory under the system temporary directory, read there, and the copy is removed. A scan that is killed can leave a `frog-token-usage-*` directory there; a later scan removes it once it is a day old.
- Symlinks below a data directory are not followed.
- Limits: the newest 25,000 files per agent; 512 MiB per file; 16 GiB per SQLite database, or 512 MiB together with its log when the log is not empty; 4 MiB per JSONL line; 128 MiB decoded per zstd stream. An event with a token count above 100,000,000,000 is dropped.
- What these rules skip is counted per agent and reason in the diagnostics, and the CLI prints a `Skipped — …` line. A usage line or database row that is not valid JSON and a line that is not UTF-8 are counted there too. Lines that are not usage events are not counted.
- The cache file holds, per scanned file, its device and inode numbers, size, modification time and parsed events: hashed session and message ids, token counts, timestamps and model ids.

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

`hour_utc` is hours since the Unix epoch. `scan_with_cache` takes a `ScanCache` (in memory) and `scan_budgeted` any `ScanStore`, for example `SqliteScanStore::open(path)`; both skip files whose size and modification time are unchanged.

`scan_budgeted` stops starting new files at `ScanBudget::parse_deadline` and reads newest files first. While `progress.complete` is false, `output.hourly` holds only rows from `progress.sealed_from_hour` onward: two hours after the hour in which the newest unread file was modified. Those rows equal the rows of a complete scan as long as no unread file holds events later than its own modification time. Call again to continue.

The serialized rows are the contract between releases; `SCHEMA_VERSION` names their shape. `cargo doc --open -p frog-token-usage-core` has the rest.

## What it does not do

- It does not send anything anywhere.
- It does not know what you paid. Subscriptions and discounts are not considered.
- It does not keep history. Usage in files an agent has deleted is no longer counted.
- It does not read agents other than the ten above.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo run --locked -p xtask -- pricing --check
```

See `CONTRIBUTING.md`, `SECURITY.md` and `CHANGELOG.md`.

## License

MIT or Apache-2.0, at your option (`LICENSE-MIT`, `LICENSE-APACHE`). The price data comes from LiteLLM (MIT, `pricing/LICENSE-LITELLM`). One query of the Hermes parser is adapted from tokscale (MIT, `licenses/LICENSE-TOKSCALE`). `NOTICE` has the details.
