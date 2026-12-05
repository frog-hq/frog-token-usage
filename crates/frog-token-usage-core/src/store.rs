use crate::cursor::{CachedFileEntry, FileCacheKey, FileStore, ScanCache, PARSER_CACHE_SCHEMA};
use crate::model::{RestampedCopies, ScanOutput, SkipCounts, TokenCounts, UsageRecord};
use crate::providers::AgentId;
use crate::util::hex_encode;
use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension};
use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use thiserror::Error;

pub(crate) const PARTIAL_SEAL_MARGIN_HOURS: i64 = 1;

/// How long [`crate::scan_budgeted`] may go on starting files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ScanBudget {
    /// No file is started after this instant. `None` reads everything.
    pub parse_deadline: Option<Instant>,
}

impl ScanBudget {
    /// No deadline: the scan reads every file.
    pub const UNLIMITED: Self = Self {
        parse_deadline: None,
    };

    /// A deadline `duration` from now.
    #[must_use]
    pub fn parse_for(duration: Duration) -> Self {
        Self {
            parse_deadline: Instant::now().checked_add(duration),
        }
    }

    /// A deadline at `deadline`.
    #[must_use]
    pub const fn until(deadline: Instant) -> Self {
        Self {
            parse_deadline: Some(deadline),
        }
    }
}

/// Where a scan remembers what it parsed from each file: [`ScanCache`] in
/// memory, [`SqliteScanStore`] on disk, or [`NoStore`], which remembers
/// nothing.
///
/// The trait cannot be implemented outside this crate, because what a scan
/// keeps per file is not part of the public API.
pub trait ScanStore: FileStore {}

impl ScanStore for ScanCache {}

/// How far a [`crate::scan_budgeted`] call got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ScanProgress {
    /// Whether every file was read or served from the store.
    pub complete: bool,
    /// Files the scan reads: the files found, without those skipped whole
    /// before reading (too large, over the per-agent cap, symlinks).
    pub files_total: u64,
    /// Files read or served from the store so far.
    pub files_done: u64,
    /// While the scan is incomplete, the first hour whose rows are final: two
    /// hours after the hour in which the newest unread file was modified, or
    /// later while a session forked from another has been read and the
    /// other has not. `None` once the scan is complete.
    pub sealed_from_hour: Option<i64>,
}

impl ScanProgress {
    /// The progress of a scan that read all of its `files`.
    #[must_use]
    pub const fn finished(files: u64) -> Self {
        Self {
            complete: true,
            files_total: files,
            files_done: files,
            sealed_from_hour: None,
        }
    }
}

/// What [`crate::scan_budgeted`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BudgetedScan {
    /// The rows that are final and the diagnostics of the files read so far.
    pub output: ScanOutput,
    /// How far the scan got.
    pub progress: ScanProgress,
}

impl BudgetedScan {
    /// Pairs an output with the progress of the scan that produced it.
    #[must_use]
    pub const fn new(output: ScanOutput, progress: ScanProgress) -> Self {
        Self { output, progress }
    }
}

/// A [`ScanStore`] that remembers nothing: every file is read on every scan.
/// [`crate::scan`] is [`crate::scan_budgeted`] over it without a deadline,
/// which also returns the [`ScanProgress`].
#[derive(Debug, Clone, Copy, Default)]
pub struct NoStore;

impl ScanStore for NoStore {}

impl FileStore for NoStore {
    fn lookup(&mut self, _: FileCacheKey, _: u64, _: i128) -> Option<CachedFileEntry> {
        None
    }

    fn store(&mut self, _: FileCacheKey, _: &CachedFileEntry) {}

    fn finish(&mut self, _: bool, _: &[FileCacheKey]) {}
}

const STORE_LAYOUT_VERSION: i64 = 1;
const STORE_APPLICATION_ID: u32 = u32::from_be_bytes(*b"FTUc");
const LAYOUT_WRITTEN_WITHOUT_APPLICATION_ID: u32 = 1;
const COMMIT_EVERY_FILES: u32 = 64;
const COMMIT_EVERY: Duration = Duration::from_secs(1);
const BUSY_TIMEOUT: Duration = Duration::from_millis(500);
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const SQLITE_HEADER_BYTES: usize = 100;
const SQLITE_ROLLBACK_JOURNAL_FORMAT: [u8; 2] = [1, 1];

