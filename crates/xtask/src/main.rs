mod decimal;
#[allow(dead_code)]
#[path = "../../frog-token-usage-core/src/model_id.rs"]
mod model_id;
mod pricing;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "Usage: xtask pricing reduce <raw-litellm.json> | xtask pricing generate | xtask pricing --check";
const SOURCE: &str = "pricing/SOURCE.json";
const REDUCED: &str = "pricing/litellm-reduced.json";
const GENERATED: &str = "crates/frog-token-usage-core/src/pricing_table.generated.rs";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let outcome = match args.as_slice() {
        ["pricing", "reduce", raw] => reduce(Path::new(raw)),
        ["pricing", "generate"] => generate(),
        ["pricing", "--check"] => check(),
        _ => Err(USAGE.to_string()),
    };
    match outcome {
        Ok(message) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("xtask: {message}");
            ExitCode::FAILURE
        }
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(relative: &str) -> Result<String, String> {
    fs::read_to_string(workspace_root().join(relative)).map_err(|e| format!("{relative}: {e}"))
}

fn write(relative: &str, content: &str) -> Result<(), String> {
    fs::write(workspace_root().join(relative), content).map_err(|e| format!("{relative}: {e}"))
}

fn reduce(raw_path: &Path) -> Result<String, String> {
    let raw = fs::read_to_string(raw_path).map_err(|e| format!("{}: {e}", raw_path.display()))?;
    let reduction = pricing::reduce(&raw)?;
    write(REDUCED, &pricing::render_reduced(&reduction.entries))?;
    Ok(format!(
        "{REDUCED}: kept {} of {} entries",
        reduction.entries.len(),
        reduction.raw_entries
    ))
}

struct Rendered {
    reduced: String,
    canonical_reduced: String,
    table: pricing::Table,
    source: String,
}

fn source_field(source: &serde_json::Value, field: &str) -> Result<String, String> {
    source
        .get(field)
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("{SOURCE}: missing `{field}`"))
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn snapshot_date(commit_date: &str) -> Result<&str, String> {
    let date = commit_date.get(..10).unwrap_or("");
    let shape_ok = commit_date.ends_with('Z')
        && date.bytes().enumerate().all(|(index, b)| match index {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        })
        && date.len() == 10;
    if shape_ok {
        Ok(date)
    } else {
        Err(format!(
            "{SOURCE}: commit_date `{commit_date}` is not a UTC RFC 3339 time"
        ))
    }
}

fn render() -> Result<Rendered, String> {
    let source: serde_json::Value =
        serde_json::from_str(&read(SOURCE)?).map_err(|e| format!("{SOURCE}: {e}"))?;
    let commit = source_field(&source, "commit")?;
    let commit_date = source_field(&source, "commit_date")?;
    let sha256 = source_field(&source, "sha256")?;
    if !is_hex(&commit, 40) || !is_hex(&sha256, 64) {
        return Err(format!(
            "{SOURCE}: commit must be a full 40-digit sha and sha256 64 hex digits"
        ));
    }
    let reduced = read(REDUCED)?;
    let entries = pricing::parse_reduced(&reduced)?;
    let table = pricing::select(&entries)?;
    Ok(Rendered {
        canonical_reduced: pricing::render_reduced(&entries),
        source: pricing::render_table(&table, &commit, snapshot_date(&commit_date)?),
        reduced,
        table,
    })
}

fn summary(rendered: &Rendered) -> String {
    format!(
        "{GENERATED}: {} rates, {} omitted for conflicting rates",
        rendered.table.rows.len(),
        rendered.table.conflicts.len()
    )
}

fn generate() -> Result<String, String> {
    let rendered = render()?;
    write(GENERATED, &rendered.source)?;
    Ok(summary(&rendered))
}

fn check() -> Result<String, String> {
    let rendered = render()?;
    if rendered.reduced != rendered.canonical_reduced {
        return Err(format!(
            "{REDUCED} is not in the form `xtask pricing reduce` writes; regenerate it from the pinned file (pricing/fetch.sh)"
        ));
    }
    if read(GENERATED)? != rendered.source {
        return Err(format!(
            "{GENERATED} does not match {REDUCED} and {SOURCE}; run `cargo run -p xtask -- pricing generate`"
        ));
    }
    Ok(format!("{} (up to date)", summary(&rendered)))
}
