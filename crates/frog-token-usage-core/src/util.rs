use rusqlite::{Connection, OpenFlags};
use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

#[must_use]
pub fn hex_encode(bytes: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(LUT[usize::from(b >> 4)]));
        out.push(char::from(LUT[usize::from(b & 0x0F)]));
    }
    out
}

#[must_use]
pub fn format_day_index(day_index: i64) -> String {
    let z = day_index + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

#[must_use]
pub fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || !(-9_999..=99_999).contains(&year)
    {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + (doe as i64) - 719_468)
}

#[must_use]
pub fn parse_timestamp_ms(val: &serde_json::Value) -> Option<i64> {
    match val {
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                normalize_epoch_to_ms(i)
            } else {
                n.as_f64().and_then(|f| {
                    if !f.is_finite() || f <= 0.0 {
                        None
                    } else if f < 1e11 {
                        Some((f * 1_000.0) as i64)
                    } else {
                        normalize_epoch_to_ms(f as i64)
                    }
                })
            }
        }
        serde_json::Value::String(s) => parse_timestamp_str(s),
        _ => None,
    }
}

#[must_use]
pub fn normalize_epoch_to_ms(raw: i64) -> Option<i64> {
    if raw <= 0 {
        None
    } else if raw < 100_000_000_000 {
        Some(raw.saturating_mul(1_000))
    } else if raw < 100_000_000_000_000 {
        Some(raw)
    } else if raw < 100_000_000_000_000_000 {
        Some(raw / 1_000)
    } else {
        Some(raw / 1_000_000)
    }
}

#[must_use]
pub fn parse_timestamp_str(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(num) = s.parse::<i64>() {
        if s.len() >= 9 && !s.contains('-') {
            return normalize_epoch_to_ms(num);
        }
    }
    if let Ok(num) = s.parse::<f64>() {
        if !s.contains('-') && num.is_finite() && num > 1e8 {
            return if num < 1e11 {
                Some((num * 1_000.0) as i64)
            } else {
                normalize_epoch_to_ms(num as i64)
            };
        }
    }
    parse_rfc3339_ms(s)
}

#[must_use]
pub fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = s.get(0..4)?.parse::<i64>().ok()?;
    let month = s.get(5..7)?.parse::<u32>().ok()?;
    let day = s.get(8..10)?.parse::<u32>().ok()?;
    let days = days_from_civil(year, month, day)?;

    if bytes.len() == 10 {
        return Some(days.saturating_mul(86_400_000));
    }
    let sep = bytes[10];
    if sep != b'T' && sep != b't' && sep != b' ' {
        return None;
    }
    let rest = s.get(11..)?;
    if rest.len() < 8 || rest.as_bytes()[2] != b':' || rest.as_bytes()[5] != b':' {
        return None;
    }
    let hour = rest.get(0..2)?.parse::<i64>().ok()?;
    let minute = rest.get(3..5)?.parse::<i64>().ok()?;
    let second = rest.get(6..8)?.parse::<i64>().ok()?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }

    let mut tail = rest.get(8..)?;
    let mut millis = 0i64;
    if let Some(after_dot) = tail.strip_prefix('.') {
        let digits_len = after_dot
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
        let frac = after_dot.get(0..digits_len)?;
        let mut ms_acc = 0i64;
        for i in 0..3 {
            ms_acc *= 10;
            if let Some(&b) = frac.as_bytes().get(i) {
                ms_acc += i64::from(b - b'0');
            }
        }
        millis = ms_acc;
        tail = after_dot.get(digits_len..)?;
    }

    let tz_offset_ms: i64 = if tail.is_empty() || tail == "Z" || tail == "z" {
        0
    } else if tail.starts_with('+') || tail.starts_with('-') {
        let sign = if tail.starts_with('-') { -1i64 } else { 1i64 };
        let tz_body = tail.get(1..)?;
        let (tz_h, tz_m) = if let Some((h_s, m_s)) = tz_body.split_once(':') {
            (h_s.parse::<i64>().ok()?, m_s.parse::<i64>().ok()?)
        } else if tz_body.len() == 4 {
            (
                tz_body.get(0..2)?.parse::<i64>().ok()?,
                tz_body.get(2..4)?.parse::<i64>().ok()?,
            )
        } else if tz_body.len() == 2 {
            (tz_body.parse::<i64>().ok()?, 0)
        } else {
            return None;
        };
        sign * (tz_h * 3_600_000 + tz_m * 60_000)
    } else {
        return None;
    };

    let utc_ms = days
        .saturating_mul(86_400_000)
        .saturating_add(hour * 3_600_000)
        .saturating_add(minute * 60_000)
        .saturating_add(second * 1_000)
        .saturating_add(millis)
        .saturating_sub(tz_offset_ms);
    Some(utc_ms)
}

#[must_use]
pub fn file_mtime_ms(meta: &Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0))
}

#[derive(Debug)]
pub struct DiscoveredFile {
    pub path: PathBuf,
    pub metadata: Metadata,
}

