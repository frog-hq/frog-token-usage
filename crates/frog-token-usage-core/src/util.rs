use crate::model::{SkipCounts, SkipReason};
use rusqlite::{Connection, OpenFlags};
use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
use sha2::{Digest, Sha256};
use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

const OPAQUE_ID_BYTES: usize = 16;

#[must_use]
pub(crate) fn opaque_id(domain: &str, raw: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update([0u8]);
    hasher.update(raw.as_bytes());
    hex_encode(&hasher.finalize()[..OPAQUE_ID_BYTES])
}

#[must_use]
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(LUT[usize::from(b >> 4)]));
        out.push(char::from(LUT[usize::from(b & 0x0F)]));
    }
    out
}

const DAY_INDEX_MIN: i64 = -4_371_588;
const DAY_INDEX_MAX: i64 = 35_804_721;

/// The date `YYYY-MM-DD` of a day counted from 1970-01-01, as in
/// [`crate::DailyPoint::date`]. `hour_utc / 24` of a row is such a day in
/// UTC.
#[must_use]
pub fn format_day_index(day_index: i64) -> String {
    let z = day_index.clamp(DAY_INDEX_MIN, DAY_INDEX_MAX) + 719_468;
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
pub(crate) fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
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
pub(crate) fn parse_timestamp_ms(val: &serde_json::Value) -> Option<i64> {
    match val {
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                normalize_epoch_to_ms(i)
            } else {
                n.as_f64().and_then(epoch_float_to_ms)
            }
        }
        serde_json::Value::String(s) => parse_timestamp_str(s),
        _ => None,
    }
}

fn epoch_float_to_ms(f: f64) -> Option<i64> {
    if !f.is_finite() || f <= 0.0 || f >= 9.0e18 {
        None
    } else if f < 1e11 {
        Some((f * 1_000.0) as i64)
    } else {
        normalize_epoch_to_ms(f as i64)
    }
}

#[must_use]
pub(crate) fn normalize_epoch_to_ms(raw: i64) -> Option<i64> {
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
pub(crate) fn parse_timestamp_str(raw: &str) -> Option<i64> {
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
            return epoch_float_to_ms(num);
        }
    }
    parse_rfc3339_ms(s)
}

fn ascii_digits(field: Option<&str>, len: usize) -> Option<i64> {
    let field = field?;
    if field.len() != len || !field.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    field.parse::<i64>().ok()
}

fn parse_tz_offset_ms(tail: &str) -> Option<i64> {
    if tail.is_empty() || tail == "Z" || tail == "z" {
        return Some(0);
    }
    let sign = match tail.as_bytes().first() {
        Some(b'+') => 1i64,
        Some(b'-') => -1i64,
        _ => return None,
    };
    let body = tail.get(1..)?;
    let (hours, minutes) = match body.len() {
        2 => (ascii_digits(Some(body), 2)?, 0),
        4 => (
            ascii_digits(body.get(0..2), 2)?,
            ascii_digits(body.get(2..4), 2)?,
        ),
        5 if body.as_bytes().get(2) == Some(&b':') => (
            ascii_digits(body.get(0..2), 2)?,
            ascii_digits(body.get(3..5), 2)?,
        ),
        _ => return None,
    };
    if hours > 23 || minutes > 59 {
        return None;
    }
    let magnitude = hours
        .checked_mul(3_600_000)?
        .checked_add(minutes.checked_mul(60_000)?)?;
    magnitude.checked_mul(sign)
}