/// Why [`SqliteScanStore::try_open`] did not open a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ScanStoreOpenError {
    /// The file exists and is not a scan cache of this crate. It was neither
    /// modified nor deleted.
    #[error("the file is not a frog-token-usage scan cache and was left unchanged")]
    NotAScanCache,
    /// The file cannot be created, opened or written, or another process
    /// holds it locked.
    #[error("the scan cache cannot be opened")]
    Unusable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    Nothing,
    OurStore,
    StoreWithoutApplicationId,
}

fn be_u32(header: &[u8; SQLITE_HEADER_BYTES], offset: usize) -> u32 {
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&header[offset..offset + 4]);
    u32::from_be_bytes(bytes)
}

fn inspect(path: &Path) -> Result<Found, ScanStoreOpenError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => return Err(ScanStoreOpenError::NotAScanCache),
        Ok(meta) if meta.len() == 0 => return Ok(Found::Nothing),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Found::Nothing),
        Err(_) => return Err(ScanStoreOpenError::Unusable),
    }
    let mut header = [0u8; SQLITE_HEADER_BYTES];
    let read = fs::File::open(path).and_then(|mut file| file.read_exact(&mut header));
    match read {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(ScanStoreOpenError::NotAScanCache)
        }
        Err(_) => return Err(ScanStoreOpenError::Unusable),
    }
    let journal_format = [header[18], header[19]];
    if &header[..16] != SQLITE_MAGIC || journal_format != SQLITE_ROLLBACK_JOURNAL_FORMAT {
        return Err(ScanStoreOpenError::NotAScanCache);
    }
    let application_id = be_u32(&header, 68);
    let user_version = be_u32(&header, 60);
    if application_id == STORE_APPLICATION_ID {
        Ok(Found::OurStore)
    } else if application_id == 0 && user_version == LAYOUT_WRITTEN_WITHOUT_APPLICATION_ID {
        Ok(Found::StoreWithoutApplicationId)
    } else {
        Err(ScanStoreOpenError::NotAScanCache)
    }
}