pub fn walk_regular_files<F>(
    roots: &[PathBuf],
    max_files: usize,
    max_file_bytes: u64,
    predicate: F,
) -> (Vec<DiscoveredFile>, u64)
where
    F: Fn(&Path) -> bool,
{
    let mut found = Vec::new();
    let mut skipped = 0u64;
    let mut stack: Vec<PathBuf> = roots.iter().rev().cloned().collect();

    while let Some(dir) = stack.pop() {
        let Ok(sym_meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if sym_meta.file_type().is_symlink() {
            skipped = skipped.saturating_add(1);
            continue;
        }
        if sym_meta.is_file() {
            if sym_meta.len() <= max_file_bytes && predicate(&dir) {
                found.push(DiscoveredFile {
                    path: dir,
                    metadata: sym_meta,
                });
            } else if sym_meta.len() > max_file_bytes {
                skipped = skipped.saturating_add(1);
            }
            continue;
        }
        if !sym_meta.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut subdirs = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                skipped = skipped.saturating_add(1);
                continue;
            }
            if meta.is_dir() {
                subdirs.push(path);
            } else if meta.is_file() {
                if !predicate(&path) {
                    continue;
                }
                if meta.len() > max_file_bytes {
                    skipped = skipped.saturating_add(1);
                    continue;
                }
                found.push(DiscoveredFile {
                    path,
                    metadata: meta,
                });
            }
        }
        subdirs.sort();
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }

    if found.len() > max_files {
        found.sort_by(|a, b| {
            file_mtime_ms(&b.metadata)
                .cmp(&file_mtime_ms(&a.metadata))
                .then_with(|| a.path.cmp(&b.path))
        });
        let dropped = (found.len() - max_files) as u64;
        skipped = skipped.saturating_add(dropped);
        found.truncate(max_files);
    }

    (found, skipped)
}

pub fn for_each_complete_jsonl_line<F>(
    path: &Path,
    max_line_bytes: usize,
    max_zstd_decoded: usize,
    mut on_line: F,
) -> io::Result<()>
where
    F: FnMut(usize, &str),
{
    let mut file = File::open(path)?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic)?;
    let mut file = File::open(path)?;

    if n == 4 && magic == ZSTD_MAGIC {
        let decoder = ruzstd::decoding::StreamingDecoder::new(&mut file)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let limited = decoder.take(max_zstd_decoded as u64);
        read_lines_from_reader(BufReader::new(limited), max_line_bytes, false, &mut on_line)
    } else {
        read_lines_from_reader(BufReader::new(file), max_line_bytes, true, &mut on_line)
    }
}

fn read_lines_from_reader<R, F>(
    mut reader: R,
    max_line_bytes: usize,
    require_trailing_newline: bool,
    on_line: &mut F,
) -> io::Result<()>
where
    R: BufRead,
    F: FnMut(usize, &str),
{
    let mut buf = Vec::with_capacity(4096);
    let mut idx = 0usize;
    loop {
        buf.clear();
        let bytes_read = reader
            .by_ref()
            .take((max_line_bytes + 1) as u64)
            .read_until(b'\n', &mut buf)?;
        if bytes_read == 0 {
            break;
        }
        if buf.len() > max_line_bytes && !buf.ends_with(b"\n") {
            let mut discard = [0u8; 8192];
            loop {
                let d = reader.read(&mut discard)?;
                if d == 0 || discard[..d].contains(&b'\n') {
                    break;
                }
            }
            idx = idx.saturating_add(1);
            continue;
        }
        if require_trailing_newline && !buf.ends_with(b"\n") {
            let trimmed = String::from_utf8_lossy(&buf);
            let t = trimmed.trim();
            if !t.ends_with('}') {
                break;
            }
        }
        if let Ok(line) = std::str::from_utf8(&buf) {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                on_line(idx, trimmed);
            }
        }
        idx = idx.saturating_add(1);
    }
    Ok(())
}

pub fn decode_zstd_slice(compressed: &[u8], max_decoded: usize) -> Option<Vec<u8>> {
    let mut cursor = io::Cursor::new(compressed);
    let decoder = ruzstd::decoding::StreamingDecoder::new(&mut cursor).ok()?;
    let mut out = Vec::new();
    decoder.take((max_decoded + 1) as u64).read_to_end(&mut out).ok()?;
    if out.len() > max_decoded {
        return None;
    }
    Some(out)
}

pub fn open_readonly_sqlite(path: &Path) -> Option<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(250));
    let _ = conn.query_row("PRAGMA query_only = ON;", [], |_| Ok(()));
    Some(conn)
}

pub fn sqlite_table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        [table],
        |_| Ok(()),
    )
    .is_ok()
}

#[must_use]
pub fn json_u64(v: &serde_json::Value, key: &str) -> u64 {
    v.get(key)
        .and_then(|x| {
            x.as_u64()
                .or_else(|| x.as_i64().and_then(|i| u64::try_from(i.max(0)).ok()))
                .or_else(|| x.as_f64().map(|f| if f > 0.0 { f as u64 } else { 0 }))
        })
        .unwrap_or(0)
}

#[must_use]
pub fn cost_usd_to_micros(val: f64) -> Option<u64> {
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    let micros = (val * 1_000_000.0 + 0.5) as u64;
    if micros > 0 {
        Some(micros)
    } else {
        None
    }
}