#[must_use]
pub(crate) fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = ascii_digits(s.get(0..4), 4)?;
    let month = u32::try_from(ascii_digits(s.get(5..7), 2)?).ok()?;
    let day = u32::try_from(ascii_digits(s.get(8..10), 2)?).ok()?;
    let day_ms = days_from_civil(year, month, day)?.checked_mul(86_400_000)?;

    if bytes.len() == 10 {
        return Some(day_ms);
    }
    let sep = bytes[10];
    if sep != b'T' && sep != b't' && sep != b' ' {
        return None;
    }
    let rest = s.get(11..)?;
    let rest_bytes = rest.as_bytes();
    if rest_bytes.len() < 8 || rest_bytes[2] != b':' || rest_bytes[5] != b':' {
        return None;
    }
    let hour = ascii_digits(rest.get(0..2), 2)?;
    let minute = ascii_digits(rest.get(3..5), 2)?;
    let second = ascii_digits(rest.get(6..8), 2)?;
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }

    let mut tail = rest.get(8..)?;
    let mut millis = 0i64;
    if let Some(after_dot) = tail.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len == 0 {
            return None;
        }
        let frac = after_dot.get(0..digits_len)?.as_bytes();
        for i in 0..3 {
            let digit = frac.get(i).map_or(0, |b| i64::from(b - b'0'));
            millis = millis * 10 + digit;
        }
        tail = after_dot.get(digits_len..)?;
    }

    let tz_offset_ms = parse_tz_offset_ms(tail)?;

    day_ms
        .checked_add(hour.checked_mul(3_600_000)?)?
        .checked_add(minute.checked_mul(60_000)?)?
        .checked_add(second.checked_mul(1_000)?)?
        .checked_add(millis)?
        .checked_sub(tz_offset_ms)
}

pub(crate) fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[must_use]
pub(crate) fn file_mtime_ms(meta: &Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0))
}

#[derive(Debug)]
pub(crate) struct DiscoveredFile {
    pub(crate) path: PathBuf,
    pub(crate) metadata: Metadata,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WalkLimits {
    pub(crate) max_files: usize,
    pub(crate) max_file_bytes: u64,
    pub(crate) max_sqlite_bytes: u64,
}

impl WalkLimits {
    fn byte_limit(&self, path: &Path) -> Option<u64> {
        if is_sqlite_path(path) {
            Some(self.max_sqlite_bytes)
        } else if is_read_line_by_line(path) {
            None
        } else {
            Some(self.max_file_bytes)
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Discovery {
    pub(crate) files: Vec<DiscoveredFile>,
    pub(crate) skipped: SkipCounts,
}

#[must_use]
pub(crate) fn is_sqlite_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("db") || e.eq_ignore_ascii_case("sqlite"))
}

#[must_use]
pub(crate) fn is_read_line_by_line(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().contains(".jsonl"))
}

fn resolve_roots(roots: &[PathBuf], skipped: &mut SkipCounts) -> Vec<(PathBuf, Metadata)> {
    let mut resolved: Vec<(PathBuf, Metadata)> = Vec::new();
    for root in roots {
        let meta = match fs::symlink_metadata(root) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                skipped.add(SkipReason::Unreadable, 1);
                continue;
            }
        };
        let entry = if meta.file_type().is_symlink() {
            let target = fs::canonicalize(root)
                .and_then(|target| fs::symlink_metadata(&target).map(|meta| (target, meta)));
            match target {
                Ok(entry) => entry,
                Err(_) => {
                    skipped.add(SkipReason::SymlinkRootUnresolved, 1);
                    continue;
                }
            }
        } else {
            (root.clone(), meta)
        };
        if !resolved.iter().any(|known| is_same_file(known, &entry)) {
            resolved.push(entry);
        }
    }
    resolved
}

fn is_same_file(a: &(PathBuf, Metadata), b: &(PathBuf, Metadata)) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.1.dev() == b.1.dev() && a.1.ino() == b.1.ino()
    }
    #[cfg(not(unix))]
    {
        a.0 == b.0
    }
}