fn is_damage(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

const CREATE_LAYOUT: &str = "
    DROP TABLE IF EXISTS scan_files;
    CREATE TABLE scan_files (
        key TEXT PRIMARY KEY,
        schema INTEGER NOT NULL,
        size INTEGER NOT NULL,
        mtime_ns INTEGER NOT NULL,
        min_ts INTEGER,
        max_ts INTEGER,
        skipped TEXT NOT NULL,
        records BLOB NOT NULL
    );
";

const SCAN_FILES_COLUMNS: [&str; 8] = [
    "key", "schema", "size", "mtime_ns", "min_ts", "max_ts", "skipped", "records",
];

fn holds_only_our_layout(conn: &Connection) -> rusqlite::Result<bool> {
    let objects: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if objects != ["scan_files"] {
        return Ok(false);
    }
    let columns: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('scan_files') ORDER BY cid")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(columns == SCAN_FILES_COLUMNS)
}

/// A scan cache in a SQLite file with mode `0600`: one row per scanned file,
/// committed every 64 files or every second.
///
/// It holds what [`ScanCache`] holds and never a path. A store that fails
/// while a scan runs never fails the scan: the scan goes on uncached.
pub struct SqliteScanStore {
    conn: Connection,
    path: PathBuf,
    usable: bool,
    corrupt: bool,
    in_batch: bool,
    batch_files: u32,
    batch_started: Instant,
}

impl SqliteScanStore {
    /// [`SqliteScanStore::try_open`] without the reason for a failure.
    #[must_use]
    pub fn open(path: &Path) -> Option<Self> {
        Self::try_open(path).ok()
    }

    /// Opens the scan cache at `path`, creating the file if there is none.
    ///
    /// A file that is not a scan cache of this crate is refused and left
    /// unchanged. A damaged scan cache is replaced by an empty one.
    pub fn try_open(path: &Path) -> Result<Self, ScanStoreOpenError> {
        let unusable = |_| ScanStoreOpenError::Unusable;
        match inspect(path)? {
            Found::StoreWithoutApplicationId => {
                let conn = Self::connection(path).map_err(unusable)?;
                if !holds_only_our_layout(&conn).map_err(unusable)? {
                    return Err(ScanStoreOpenError::NotAScanCache);
                }
                conn.pragma_update(None, "application_id", STORE_APPLICATION_ID)
                    .map_err(unusable)?;
                drop(conn);
                make_private_file(path).ok_or(ScanStoreOpenError::Unusable)?;
                Self::connect(path).map_err(unusable)
            }
            found => {
                make_private_file(path).ok_or(ScanStoreOpenError::Unusable)?;
                match Self::connect(path) {
                    Ok(store) => Ok(store),
                    Err(error) if found == Found::OurStore && is_damage(&error) => {
                        remove_database(path);
                        make_private_file(path).ok_or(ScanStoreOpenError::Unusable)?;
                        Self::connect(path).map_err(unusable)
                    }
                    Err(_) => Err(ScanStoreOpenError::Unusable),
                }
            }
        }
    }

    fn connection(path: &Path) -> rusqlite::Result<Connection> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.execute_batch("PRAGMA temp_store = MEMORY;")?;
        Ok(conn)
    }

    fn connect(path: &Path) -> rusqlite::Result<Self> {
        let conn = Self::connection(path)?;
        let layout_version = |conn: &Connection| {
            conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
        };
        if layout_version(&conn)? != STORE_LAYOUT_VERSION {
            conn.execute_batch("BEGIN IMMEDIATE")?;
            if layout_version(&conn)? != STORE_LAYOUT_VERSION {
                conn.execute_batch(CREATE_LAYOUT)?;
                conn.pragma_update(None, "user_version", STORE_LAYOUT_VERSION)?;
                conn.pragma_update(None, "application_id", STORE_APPLICATION_ID)?;
            }
            conn.execute_batch("COMMIT")?;
        }
        conn.query_row(
            "SELECT COUNT(*) FROM scan_files WHERE key = ''",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        Ok(Self {
            conn,
            path: path.to_path_buf(),
            usable: true,
            corrupt: false,
            in_batch: false,
            batch_files: 0,
            batch_started: Instant::now(),
        })
    }

    /// `false` once reading or writing the file has failed; the store then
    /// does nothing for the rest of its life.
    #[must_use]
    pub fn is_usable(&self) -> bool {
        self.usable
    }

    fn run<T>(&mut self, work: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Option<T> {
        if !self.usable {
            return None;
        }
        match work(&self.conn) {
            Ok(value) => Some(value),
            Err(error) => {
                self.usable = false;
                self.corrupt = is_damage(&error);
                None
            }
        }
    }

    fn commit(&mut self) {
        if self.in_batch {
            self.in_batch = false;
            self.batch_files = 0;
            self.run(|conn| conn.execute_batch("COMMIT"));
        }
    }

    fn prune(&mut self, live: &[FileCacheKey]) {
        self.run(|conn| {
            conn.execute_batch(
                "BEGIN IMMEDIATE;
                 CREATE TEMP TABLE IF NOT EXISTS live_keys (key TEXT PRIMARY KEY) WITHOUT ROWID;
                 DELETE FROM live_keys;",
            )?;
            {
                let mut insert =
                    conn.prepare_cached("INSERT OR IGNORE INTO live_keys (key) VALUES (?1)")?;
                for key in live {
                    insert.execute([key.storage_key()])?;
                }
            }
            conn.execute_batch(
                "DELETE FROM scan_files WHERE key NOT IN (SELECT key FROM live_keys);
                 DROP TABLE live_keys;
                 COMMIT;",
            )
        });
    }
}

impl ScanStore for SqliteScanStore {}

impl FileStore for SqliteScanStore {
    fn lookup(&mut self, key: FileCacheKey, size: u64, mtime_ns: i128) -> Option<CachedFileEntry> {
        let size_column = i64::try_from(size).ok()?;
        let mtime_column = i64::try_from(mtime_ns).ok()?;
        let row = self.run(|conn| {
            conn.prepare_cached(
                "SELECT skipped, records FROM scan_files
                 WHERE key = ?1 AND schema = ?2 AND size = ?3 AND mtime_ns = ?4",
            )?
            .query_row(
                params![
                    key.storage_key(),
                    PARSER_CACHE_SCHEMA,
                    size_column,
                    mtime_column
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .optional()
        })??;
        let (skipped, records) = row;
        Some(CachedFileEntry {
            schema: PARSER_CACHE_SCHEMA,
            size,
            mtime_ns,
            records: decode_records(&records)?,
            skipped: serde_json::from_str::<SkipCounts>(&skipped).ok()?,
        })
    }

    fn store(&mut self, key: FileCacheKey, entry: &CachedFileEntry) {
        let (Ok(size), Ok(mtime_ns), Ok(skipped)) = (
            i64::try_from(entry.size),
            i64::try_from(entry.mtime_ns),
            serde_json::to_string(&entry.skipped),
        ) else {
            return;
        };
        let records = encode_records(&entry.records);
        let min_ts = entry.records.iter().map(|rec| rec.timestamp_ms).min();
        let max_ts = entry.records.iter().map(|rec| rec.timestamp_ms).max();
        if !self.in_batch {
            if self
                .run(|conn| conn.execute_batch("BEGIN IMMEDIATE"))
                .is_none()
            {
                return;
            }
            self.in_batch = true;
            self.batch_started = Instant::now();
        }
        let schema = entry.schema;
        self.run(|conn| {
            conn.prepare_cached(
                "INSERT OR REPLACE INTO scan_files
                 (key, schema, size, mtime_ns, min_ts, max_ts, skipped, records)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?
            .execute(params![
                key.storage_key(),
                schema,
                size,
                mtime_ns,
                min_ts,
                max_ts,
                skipped,
                records
            ])
        });
        self.batch_files += 1;
        if self.batch_files >= COMMIT_EVERY_FILES || self.batch_started.elapsed() >= COMMIT_EVERY {
            self.commit();
        }
    }

    fn finish(&mut self, complete: bool, live: &[FileCacheKey]) {
        self.commit();
        if complete {
            self.prune(live);
        }
    }
}

impl Drop for SqliteScanStore {
    fn drop(&mut self) {
        self.commit();
        if self.corrupt {
            remove_database(&self.path);
        }
    }
}

fn make_private_file(path: &Path) -> Option<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = file.metadata().ok()?;
        if meta.permissions().mode() & 0o777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .ok()?;
        }
    }
    Some(())
}

fn remove_database(path: &Path) {
    let _ = fs::remove_file(path);
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut side = path.as_os_str().to_os_string();
        side.push(suffix);
        let _ = fs::remove_file(PathBuf::from(side));
    }
}

const RECORDS_ENCODING: u8 = 3;
const DIGEST_BYTES: usize = 16;
const FLAG_SESSION_IS_DIGEST: u8 = 1;
const FLAG_DEDUP_IS_DIGEST: u8 = 1 << 1;
const FLAG_HAS_MIRROR: u8 = 1 << 2;
const FLAG_MIRROR_THREAD_IS_DIGEST: u8 = 1 << 3;
const FLAG_MIRROR_TURN_IS_DIGEST: u8 = 1 << 4;
const FLAG_HAS_COST: u8 = 1 << 5;
const FLAG_HAS_CACHE_WRITE_1H: u8 = 1 << 6;
const FLAG_HAS_RESTAMPED_COPIES: u8 = 1 << 7;
const COPIES_ONLY_AT_ITS_OWN_TIME: u8 = 1;
const COPIES_HAS_FORKED_FROM: u8 = 1 << 1;
const COPIES_FORKED_FROM_IS_DIGEST: u8 = 1 << 2;
const COPIES_FLAGS: u8 =
    COPIES_ONLY_AT_ITS_OWN_TIME | COPIES_HAS_FORKED_FROM | COPIES_FORKED_FROM_IS_DIGEST;

fn push_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

fn digest_bytes(text: &str) -> Option<[u8; DIGEST_BYTES]> {
    let bytes = text.as_bytes();
    if bytes.len() != DIGEST_BYTES * 2 {
        return None;
    }
    let mut out = [0u8; DIGEST_BYTES];
    let (pairs, _) = bytes.as_chunks::<2>();
    for (slot, [high, low]) in out.iter_mut().zip(pairs) {
        *slot = (hex_nibble(*high)? << 4) | hex_nibble(*low)?;
    }
    Some(out)
}

fn push_text(out: &mut Vec<u8>, text: &str) {
    push_varint(out, text.len() as u64);
    out.extend_from_slice(text.as_bytes());
}

fn push_id(out: &mut Vec<u8>, text: &str, flags: &mut u8, digest_flag: u8) {
    match digest_bytes(text) {
        Some(digest) => {
            *flags |= digest_flag;
            out.extend_from_slice(&digest);
        }
        None => push_text(out, text),
    }
}

pub(crate) fn encode_records(records: &[UsageRecord]) -> Vec<u8> {
    let mut models: Vec<&str> = Vec::new();
    let mut model_index: HashMap<&str, u64> = HashMap::new();
    for rec in records {
        if !model_index.contains_key(rec.model.as_str()) {
            model_index.insert(rec.model.as_str(), models.len() as u64);
            models.push(rec.model.as_str());
        }
    }

    let mut agents: Vec<AgentId> = Vec::new();
    for rec in records {
        if !agents.contains(&rec.agent) {
            agents.push(rec.agent);
        }
    }

    let mut out = Vec::with_capacity(16 + records.len() * 56);
    out.push(RECORDS_ENCODING);
    push_varint(&mut out, agents.len() as u64);
    for agent in &agents {
        push_text(&mut out, agent.slug());
    }
    push_varint(&mut out, models.len() as u64);
    for model in &models {
        push_text(&mut out, model);
    }
    push_varint(&mut out, records.len() as u64);
    let mut body = Vec::with_capacity(96);
    for rec in records {
        body.clear();
        let mut flags = 0u8;
        push_id(
            &mut body,
            &rec.session_id,
            &mut flags,
            FLAG_SESSION_IS_DIGEST,
        );
        push_id(&mut body, &rec.dedup_key, &mut flags, FLAG_DEDUP_IS_DIGEST);
        if let Some((thread, turn)) = &rec.codex_mirror_turn {
            flags |= FLAG_HAS_MIRROR;
            push_id(&mut body, thread, &mut flags, FLAG_MIRROR_THREAD_IS_DIGEST);
            push_id(&mut body, turn, &mut flags, FLAG_MIRROR_TURN_IS_DIGEST);
        }
        push_varint(
            &mut body,
            model_index.get(rec.model.as_str()).copied().unwrap_or(0),
        );
        push_varint(&mut body, rec.timestamp_ms.cast_unsigned());
        for count in [
            rec.tokens.input,
            rec.tokens.cache_write,
            rec.tokens.cache_read,
            rec.tokens.output,
            rec.tokens.reasoning,
        ] {
            push_varint(&mut body, count);
        }
        if rec.cache_write_1h > 0 {
            flags |= FLAG_HAS_CACHE_WRITE_1H;
            push_varint(&mut body, rec.cache_write_1h);
        }
        if let Some(cost) = rec.reported_cost_micros {
            flags |= FLAG_HAS_COST;
            push_varint(&mut body, cost);
        }
        if let Some(copies) = &rec.restamped_copies {
            flags |= FLAG_HAS_RESTAMPED_COPIES;
            let mut copies_flags = if copies.only_at_its_own_time {
                COPIES_ONLY_AT_ITS_OWN_TIME
            } else {
                0
            };
            let flags_at = body.len();
            body.push(0);
            if let Some(forked_from) = &copies.forked_from {
                copies_flags |= COPIES_HAS_FORKED_FROM;
                push_id(
                    &mut body,
                    forked_from,
                    &mut copies_flags,
                    COPIES_FORKED_FROM_IS_DIGEST,
                );
            }
            body[flags_at] = copies_flags;
        }
        let agent = agents
            .iter()
            .position(|&agent| agent == rec.agent)
            .unwrap_or(0);
        push_varint(&mut out, agent as u64);
        out.push(flags);
        out.extend_from_slice(&body);
    }
    out
}

struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        if self.bytes.len() < len {
            return None;
        }
        let (head, tail) = self.bytes.split_at(len);
        self.bytes = tail;
        Some(head)
    }

    fn byte(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn varint(&mut self) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            let bits = u64::from(byte & 0x7F);
            if shift == 63 && bits > 1 {
                return None;
            }
            value |= bits << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }

    fn text(&mut self) -> Option<String> {
        let len = usize::try_from(self.varint()?).ok()?;
        String::from_utf8(self.take(len)?.to_vec()).ok()
    }

    fn id(&mut self, flags: u8, digest_flag: u8) -> Option<String> {
        if flags & digest_flag != 0 {
            self.take(DIGEST_BYTES).map(hex_encode)
        } else {
            self.text()
        }
    }
}

