#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Strings the privacy tests plant in synthetic stores. They are removed from
/// a file before it is checked; nothing else is exempt.
const PLANTED_MARKERS: [&str; 2] = ["/home/alice/secret-proj", "sk-ant-api03-PLANTEDKEY"];

const KEY_PREFIXES: [(&str, usize); 10] = [
    ("sk-", 16),
    ("ghp_", 16),
    ("gho_", 16),
    ("github_pat_", 16),
    ("AKIA", 16),
    ("xoxa-", 8),
    ("xoxb-", 8),
    ("xoxp-", 8),
    ("xoxr-", 8),
    ("xoxs-", 8),
];
const HOME_PREFIXES: [&str; 4] = ["/home/", "/Users/", "/root/", "\\Users\\"];
const LITERALS: [&str; 2] = [concat!("-----", "BEGIN"), concat!(".ts", ".net")];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn files_in_git(root: &Path) -> Vec<PathBuf> {
    let listed = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .expect("`git ls-files` lists the files this test reads; git must be on PATH");
    assert!(
        listed.status.success(),
        "git ls-files failed: {}",
        String::from_utf8_lossy(&listed.stderr)
    );
    listed
        .stdout
        .split(|&b| b == 0)
        .filter(|name| !name.is_empty())
        .map(|name| root.join(String::from_utf8_lossy(name).as_ref()))
        .collect()
}

fn files_outside_git(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            let name = entry.file_name();
            if path.is_dir() {
                if name != "target" && !name.to_string_lossy().starts_with('.') {
                    stack.push(path);
                }
            } else {
                files.push(path);
            }
        }
    }
    files
}

fn is_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn occurrences<'a>(text: &'a str, needle: &'a str) -> impl Iterator<Item = usize> + 'a {
    text.match_indices(needle).map(|(at, _)| at)
}

fn key_like(text: &str) -> Option<&'static str> {
    let bytes = text.as_bytes();
    for (prefix, min_body) in KEY_PREFIXES {
        for at in occurrences(text, prefix) {
            let starts_a_token = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
            let body = bytes[at + prefix.len()..]
                .iter()
                .take_while(|&&b| is_key_byte(b))
                .count();
            if starts_a_token && body >= min_body {
                return Some(prefix);
            }
        }
    }
    None
}

fn home_directory(text: &str) -> Option<&'static str> {
    let bytes = text.as_bytes();
    HOME_PREFIXES.into_iter().find(|prefix| {
        occurrences(text, prefix).any(|at| {
            bytes
                .get(at + prefix.len())
                .is_some_and(u8::is_ascii_alphanumeric)
        })
    })
}

fn is_private_address(octets: [u8; 4]) -> bool {
    match octets {
        [10, ..] | [192, 168, ..] => true,
        [172, second, ..] => (16..=31).contains(&second),
        [100, second, ..] => (64..=127).contains(&second),
        _ => false,
    }
}

fn private_address(text: &str) -> Option<String> {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .filter_map(|token| {
            let parts: Vec<&str> = token.trim_matches('.').split('.').collect();
            let octets: Vec<u8> = parts.iter().filter_map(|part| part.parse().ok()).collect();
            <[u8; 4]>::try_from(octets)
                .ok()
                .filter(|_| parts.len() == 4)
        })
        .find(|&octets| is_private_address(octets))
        .map(|octets| format!("{}.{}.x.x", octets[0], octets[1]))
}

fn email_address(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let is_local = |b: u8| b.is_ascii_alphanumeric() || b"._%+-".contains(&b);
    let is_domain = |b: u8| b.is_ascii_alphanumeric() || b == b'.' || b == b'-';
    for at in occurrences(text, "@") {
        let local = bytes[..at]
            .iter()
            .rev()
            .take_while(|&&b| is_local(b))
            .count();
        let domain_len = bytes[at + 1..]
            .iter()
            .take_while(|&&b| is_domain(b))
            .count();
        let domain = text[at + 1..at + 1 + domain_len].trim_end_matches('.');
        let Some((_, top_level)) = domain.rsplit_once('.') else {
            continue;
        };
        let is_address =
            local > 0 && top_level.len() >= 2 && top_level.bytes().all(|b| b.is_ascii_alphabetic());
        if is_address && !domain.starts_with("example.") {
            return Some(format!("an address at {domain}"));
        }
    }
    None
}

fn findings(text: &str) -> Vec<String> {
    let mut text = text.to_string();
    for marker in PLANTED_MARKERS {
        text = text.replace(marker, "");
    }
    let mut found = Vec::new();
    if let Some(prefix) = key_like(&text) {
        found.push(format!("something shaped like a key (`{prefix}…`)"));
    }
    if let Some(prefix) = home_directory(&text) {
        found.push(format!("a home directory (`{prefix}…`)"));
    }
    if let Some(address) = private_address(&text) {
        found.push(format!("a private network address ({address})"));
    }
    if let Some(address) = email_address(&text) {
        found.push(address);
    }
    for literal in LITERALS {
        if text.contains(literal) {
            found.push(format!("`{literal}`"));
        }
    }
    found
}

#[test]
fn checker_finds_what_it_is_meant_to_find_and_passes_the_planted_markers() {
    let join = |parts: &[&str]| parts.concat();
    let caught = [
        join(&["key = sk", "-proj-", "abcdefghijklmnop0123"]),
        join(&["gh", "p_", "abcdefghijklmnop0123"]),
        join(&["AK", "IA", "ABCDEFGHIJKLMNOP"]),
        join(&["xo", "xb-", "12345678-abcdef"]),
        join(&["-----", "BEGIN OPENSSH PRIVATE KEY-----"]),
        join(&["cwd: /ho", "me/", "someone/project"]),
        join(&["/Us", "ers/", "someone"]),
        join(&["C:\\Us", "ers\\", "someone"]),
        join(&["host 10", ".1.2.3 port 22"]),
        join(&["reached at 10", ".1.2.3."]),
        join(&["192", ".168.1.20"]),
        join(&["172", ".20.0.4"]),
        join(&["100", ".100.5.6"]),
        join(&["box.tail1234", ".ts", ".net"]),
        join(&["someone", "@", "corp.example-mail.io"]),
    ];
    for text in &caught {
        assert_eq!(findings(text).len(), 1, "{text}");
    }
    let passed = [
        "task-1 disk-usage risk-assessment-of-everything",
        "alice@example.com bob@example.org",
        "claude-3-5-sonnet@20240620 x @ 1..=2",
        "version 1.100.1, 0.10.9 and 172.15.0.1; 8.8.8.8; 1.2.3.4.5",
        "~/.claude/projects and /home/<user>",
        "PLANTED /home/alice/secret-proj/src and sk-ant-api03-PLANTEDKEY-hunter2",
    ];
    for text in passed {
        assert_eq!(findings(text), Vec::<String>::new(), "{text}");
    }
}

#[test]
fn files_in_the_repository_hold_no_keys_addresses_or_personal_paths() {
    let root = repo_root();
    let files = if root.join(".git").exists() {
        files_in_git(&root)
    } else {
        files_outside_git(&root)
    };
    assert!(files.len() > 20, "{} files found", files.len());
    let mut checked = 0usize;
    for file in files {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        checked += 1;
        let found = findings(&text);
        assert!(
            found.is_empty(),
            "{} holds {}. Fixtures use invented values; a planted test marker has to be one of PLANTED_MARKERS in tests/repository.rs.",
            file.display(),
            found.join(" and ")
        );
    }
    assert!(checked > 20, "{checked} files read");
}