pub(crate) fn discover_files<F>(roots: &[PathBuf], limits: WalkLimits, predicate: F) -> Discovery
where
    F: Fn(&Path) -> bool,
{
    let mut skipped = SkipCounts::default();
    let mut found = Vec::new();
    let mut stack: Vec<PathBuf> = Vec::new();

    let mut consider_file = |path: PathBuf, meta: Metadata, skipped: &mut SkipCounts| {
        if !predicate(&path) {
            return;
        }
        if limits
            .byte_limit(&path)
            .is_some_and(|limit| meta.len() > limit)
        {
            skipped.add(SkipReason::FileTooLarge, 1);
            return;
        }
        found.push(DiscoveredFile {
            path,
            metadata: meta,
        });
    };

    for (root, meta) in resolve_roots(roots, &mut skipped).into_iter().rev() {
        if meta.is_dir() {
            stack.push(root);
        } else if meta.is_file() {
            consider_file(root, meta, &mut skipped);
        }
    }

    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            skipped.add(SkipReason::Unreadable, 1);
            continue;
        };
        let mut subdirs = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else {
                skipped.add(SkipReason::Unreadable, 1);
                continue;
            };
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                skipped.add(SkipReason::Unreadable, 1);
                continue;
            };
            if meta.file_type().is_symlink() {
                skipped.add(SkipReason::SymlinkNotFollowed, 1);
            } else if meta.is_dir() {
                subdirs.push(path);
            } else if meta.is_file() {
                consider_file(path, meta, &mut skipped);
            }
        }
        subdirs.sort();
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }

    if found.len() > limits.max_files {
        found.sort_by(|a, b| {
            file_mtime_ms(&b.metadata)
                .cmp(&file_mtime_ms(&a.metadata))
                .then_with(|| a.path.cmp(&b.path))
        });
        let dropped = (found.len() - limits.max_files) as u64;
        skipped.add(SkipReason::OverFileCap, dropped);
        found.truncate(limits.max_files);
    }

    Discovery {
        files: found,
        skipped,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LineScanStats {
    pub(crate) oversize_lines: u64,
    pub(crate) zstd_truncated: bool,
    pub invalid_utf8_lines: u64,
}

pub(crate) fn scan_jsonl_lines<F>(
    path: &Path,
    max_line_bytes: usize,
    max_zstd_decoded: usize,
    mut on_line: F,
) -> io::Result<LineScanStats>
where
    F: FnMut(usize, &str),
{
    let mut reader = BufReader::new(File::open(path)?);
    let is_zstd = reader.fill_buf()?.starts_with(&ZSTD_MAGIC);
    let mut stats = LineScanStats::default();

    if is_zstd {
        let mut decoded = BufReader::new(CappedReader::new(
            ZstdFrames::new(reader),
            max_zstd_decoded as u64,
        ));
        let outcome =
            read_lines_from_reader(&mut decoded, max_line_bytes, &mut stats, &mut on_line);
        let tail = match outcome {
            Ok(tail) => tail,
            Err(_) => {
                stats.zstd_truncated = true;
                None
            }
        };
        if decoded.get_ref().truncated {
            stats.zstd_truncated = true;
        } else if let Some((idx, line)) = tail {
            emit_line(idx, &line, &mut stats, &mut on_line);
        }
    } else {
        let tail = read_lines_from_reader(&mut reader, max_line_bytes, &mut stats, &mut on_line)?;
        if let Some((idx, line)) = tail {
            if serde_json::from_slice::<serde::de::IgnoredAny>(&line).is_ok() {
                emit_line(idx, &line, &mut stats, &mut on_line);
            }
        }
    }
    Ok(stats)
}

type UnterminatedTail = Option<(usize, Vec<u8>)>;

fn emit_line<F>(idx: usize, raw: &[u8], stats: &mut LineScanStats, on_line: &mut F)
where
    F: FnMut(usize, &str),
{
    match std::str::from_utf8(raw) {
        Ok(line) => {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                on_line(idx, trimmed);
            }
        }
        Err(_) => stats.invalid_utf8_lines = stats.invalid_utf8_lines.saturating_add(1),
    }
}

fn read_lines_from_reader<R, F>(
    reader: &mut R,
    max_line_bytes: usize,
    stats: &mut LineScanStats,
    on_line: &mut F,
) -> io::Result<UnterminatedTail>
where
    R: BufRead,
    F: FnMut(usize, &str),
{
    let line_cap = (max_line_bytes as u64).saturating_add(1);
    let mut buf = Vec::with_capacity(4096);
    let mut idx = 0usize;
    loop {
        buf.clear();
        let bytes_read = reader.by_ref().take(line_cap).read_until(b'\n', &mut buf)?;
        if bytes_read == 0 {
            break;
        }
        let terminated = buf.ends_with(b"\n");
        if !terminated && buf.len() > max_line_bytes {
            reader.skip_until(b'\n')?;
            stats.oversize_lines = stats.oversize_lines.saturating_add(1);
            idx = idx.saturating_add(1);
            continue;
        }
        if !terminated {
            return Ok(Some((idx, buf)));
        }
        emit_line(idx, &buf, stats, on_line);
        idx = idx.saturating_add(1);
    }
    Ok(None)
}