pub(crate) fn decode_records(blob: &[u8]) -> Option<Vec<UsageRecord>> {
    let mut reader = Reader { bytes: blob };
    if reader.byte()? != RECORDS_ENCODING {
        return None;
    }
    let agent_count = usize::try_from(reader.varint()?).ok()?;
    if agent_count > reader.bytes.len() {
        return None;
    }
    let mut agents = Vec::with_capacity(agent_count);
    for _ in 0..agent_count {
        agents.push(AgentId::from_slug(&reader.text()?)?);
    }
    let model_count = usize::try_from(reader.varint()?).ok()?;
    if model_count > reader.bytes.len() {
        return None;
    }
    let mut models = Vec::with_capacity(model_count);
    for _ in 0..model_count {
        models.push(reader.text()?);
    }
    let record_count = usize::try_from(reader.varint()?).ok()?;
    if record_count > reader.bytes.len() {
        return None;
    }
    let mut records = Vec::with_capacity(record_count);
    for _ in 0..record_count {
        let agent = *agents.get(usize::try_from(reader.varint()?).ok()?)?;
        let flags = reader.byte()?;
        let session_id = reader.id(flags, FLAG_SESSION_IS_DIGEST)?;
        let dedup_key = reader.id(flags, FLAG_DEDUP_IS_DIGEST)?;
        let codex_mirror_turn = if flags & FLAG_HAS_MIRROR != 0 {
            Some((
                reader.id(flags, FLAG_MIRROR_THREAD_IS_DIGEST)?,
                reader.id(flags, FLAG_MIRROR_TURN_IS_DIGEST)?,
            ))
        } else {
            None
        };
        let model = models.get(usize::try_from(reader.varint()?).ok()?)?.clone();
        let timestamp_ms = reader.varint()?.cast_signed();
        let tokens = TokenCounts {
            input: reader.varint()?,
            cache_write: reader.varint()?,
            cache_read: reader.varint()?,
            output: reader.varint()?,
            reasoning: reader.varint()?,
        };
        let cache_write_1h = if flags & FLAG_HAS_CACHE_WRITE_1H != 0 {
            reader.varint()?
        } else {
            0
        };
        let reported_cost_micros = if flags & FLAG_HAS_COST != 0 {
            Some(reader.varint()?)
        } else {
            None
        };
        let restamped_copies = if flags & FLAG_HAS_RESTAMPED_COPIES != 0 {
            let copies_flags = reader.byte()?;
            if copies_flags & !COPIES_FLAGS != 0 {
                return None;
            }
            let forked_from = if copies_flags & COPIES_HAS_FORKED_FROM != 0 {
                Some(reader.id(copies_flags, COPIES_FORKED_FROM_IS_DIGEST)?)
            } else {
                None
            };
            Some(RestampedCopies {
                only_at_its_own_time: copies_flags & COPIES_ONLY_AT_ITS_OWN_TIME != 0,
                forked_from,
            })
        } else {
            None
        };
        records.push(UsageRecord {
            agent,
            session_id,
            dedup_key,
            codex_mirror_turn,
            model,
            timestamp_ms,
            tokens,
            cache_write_1h,
            reported_cost_micros,
            restamped_copies,
        });
    }
    reader.bytes.is_empty().then_some(records)
}

#[cfg(test)]
mod tests;
