use crate::cursor::{CachedFileEntry, FileCacheKey, ScanCache, PARSER_CACHE_SCHEMA};
use crate::model::{ScanOutput, SkipCounts, TokenCounts, UsageRecord};
use crate::providers::AgentId;
use crate::util::hex_encode;
use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use thiserror::Error;

pub const PARTIAL_SEAL_MARGIN_HOURS: i64 = 1;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanBudget {
    pub parse_deadline: Option<Instant>,
}

impl ScanBudget {
    pub const UNLIMITED: Self = Self {
        parse_deadline: None,
    };

    #[must_use]
    pub fn parse_for(duration: Duration) -> Self {
        Self {
            parse_deadline: Instant::now().checked_add(duration),
        }
    }
}

/// Where a scan remembers what it parsed from each file.
///
/// A store may fail silently: a `lookup` that returns `None` and a `store`
/// that does nothing only make the scan read the file again.
pub trait ScanStore {
    fn lookup(&mut self, key: FileCacheKey, size: u64, mtime_ns: i128) -> Option<CachedFileEntry>;
    fn store(&mut self, key: FileCacheKey, entry: &CachedFileEntry);
    fn finish(&mut self, complete: bool, live: &[FileCacheKey]);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ScanProgress {
    pub complete: bool,
    pub files_total: u64,
    pub files_done: u64,
    pub sealed_from_hour: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetedScan {
    pub output: ScanOutput,
    pub progress: ScanProgress,
}

impl ScanStore for ScanCache {
    fn lookup(&mut self, key: FileCacheKey, size: u64, mtime_ns: i128) -> Option<CachedFileEntry> {
        self.lookup_entry(key, size, mtime_ns).cloned()
    }

    fn store(&mut self, key: FileCacheKey, entry: &CachedFileEntry) {
        self.entries.insert(key.storage_key(), entry.clone());
    }

    fn finish(&mut self, complete: bool, live: &[FileCacheKey]) {
        if complete {
            let keep: HashSet<String> = live.iter().map(|key| key.storage_key()).collect();
            self.entries.retain(|key, _| keep.contains(key));
        }
    }
}

pub(crate) struct NoStore;

impl ScanStore for NoStore {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ScanStoreOpenError {
    #[error("the file is not a frog-token-usage scan cache and was left unchanged")]
    NotAScanCache,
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
    #[must_use]
    pub fn open(path: &Path) -> Option<Self> {
        Self::try_open(path).ok()
    }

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

impl ScanStore for SqliteScanStore {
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

const RECORDS_ENCODING: u8 = 2;
const DIGEST_BYTES: usize = 16;
const FLAG_SESSION_IS_DIGEST: u8 = 1;
const FLAG_DEDUP_IS_DIGEST: u8 = 1 << 1;
const FLAG_HAS_MIRROR: u8 = 1 << 2;
const FLAG_MIRROR_THREAD_IS_DIGEST: u8 = 1 << 3;
const FLAG_MIRROR_TURN_IS_DIGEST: u8 = 1 << 4;
const FLAG_HAS_COST: u8 = 1 << 5;
const FLAG_HAS_CACHE_WRITE_1H: u8 = 1 << 6;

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
        });
    }
    reader.bytes.is_empty().then_some(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(seed: u64) -> UsageRecord {
        let digest = |salt: u64| hex_encode(&(seed * 31 + salt).to_le_bytes().repeat(2));
        UsageRecord {
            agent: AgentId::ALL[seed as usize % AgentId::ALL.len()],
            session_id: if seed.is_multiple_of(7) {
                format!("raw session {seed} é")
            } else {
                digest(1)
            },
            dedup_key: if seed.is_multiple_of(5) {
                "ABCDEF0123456789ABCDEF0123456789".to_string()
            } else {
                digest(2)
            },
            codex_mirror_turn: match seed % 4 {
                0 => Some((digest(3), digest(4))),
                1 => Some((String::new(), "turn".to_string())),
                _ => None,
            },
            model: format!("model-{}", seed % 3),
            timestamp_ms: if seed == 9 {
                -5
            } else {
                1_796_000_000_000 + seed as i64
            },
            tokens: TokenCounts {
                input: seed,
                cache_write: seed << 20,
                cache_read: u64::MAX - seed,
                output: 0,
                reasoning: 127 + seed,
            },
            cache_write_1h: if seed.is_multiple_of(2) {
                seed << 19
            } else {
                0
            },
            reported_cost_micros: match seed % 3 {
                0 => None,
                1 => Some(0),
                _ => Some(u64::MAX),
            },
        }
    }

    fn as_json(records: &[UsageRecord]) -> String {
        serde_json::to_string(records).unwrap_or_default()
    }

    #[test]
    fn layout_check_names_the_columns_the_layout_creates() {
        let conn = Connection::open_in_memory();
        assert!(conn.is_ok());
        let Ok(conn) = conn else {
            return;
        };
        assert_eq!(holds_only_our_layout(&conn).ok(), Some(false));
        assert!(conn.execute_batch(CREATE_LAYOUT).is_ok());
        assert_eq!(holds_only_our_layout(&conn).ok(), Some(true));
        assert!(conn
            .execute_batch("CREATE TABLE other (id INTEGER)")
            .is_ok());
        assert_eq!(holds_only_our_layout(&conn).ok(), Some(false));
    }

    #[test]
    fn compact_record_encoding_round_trips_every_field() {
        for count in [0usize, 1, 2, 50] {
            let records: Vec<UsageRecord> = (0..count as u64).map(record).collect();
            let blob = encode_records(&records);
            let decoded = decode_records(&blob);
            assert_eq!(
                decoded.as_deref().map(as_json),
                Some(as_json(&records)),
                "{count} records"
            );
        }
        let digests: Vec<UsageRecord> = [11, 13, 17, 23].map(record).to_vec();
        assert!(
            encode_records(&digests).len() < as_json(&digests).len() / 3,
            "digest identifiers are stored as 16 bytes"
        );
    }

    #[test]
    fn damaged_record_blobs_decode_to_nothing_instead_of_panicking() {
        let records: Vec<UsageRecord> = (0..20).map(record).collect();
        let blob = encode_records(&records);
        for cut in 0..blob.len() {
            assert!(decode_records(&blob[..cut]).is_none(), "cut at {cut}");
        }
        let mut trailing = blob.clone();
        trailing.push(0);
        assert!(decode_records(&trailing).is_none());
        let mut other_version = blob.clone();
        other_version[0] = RECORDS_ENCODING + 1;
        assert!(decode_records(&other_version).is_none());
        for index in 0..blob.len() {
            let mut flipped = blob.clone();
            flipped[index] ^= 0xFF;
            let _ = decode_records(&flipped);
        }
        assert!(decode_records(&[RECORDS_ENCODING, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F]).is_none());
    }

    #[test]
    fn record_encoding_names_agents_by_slug_and_refuses_a_slug_it_does_not_know() {
        let one = [record(1)];
        let slug = one[0].agent.slug();
        let blob = encode_records(&one);
        let named = blob.windows(slug.len()).position(|w| w == slug.as_bytes());
        assert_eq!(
            named,
            Some(3),
            "the slug follows the encoding version, the agent count and its own length"
        );
        assert_eq!(&blob[..3], &[RECORDS_ENCODING, 1, slug.len() as u8]);

        let mut unknown = blob.clone();
        unknown[3] ^= 0x01;
        assert!(
            decode_records(&unknown).is_none(),
            "an entry of an agent this build does not have is read again from its file"
        );

        let per_agent: Vec<UsageRecord> = (0..AgentId::ALL.len() as u64).map(record).collect();
        let decoded = decode_records(&encode_records(&per_agent)).unwrap_or_default();
        let agents: Vec<AgentId> = decoded.iter().map(|rec| rec.agent).collect();
        assert_eq!(agents, AgentId::ALL);
    }
}