struct CappedReader<R> {
    inner: R,
    remaining: u64,
    truncated: bool,
}

impl<R> CappedReader<R> {
    fn new(inner: R, cap: u64) -> Self {
        Self {
            inner,
            remaining: cap,
            truncated: false,
        }
    }
}

impl<R: Read> Read for CappedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            if !self.truncated {
                let mut probe = [0u8; 1];
                self.truncated = self.inner.read(&mut probe)? > 0;
            }
            return Ok(0);
        }
        let want = usize::try_from(self.remaining).map_or(buf.len(), |r| r.min(buf.len()));
        let n = self.inner.read(&mut buf[..want])?;
        self.remaining = self.remaining.saturating_sub(n as u64);
        Ok(n)
    }
}

struct ZstdFrames<R> {
    source: R,
    decoder: FrameDecoder,
    in_frame: bool,
}

impl<R: BufRead> ZstdFrames<R> {
    fn new(source: R) -> Self {
        Self {
            source,
            decoder: FrameDecoder::new(),
            in_frame: false,
        }
    }
}

fn zstd_error<E: std::fmt::Display>(error: E) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

impl<R: BufRead> Read for ZstdFrames<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.in_frame {
                while self.decoder.can_collect() == 0 && !self.decoder.is_finished() {
                    self.decoder
                        .decode_blocks(&mut self.source, BlockDecodingStrategy::UptoBlocks(1))
                        .map_err(zstd_error)?;
                }
                let n = self.decoder.read(buf)?;
                if n > 0 {
                    return Ok(n);
                }
                if !self.decoder.is_finished() {
                    continue;
                }
                self.in_frame = false;
            }
            if self.source.fill_buf()?.is_empty() {
                return Ok(0);
            }
            match self.decoder.init(&mut self.source) {
                Ok(()) => self.in_frame = true,
                Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame {
                    length,
                    ..
                })) => {
                    let skipped = io::copy(
                        &mut self.source.by_ref().take(u64::from(length)),
                        &mut io::sink(),
                    )?;
                    if skipped != u64::from(length) {
                        return Err(zstd_error("skippable frame is cut short"));
                    }
                }
                Err(e) => return Err(zstd_error(e)),
            }
        }
    }
}

pub(crate) fn decode_zstd_slice(compressed: &[u8], max_decoded: usize) -> Option<Vec<u8>> {
    let mut capped = CappedReader::new(
        ZstdFrames::new(io::Cursor::new(compressed)),
        max_decoded as u64,
    );
    let mut out = Vec::new();
    capped.read_to_end(&mut out).ok()?;
    if capped.truncated {
        return None;
    }
    Some(out)
}

pub(crate) struct SqliteSnapshot {
    conn: Connection,
    _scratch: Option<ScratchDir>,
}

#[cfg(test)]
impl SqliteSnapshot {
    pub(crate) fn scratch_dir(&self) -> Option<&Path> {
        self._scratch.as_ref().map(|scratch| scratch.0.as_path())
    }
}

impl std::ops::Deref for SqliteSnapshot {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.conn
    }
}

struct ScratchDir(PathBuf);

const SCRATCH_DIR_PREFIX: &str = "frog-token-usage-";
const SCRATCH_DIR_MODE: u32 = 0o700;
const SCRATCH_DATABASE: &str = "snapshot.db";
const SCRATCH_FILES: [&str; 4] = [
    "snapshot.db",
    "snapshot.db-wal",
    "snapshot.db-shm",
    "snapshot.db-journal",
];
const STALE_SCRATCH_DIR_AGE: Duration = Duration::from_secs(24 * 3_600);

fn is_scratch_dir_name(name: &str) -> bool {
    let Some(numbers) = name.strip_prefix(SCRATCH_DIR_PREFIX) else {
        return false;
    };
    let parts: Vec<&str> = numbers.split('-').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

fn is_scratch_dir(meta: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_dir() && meta.permissions().mode() & 0o777 == SCRATCH_DIR_MODE
    }
    #[cfg(not(unix))]
    {
        meta.is_dir()
    }
}

fn remove_scratch_dir_holding_only_snapshot_files(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut files = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let is_snapshot_file = entry
            .file_name()
            .to_str()
            .is_some_and(|name| SCRATCH_FILES.contains(&name))
            && fs::symlink_metadata(entry.path()).is_ok_and(|meta| meta.is_file());
        if !is_snapshot_file {
            return false;
        }
        files.push(entry.path());
    }
    for file in files {
        let _ = fs::remove_file(file);
    }
    fs::remove_dir(dir).is_ok()
}

pub(crate) fn remove_stale_scratch_dirs(base: &Path, now: SystemTime) -> u64 {
    let Ok(entries) = fs::read_dir(base) else {
        return 0;
    };
    let mut removed = 0u64;
    for entry in entries.flatten() {
        if !entry.file_name().to_str().is_some_and(is_scratch_dir_name) {
            continue;
        }
        let path = entry.path();
        let is_stale = fs::symlink_metadata(&path).is_ok_and(|meta| {
            is_scratch_dir(&meta)
                && meta
                    .modified()
                    .ok()
                    .and_then(|modified| now.duration_since(modified).ok())
                    .is_some_and(|age| age > STALE_SCRATCH_DIR_AGE)
        });
        if is_stale && remove_scratch_dir_holding_only_snapshot_files(&path) {
            removed += 1;
        }
    }
    removed
}

impl ScratchDir {
    fn create_in(base: &Path) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for _ in 0..16 {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos());
            let path = base.join(format!(
                "{SCRATCH_DIR_PREFIX}{}-{}-{nanos}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(SCRATCH_DIR_MODE);
            }
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no free scratch directory name",
        ))
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const SQLITE_WAL_HEADER_BYTES: usize = 32;
const SNAPSHOT_ATTEMPTS: usize = 2;
const COPY_CHUNK_BYTES: usize = 64 * 1024;

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn sidecar_len(path: &Path) -> Result<u64, SkipReason> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(meta.len()),
        Ok(_) => Err(SkipReason::SqliteBusy),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(_) => Err(SkipReason::Unreadable),
    }
}

fn percent_encode_path(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() + 16);
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push_str(&hex_encode(&[b]).to_ascii_uppercase());
        }
    }
    out
}

fn immutable_uri(path: &Path) -> Option<String> {
    let absolute = std::path::absolute(path).ok()?;
    #[cfg(unix)]
    let encoded = {
        use std::os::unix::ffi::OsStrExt;
        percent_encode_path(absolute.as_os_str().as_bytes())
    };
    #[cfg(not(unix))]
    let encoded = {
        let text = absolute.to_str()?.replace('\\', "/");
        let rooted = if text.starts_with('/') {
            text
        } else {
            format!("/{text}")
        };
        percent_encode_path(rooted.as_bytes()).replace("%3A", ":")
    };
    Some(format!("file:{encoded}?mode=ro&immutable=1"))
}

fn open_immutable(path: &Path) -> Option<Connection> {
    let uri = immutable_uri(path)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(uri, flags).ok()?;
    is_readable_database(&conn).then_some(conn)
}

fn is_readable_database(conn: &Connection) -> bool {
    let _ = conn.query_row("PRAGMA query_only = ON;", [], |_| Ok(()));
    conn.query_row("SELECT COUNT(*) FROM sqlite_master", [], |row| {
        row.get::<_, i64>(0)
    })
    .is_ok()
}

fn file_stamp(path: &Path) -> io::Result<(u64, i128)> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i128::try_from(d.as_nanos()).unwrap_or(0));
    Ok((meta.len(), mtime_ns))
}

fn read_prefix(path: &Path, len: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(len);
    File::open(path)?.take(len as u64).read_to_end(&mut out)?;
    Ok(out)
}

fn copy_prefix(from: &Path, to: &Path, len: u64) -> Result<bool, SkipReason> {
    let mut source = File::open(from)
        .map_err(|_| SkipReason::Unreadable)?
        .take(len);
    let mut target = File::create(to).map_err(|_| SkipReason::TempCopyFailed)?;
    let mut chunk = vec![0u8; COPY_CHUNK_BYTES];
    let mut copied = 0u64;
    loop {
        let read = match source.read(&mut chunk) {
            Ok(0) => return Ok(copied == len),
            Ok(read) => read,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(SkipReason::Unreadable),
        };
        target
            .write_all(&chunk[..read])
            .map_err(|_| SkipReason::TempCopyFailed)?;
        copied += read as u64;
    }
}

fn copy_stable_snapshot(
    db: &Path,
    wal: &Path,
    max_copy_bytes: u64,
    scratch_base: &Path,
) -> Result<Option<ScratchDir>, SkipReason> {
    let unreadable = |_: io::Error| SkipReason::Unreadable;
    let db_before = file_stamp(db).map_err(unreadable)?;
    let wal_len = file_stamp(wal).map_err(unreadable)?.0;
    let wal_header = read_prefix(wal, SQLITE_WAL_HEADER_BYTES).map_err(unreadable)?;
    if db_before.0.saturating_add(wal_len) > max_copy_bytes {
        return Ok(None);
    }
    let scratch = ScratchDir::create_in(scratch_base).map_err(|_| SkipReason::TempCopyFailed)?;
    let db_copy = scratch.0.join(SCRATCH_DATABASE);
    let complete = copy_prefix(db, &db_copy, db_before.0)?
        && copy_prefix(wal, &sidecar_path(&db_copy, "-wal"), wal_len)?;
    let unchanged = complete
        && file_stamp(db).map_err(unreadable)? == db_before
        && read_prefix(wal, SQLITE_WAL_HEADER_BYTES).map_err(unreadable)? == wal_header;
    Ok(unchanged.then_some(scratch))
}

fn open_wal_snapshot(
    db: &Path,
    wal: &Path,
    max_copy_bytes: u64,
    scratch_base: &Path,
) -> Result<SqliteSnapshot, SkipReason> {
    for _ in 0..SNAPSHOT_ATTEMPTS {
        let Some(scratch) = copy_stable_snapshot(db, wal, max_copy_bytes, scratch_base)? else {
            continue;
        };
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(scratch.0.join(SCRATCH_DATABASE), flags)
            .map_err(|_| SkipReason::Unreadable)?;
        if !is_readable_database(&conn) {
            return Err(SkipReason::Unreadable);
        }
        return Ok(SqliteSnapshot {
            conn,
            _scratch: Some(scratch),
        });
    }
    Err(SkipReason::SqliteBusy)
}

pub(crate) fn open_sqlite_snapshot(
    path: &Path,
    max_copy_bytes: u64,
) -> Result<SqliteSnapshot, SkipReason> {
    open_sqlite_snapshot_copying_into(path, max_copy_bytes, &std::env::temp_dir())
}

fn open_sqlite_snapshot_copying_into(
    path: &Path,
    max_copy_bytes: u64,
    scratch_base: &Path,
) -> Result<SqliteSnapshot, SkipReason> {
    if sidecar_len(&sidecar_path(path, "-journal"))? > 0 {
        return Err(SkipReason::SqliteBusy);
    }
    let wal = sidecar_path(path, "-wal");
    if sidecar_len(&wal)? > 0 {
        return open_wal_snapshot(path, &wal, max_copy_bytes, scratch_base);
    }
    open_immutable(path)
        .map(|conn| SqliteSnapshot {
            conn,
            _scratch: None,
        })
        .ok_or(SkipReason::Unreadable)
}

pub(crate) fn live_wal_mtime_ms(database: &Path) -> io::Result<Option<i64>> {
    match fs::symlink_metadata(sidecar_path(database, "-wal")) {
        Ok(meta) if meta.is_file() && meta.len() == 0 => Ok(None),
        Ok(meta) if meta.is_file() => Ok(Some(file_mtime_ms(&meta))),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "write-ahead log is not a regular file",
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub(crate) fn sqlite_table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        [table],
        |_| Ok(()),
    )
    .is_ok()
}

#[must_use]
pub(crate) fn json_u64(v: &serde_json::Value, key: &str) -> u64 {
    v.get(key)
        .and_then(|x| {
            x.as_u64()
                .or_else(|| x.as_i64().and_then(|i| u64::try_from(i.max(0)).ok()))
                .or_else(|| x.as_f64().map(|f| if f > 0.0 { f as u64 } else { 0 }))
        })
        .unwrap_or(0)
}

#[must_use]
pub(crate) fn cost_usd_to_micros(val: f64) -> Option<u64> {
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

#[cfg(test)]
mod tests;
