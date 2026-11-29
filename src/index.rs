//! External derived SQLite attribute index for fast custom-property filtering and sorting.
//!
//! The filesystem and native xattr/ADS envelopes remain the sole source of truth.
//! The index database is a rebuildable cache stored outside the indexed directory tree.

use crate::fs_scanner::{
    lookup_file_with_stat, scan_directory_with_stats, to_posix_path, EntryStat, FileInfo,
    ScannedEntry,
};
use crate::meta::read_envelope_nofollow;
use crate::schema::{ColumnDef, IndexMode};

use rusqlite::ffi;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs;
use std::os::raw::{c_char, c_int};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const SCHEMA_VERSION: &str = "1";
const APPLICATION_ID: i64 = 0x584D4554;

const DEFAULT_IGNORES: [&str; 4] = ["node_modules", "target", ".git", ".graft"];

#[derive(Debug, Clone, PartialEq)]
pub enum IndexedValue {
    Unsupported,
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncStats {
    pub db_path: String,
    pub total: usize,
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    pub skipped_sync: bool,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexStatus {
    pub db_path: String,
    pub exists: bool,
    pub entries: usize,
    pub indexed_columns: Vec<String>,
    pub last_sync_ms: Option<u64>,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Collation {
    Binary,
    NoCase,
    RTrim,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ConstraintOp {
    Eq,
    Gt,
    Ge,
    Lt,
    Le,
    IsNull,
    IsNotNull,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushedConstraint {
    pub col_sql: String,
    pub op: ConstraintOp,
    pub collation: Collation,
    pub affinity: Option<String>,
    pub arg_index: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryPlan {
    pub constraints: Vec<PushedConstraint>,
    pub order_by: Vec<(String, bool)>,
}

pub fn custom_column_sql_name(storage_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(storage_key.as_bytes());
    let digest = hasher.finalize();
    let mut name = String::with_capacity(18);
    name.push_str("c_");
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(name, "{byte:02x}");
    }
    name
}

pub fn default_cache_dir() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("XMETA_INDEX_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Caches/xmeta"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
            if !xdg.is_empty() {
                return Some(PathBuf::from(xdg).join("xmeta"));
            }
        }
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache/xmeta"))
    }
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("xmeta").join("cache"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

pub fn index_db_path(root: &Path, namespace: &str, ignore_patterns: &[String]) -> Option<PathBuf> {
    let cache_dir = default_cache_dir()?;
    let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut ignores: Vec<&str> = ignore_patterns.iter().map(String::as_str).collect();
    ignores.sort_unstable();
    ignores.dedup();

    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    hasher.update(namespace.as_bytes());
    for pat in ignores {
        hasher.update(b"\0");
        hasher.update(pat.as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    Some(cache_dir.join(format!("index-{hex}.db")))
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn json_to_sql_value(val: &JsonValue) -> SqlValue {
    match val {
        JsonValue::Null => SqlValue::Null,
        JsonValue::Bool(b) => SqlValue::Integer(if *b { 1 } else { 0 }),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                SqlValue::Integer(i)
            } else if let Some(f) = n.as_f64() {
                SqlValue::Real(f)
            } else {
                SqlValue::Null
            }
        }
        JsonValue::String(s) => SqlValue::Text(s.clone()),
        JsonValue::Array(_) | JsonValue::Object(_) => {
            SqlValue::Text(serde_json::to_string(val).unwrap_or_default())
        }
    }
}

fn parse_envelope_map(envelope: Option<&[u8]>) -> (Option<String>, Option<Map<String, JsonValue>>) {
    let Some(bytes) = envelope else {
        return (None, None);
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return (None, None);
    };
    match serde_json::from_str::<JsonValue>(text) {
        Ok(JsonValue::Object(map)) => (Some(text.to_owned()), Some(map)),
        _ => (None, None),
    }
}

fn configure_connection(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -16000;",
    )
}

fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS index_meta (
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS entries (
             id TEXT PRIMARY KEY,
             name TEXT NOT NULL,
             extension TEXT,
             size INTEGER NOT NULL,
             created_at TEXT,
             mtime TEXT NOT NULL,
             is_dir INTEGER NOT NULL,
             dev INTEGER NOT NULL,
             ino INTEGER NOT NULL,
             mtime_sec INTEGER NOT NULL,
             mtime_nsec INTEGER NOT NULL,
             ctime_sec INTEGER NOT NULL,
             ctime_nsec INTEGER NOT NULL,
             envelope TEXT
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS indexed_columns (
             storage_key TEXT PRIMARY KEY,
             col_name TEXT NOT NULL UNIQUE
         );
         CREATE INDEX IF NOT EXISTS idx_entries_is_dir_id ON entries(is_dir, id);
         CREATE INDEX IF NOT EXISTS idx_entries_mtime ON entries(mtime, id);
         CREATE INDEX IF NOT EXISTS idx_entries_size ON entries(size, id);
         CREATE INDEX IF NOT EXISTS idx_entries_name ON entries(name, id);
         CREATE INDEX IF NOT EXISTS idx_entries_ext ON entries(extension, id);",
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO index_meta (key, value) VALUES ('schema_version', ?1)",
        params![SCHEMA_VERSION],
    )?;
    Ok(())
}

fn open_index(path: &Path, identity: &str) -> Result<Connection, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    // Only initialize a file created by this call. Inspect existing files before
    // changing journal mode or issuing any schema writes.
    let fresh = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(e.to_string()),
    };
    let mut conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| e.to_string())?;
    if fresh {
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        init_schema(&tx).map_err(|e| e.to_string())?;
        tx.pragma_update(None, "application_id", APPLICATION_ID)
            .map_err(|e| e.to_string())?;
        tx.execute("INSERT INTO index_meta VALUES ('identity', ?1)", [identity])
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
    } else {
        let id: i64 = conn
            .pragma_query_value(None, "application_id", |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if id != APPLICATION_ID {
            return Err("Existing file is not an xmeta attribute index".into());
        }
        let valid: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM index_meta WHERE key='identity' AND value=?1) AND EXISTS(SELECT 1 FROM index_meta WHERE key='schema_version' AND value=?2)", [identity, SCHEMA_VERSION], |r| r.get(0)).map_err(|e| e.to_string())?;
        if !valid {
            return Err("Index version, root, namespace or ignore rules do not match".into());
        }
    }
    configure_connection(&conn).map_err(|e| e.to_string())?;
    Ok(conn)
}

pub struct IndexStore {
    conn: Connection,
    db_path: PathBuf,
    root: PathBuf,
    namespace: String,
    ignore_patterns: Vec<String>,
    tracked_columns: Vec<(String, String)>,
}

impl IndexStore {
    pub fn open(
        root: PathBuf,
        namespace: String,
        ignore_patterns: Vec<String>,
        mode: &IndexMode,
    ) -> Result<Self, String> {
        let db_path = match mode {
            IndexMode::Path(path) => path.clone(),
            IndexMode::Auto | IndexMode::Cached => {
                index_db_path(&root, &namespace, &ignore_patterns)
                    .ok_or_else(|| "Could not determine index cache directory".to_string())?
            }
            IndexMode::None => return Err("Index is disabled".into()),
        };

        let mut ignores = ignore_patterns.clone();
        ignores.sort();
        ignores.dedup();
        let identity = serde_json::to_string(&(
            fs::canonicalize(&root).map_err(|e| e.to_string())?,
            &namespace,
            ignores,
        ))
        .map_err(|e| e.to_string())?;
        let conn = open_index(&db_path, &identity)?;
        let mut store = Self {
            conn,
            db_path,
            root,
            namespace,
            ignore_patterns,
            tracked_columns: Vec::new(),
        };
        store.tracked_columns = Self::read_tracked_columns(&store.conn)?;
        Ok(store)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    fn read_tracked_columns(conn: &Connection) -> Result<Vec<(String, String)>, String> {
        let mut stmt = conn
            .prepare("SELECT storage_key, col_name FROM indexed_columns ORDER BY storage_key")
            .map_err(|e| format!("Failed to read indexed_columns: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("Failed to query indexed_columns: {e}"))?;
        let mut columns = Vec::new();
        for item in rows {
            columns.push(item.map_err(|e| format!("Failed to decode indexed_columns: {e}"))?);
        }
        Ok(columns)
    }

    pub fn ensure_columns(&mut self, custom_columns: &[ColumnDef]) -> Result<(), String> {
        let mut missing = Vec::new();
        for col in custom_columns {
            if !self
                .tracked_columns
                .iter()
                .any(|(key, _)| key == &col.storage_key)
                && !missing.iter().any(|k: &String| k == &col.storage_key)
            {
                missing.push(col.storage_key.clone());
            }
        }
        if missing.is_empty() {
            return Ok(());
        }

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| format!("Failed to begin schema update transaction: {e}"))?;

        let mut newly_added = Vec::new();
        for storage_key in missing {
            let exists: bool = tx
                .query_row(
                    "SELECT 1 FROM indexed_columns WHERE storage_key = ?1",
                    params![&storage_key],
                    |_| Ok(true),
                )
                .optional()
                .map_err(|e| format!("Failed to check indexed column: {e}"))?
                .unwrap_or(false);
            if exists {
                continue;
            }
            let col_name = custom_column_sql_name(&storage_key);
            tx.execute_batch(&format!("ALTER TABLE entries ADD COLUMN \"{col_name}\";"))
                .map_err(|e| format!("Failed to add index column {col_name}: {e}"))?;
            newly_added.push((storage_key, col_name));
        }

        if !newly_added.is_empty() {
            // Backfill newly added columns from stored raw JSON envelopes without disk xattr reads.
            let mut rows_to_update: Vec<(String, String)> = Vec::new();
            {
                let mut select = tx
                    .prepare("SELECT id, envelope FROM entries WHERE envelope IS NOT NULL")
                    .map_err(|e| format!("Failed to prepare backfill select: {e}"))?;
                let iter = select
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|e| format!("Failed to query envelopes for backfill: {e}"))?;
                for row in iter {
                    rows_to_update
                        .push(row.map_err(|e| format!("Failed to read backfill row: {e}"))?);
                }
            }

            if !rows_to_update.is_empty() {
                let set_clause = newly_added
                    .iter()
                    .enumerate()
                    .map(|(idx, (_, col_name))| format!("\"{col_name}\" = ?{}", idx + 1))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "UPDATE entries SET {set_clause} WHERE id = ?{}",
                    newly_added.len() + 1
                );
                let mut update = tx
                    .prepare(&sql)
                    .map_err(|e| format!("Failed to prepare backfill update: {e}"))?;
                for (id, env_text) in rows_to_update {
                    if let Ok(JsonValue::Object(map)) = serde_json::from_str::<JsonValue>(&env_text)
                    {
                        let mut values: Vec<SqlValue> = Vec::with_capacity(newly_added.len() + 1);
                        let mut any_non_null = false;
                        for (storage_key, _) in &newly_added {
                            let v = map
                                .get(storage_key)
                                .map(json_to_sql_value)
                                .unwrap_or(SqlValue::Null);
                            if !matches!(v, SqlValue::Null) {
                                any_non_null = true;
                            }
                            values.push(v);
                        }
                        if any_non_null {
                            values.push(SqlValue::Text(id));
                            update
                                .execute(rusqlite::params_from_iter(values))
                                .map_err(|e| format!("Failed to backfill row: {e}"))?;
                        }
                    }
                }
            }

            for (storage_key, col_name) in &newly_added {
                tx.execute_batch(&format!(
                    "CREATE INDEX IF NOT EXISTS \"idx_{col_name}\" ON entries(\"{col_name}\", id);
                     CREATE INDEX IF NOT EXISTS \"idx_dir_{col_name}\" ON entries(is_dir, \"{col_name}\", id);"
                ))
                .map_err(|e| format!("Failed to create index on {col_name}: {e}"))?;
                tx.execute(
                    "INSERT OR IGNORE INTO indexed_columns (storage_key, col_name) VALUES (?1, ?2)",
                    params![storage_key, col_name],
                )
                .map_err(|e| format!("Failed to register indexed column: {e}"))?;
            }
        }

        tx.commit()
            .map_err(|e| format!("Failed to commit schema update: {e}"))?;
        self.tracked_columns = Self::read_tracked_columns(&self.conn)?;
        Ok(())
    }

    fn meta_value(&self, key: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT value FROM index_meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn sync(&mut self, mode: &IndexMode, ttl_ms: u64) -> Result<SyncStats, String> {
        let start = Instant::now();
        let initialized = self.meta_value("initialized").as_deref() == Some("1");
        let last_sync_ms = self
            .meta_value("last_sync_ms")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);

        if initialized {
            if matches!(mode, IndexMode::Cached) {
                return Ok(SyncStats {
                    db_path: self.db_path.to_string_lossy().into_owned(),
                    total: 0,
                    added: 0,
                    updated: 0,
                    removed: 0,
                    skipped_sync: true,
                    elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
                });
            }
            if ttl_ms > 0 && now_epoch_ms().saturating_sub(last_sync_ms) < ttl_ms {
                return Ok(SyncStats {
                    db_path: self.db_path.to_string_lossy().into_owned(),
                    total: 0,
                    added: 0,
                    updated: 0,
                    removed: 0,
                    skipped_sync: true,
                    elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
                });
            }
        }

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| format!("Failed to begin sync transaction: {e}"))?;

        // Load existing stat fingerprints
        let mut existing: HashMap<String, EntryStat> = HashMap::new();
        {
            let mut stmt = tx
                .prepare(
                    "SELECT id, dev, ino, size, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec FROM entries",
                )
                .map_err(|e| format!("Failed to load index entries: {e}"))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        EntryStat {
                            dev: row.get(1)?,
                            ino: row.get(2)?,
                            size: row.get::<_, i64>(3)? as u64,
                            mtime_sec: row.get(4)?,
                            mtime_nsec: row.get(5)?,
                            ctime_sec: row.get(6)?,
                            ctime_nsec: row.get(7)?,
                        },
                    ))
                })
                .map_err(|e| format!("Failed to iterate index entries: {e}"))?;
            for item in rows {
                let (id, stat) = item.map_err(|e| format!("Failed to read entry stat: {e}"))?;
                existing.insert(id, stat);
            }
        }

        let scanned = scan_directory_with_stats(&self.root, &self.ignore_patterns);
        let total = scanned.len();
        let mut dirty: Vec<ScannedEntry> = Vec::new();
        let mut added = 0usize;
        let mut updated = 0usize;

        for entry in scanned {
            match existing.remove(&entry.info.rel_path) {
                Some(prev) if prev == entry.stat => {
                    // Alternate streams can change independently of the Windows file timestamp.
                    #[cfg(windows)]
                    {
                        let previous: Option<String> = tx
                            .query_row(
                                "SELECT envelope FROM entries WHERE id=?1",
                                [&entry.info.rel_path],
                                |row| row.get(0),
                            )
                            .map_err(|e| e.to_string())?;
                        let raw = read_envelope_nofollow(
                            &self.root.join(&entry.info.rel_path),
                            &self.namespace,
                        )
                        .map_err(|e| e.to_string())?;
                        if parse_envelope_map(raw.as_deref()).0 != previous {
                            updated += 1;
                            dirty.push(entry);
                        }
                    }
                }
                Some(_) => {
                    updated += 1;
                    dirty.push(entry);
                }
                None => {
                    added += 1;
                    dirty.push(entry);
                }
            }
        }
        let deleted: Vec<String> = existing.into_keys().collect();
        let removed = deleted.len();

        if dirty.is_empty() && deleted.is_empty() && initialized {
            if ttl_ms > 0 {
                tx.execute(
                    "INSERT OR REPLACE INTO index_meta (key, value) VALUES ('last_sync_ms', ?1)",
                    params![now_epoch_ms().to_string()],
                )
                .map_err(|e| e.to_string())?;
            }
            tx.commit().map_err(|e| e.to_string())?;
            return Ok(SyncStats {
                db_path: self.db_path.to_string_lossy().into_owned(),
                total,
                added: 0,
                updated: 0,
                removed: 0,
                skipped_sync: false,
                elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
            });
        }

        // Read xattr envelopes for dirty entries (in parallel when batch is large)
        let dirty_with_meta: Vec<(ScannedEntry, Option<Vec<u8>>)> = if dirty.len() >= 64 {
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(2, 8);
            let chunk_size = dirty.len().div_ceil(workers);
            let root_ref = &self.root;
            let ns_ref = &self.namespace;
            let mut results: Vec<Option<Vec<u8>>> = vec![None; dirty.len()];
            std::thread::scope(|scope| {
                let mut result_chunks = results.chunks_mut(chunk_size);
                for entry_chunk in dirty.chunks(chunk_size) {
                    if let Some(res_chunk) = result_chunks.next() {
                        scope.spawn(move || {
                            for (entry, slot) in entry_chunk.iter().zip(res_chunk.iter_mut()) {
                                let full = root_ref.join(&entry.info.rel_path);
                                *slot = read_envelope_nofollow(&full, ns_ref).ok().flatten();
                            }
                        });
                    }
                }
            });
            dirty.into_iter().zip(results).collect()
        } else {
            dirty
                .into_iter()
                .map(|entry| {
                    let full = self.root.join(&entry.info.rel_path);
                    let env = read_envelope_nofollow(&full, &self.namespace)
                        .ok()
                        .flatten();
                    (entry, env)
                })
                .collect()
        };

        let root_str = self.root.to_string_lossy().into_owned();
        let ns_str = self.namespace.clone();

        let tracked = Self::read_tracked_columns(&tx)?;
        let upsert_sql = build_upsert_sql(&tracked);
        if !deleted.is_empty() {
            let mut del_entry = tx
                .prepare("DELETE FROM entries WHERE id = ?1")
                .map_err(|e| format!("Failed to prepare entry delete: {e}"))?;
            for id in &deleted {
                del_entry
                    .execute(params![id])
                    .map_err(|e| format!("Failed to delete entry: {e}"))?;
            }
        }

        if !dirty_with_meta.is_empty() {
            let mut upsert = tx
                .prepare(&upsert_sql)
                .map_err(|e| format!("Failed to prepare upsert: {e}"))?;

            for (entry, raw_env) in dirty_with_meta {
                upsert_single_row(&mut upsert, &tracked, &entry, raw_env.as_deref())?;
            }
        }

        tx.execute(
            "INSERT OR REPLACE INTO index_meta (key, value) VALUES ('initialized', '1')",
            [],
        )
        .map_err(|e| format!("Failed to mark index initialized: {e}"))?;
        tx.execute(
            "INSERT OR REPLACE INTO index_meta (key, value) VALUES ('last_sync_ms', ?1)",
            params![now_epoch_ms().to_string()],
        )
        .map_err(|e| format!("Failed to update last_sync_ms: {e}"))?;
        tx.execute(
            "INSERT OR REPLACE INTO index_meta (key, value) VALUES ('root', ?1)",
            params![root_str],
        )
        .map_err(|e| format!("Failed to update root meta: {e}"))?;
        tx.execute(
            "INSERT OR REPLACE INTO index_meta (key, value) VALUES ('namespace', ?1)",
            params![ns_str],
        )
        .map_err(|e| format!("Failed to update namespace meta: {e}"))?;

        tx.commit()
            .map_err(|e| format!("Failed to commit sync transaction: {e}"))?;

        Ok(SyncStats {
            db_path: self.db_path.to_string_lossy().into_owned(),
            total,
            added,
            updated,
            removed,
            skipped_sync: false,
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        })
    }

    pub fn upsert_path(&mut self, rel_path: &str) -> Result<(), String> {
        if rel_path
            .split('/')
            .any(|name| crate::fs_scanner::should_ignore(name, &self.ignore_patterns))
        {
            return Ok(());
        }
        let Some(scanned) = lookup_file_with_stat(&self.root, rel_path) else {
            let tx = self
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| format!("Failed to begin delete transaction: {e}"))?;
            tx.execute("DELETE FROM entries WHERE id = ?1", params![rel_path])
                .map_err(|e| format!("Failed to delete entry: {e}"))?;
            tx.commit()
                .map_err(|e| format!("Failed to commit delete: {e}"))?;
            return Ok(());
        };

        let full = self.root.join(&scanned.info.rel_path);
        let raw_env = read_envelope_nofollow(&full, &self.namespace)
            .ok()
            .flatten();

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| format!("Failed to begin upsert transaction: {e}"))?;
        let tracked = Self::read_tracked_columns(&tx)?;
        let upsert_sql = build_upsert_sql(&tracked);
        {
            let mut upsert = tx
                .prepare(&upsert_sql)
                .map_err(|e| format!("Failed to prepare upsert: {e}"))?;
            upsert_single_row(&mut upsert, &tracked, &scanned, raw_env.as_deref())?;
        }
        tx.commit()
            .map_err(|e| format!("Failed to commit upsert: {e}"))?;
        Ok(())
    }

    pub fn open_cursor(
        &self,
        plan: &QueryPlan,
        args: &[IndexedValue],
        custom_columns: &[ColumnDef],
    ) -> Result<IndexedCursor, String> {
        let mut select_cols = vec![
            "id".to_string(),
            "name".to_string(),
            "extension".to_string(),
            "size".to_string(),
            "created_at".to_string(),
            "mtime".to_string(),
            "is_dir".to_string(),
        ];
        for col in custom_columns {
            let sql_name = custom_column_sql_name(&col.storage_key);
            if self.tracked_columns.iter().any(|(_, c)| c == &sql_name) {
                select_cols.push(format!("\"{sql_name}\""));
            } else {
                select_cols.push("NULL".to_string());
            }
        }

        let mut sql = format!("SELECT {} FROM entries", select_cols.join(", "));
        let mut bind_values: Vec<IndexedValue> = Vec::new();
        let mut where_parts: Vec<String> = Vec::new();

        for constraint in &plan.constraints {
            match &constraint.op {
                ConstraintOp::IsNull => {
                    where_parts.push(format!("{} IS NULL", constraint.col_sql));
                }
                ConstraintOp::IsNotNull => {
                    where_parts.push(format!("{} IS NOT NULL", constraint.col_sql));
                }
                op => {
                    let Some(arg_idx) = constraint.arg_index else {
                        continue;
                    };
                    let Some(val) = args.get(arg_idx) else {
                        continue;
                    };
                    if matches!(val, IndexedValue::Unsupported) {
                        continue;
                    }
                    if let Some(affinity) = &constraint.affinity {
                        let compatible = match affinity.as_str() {
                            "INTEGER" | "REAL" => {
                                matches!(val, IndexedValue::Integer(_) | IndexedValue::Real(_))
                            }
                            "TEXT" => matches!(val, IndexedValue::Text(_)),
                            _ => false,
                        };
                        if !compatible {
                            continue;
                        }
                    }
                    let op_sql = match op {
                        ConstraintOp::Eq => "=",
                        ConstraintOp::Gt => ">",
                        ConstraintOp::Ge => ">=",
                        ConstraintOp::Lt => "<",
                        ConstraintOp::Le => "<=",
                        ConstraintOp::IsNull | ConstraintOp::IsNotNull => unreachable!(),
                    };
                    let coll_sql = match constraint.collation {
                        Collation::Binary => "",
                        Collation::NoCase => " COLLATE NOCASE",
                        Collation::RTrim => " COLLATE RTRIM",
                    };
                    let p = bind_values.len() + 1;
                    let col = &constraint.col_sql;
                    let predicate = format!("{col}{coll_sql} {op_sql} ?{p}");
                    // Keep differently typed stored values for host affinity checks.
                    let predicate = match constraint.affinity.as_deref() {
                        Some("TEXT") => format!("({predicate} OR {col} < '')"),
                        Some(_) => format!("({predicate} OR {col} >= '')"),
                        None => predicate,
                    };
                    where_parts.push(predicate);
                    bind_values.push(val.clone());
                }
            }
        }

        if !where_parts.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&where_parts.join(" AND "));
        }

        if !plan.order_by.is_empty() {
            let order_terms = plan
                .order_by
                .iter()
                .map(|(col, desc)| {
                    if *desc {
                        format!("{col} DESC")
                    } else {
                        format!("{col} ASC")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            sql.push_str(" ORDER BY ");
            sql.push_str(&order_terms);
        }

        IndexedCursor::prepare_and_step(&self.conn, &sql, &bind_values, custom_columns.len())
    }
}

fn build_upsert_sql(tracked: &[(String, String)]) -> String {
    let mut cols = vec![
        "id".to_string(),
        "name".to_string(),
        "extension".to_string(),
        "size".to_string(),
        "created_at".to_string(),
        "mtime".to_string(),
        "is_dir".to_string(),
        "dev".to_string(),
        "ino".to_string(),
        "mtime_sec".to_string(),
        "mtime_nsec".to_string(),
        "ctime_sec".to_string(),
        "ctime_nsec".to_string(),
        "envelope".to_string(),
    ];
    for (_, col_name) in tracked {
        cols.push(format!("\"{col_name}\""));
    }
    let placeholders = (1..=cols.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "INSERT OR REPLACE INTO entries ({}) VALUES ({placeholders})",
        cols.join(", ")
    )
}

fn upsert_single_row(
    upsert: &mut rusqlite::Statement<'_>,
    tracked: &[(String, String)],
    entry: &ScannedEntry,
    raw_env: Option<&[u8]>,
) -> Result<(), String> {
    let (env_text, parsed_map) = parse_envelope_map(raw_env);
    let ext_val = if entry.info.extension.is_empty() {
        SqlValue::Null
    } else {
        SqlValue::Text(entry.info.extension.clone())
    };
    let created_val = match &entry.info.created_at_iso {
        Some(s) => SqlValue::Text(s.clone()),
        None => SqlValue::Null,
    };

    let mut params_vec: Vec<SqlValue> = Vec::with_capacity(14 + tracked.len());
    params_vec.push(SqlValue::Text(entry.info.rel_path.clone()));
    params_vec.push(SqlValue::Text(entry.info.filename.clone()));
    params_vec.push(ext_val);
    params_vec.push(SqlValue::Integer(entry.info.size as i64));
    params_vec.push(created_val);
    params_vec.push(SqlValue::Text(entry.info.mtime_iso.clone()));
    params_vec.push(SqlValue::Integer(if entry.info.is_dir { 1 } else { 0 }));
    params_vec.push(SqlValue::Integer(entry.stat.dev));
    params_vec.push(SqlValue::Integer(entry.stat.ino));
    params_vec.push(SqlValue::Integer(entry.stat.mtime_sec));
    params_vec.push(SqlValue::Integer(entry.stat.mtime_nsec));
    params_vec.push(SqlValue::Integer(entry.stat.ctime_sec));
    params_vec.push(SqlValue::Integer(entry.stat.ctime_nsec));
    params_vec.push(match env_text {
        Some(s) => SqlValue::Text(s),
        None => SqlValue::Null,
    });

    for (storage_key, _) in tracked {
        let v = parsed_map
            .as_ref()
            .and_then(|map| map.get(storage_key))
            .map(json_to_sql_value)
            .unwrap_or(SqlValue::Null);
        params_vec.push(v);
    }

    upsert
        .execute(rusqlite::params_from_iter(params_vec))
        .map_err(|e| format!("Failed to upsert entry {}: {e}", entry.info.rel_path))?;

    Ok(())
}

/// Write-through helper for `xmeta set/unset/patch/clear`.
/// Walks ancestor directories and updates any existing default index DBs.
pub fn write_through_for_target(path: &Path, namespace: &str) {
    let Ok(canonical) = fs::canonicalize(path) else {
        return;
    };
    let ignores: Vec<String> = DEFAULT_IGNORES.iter().map(|s| (*s).to_string()).collect();
    let mut ancestor = canonical.parent();
    while let Some(dir) = ancestor {
        if let Some(db_path) = index_db_path(dir, namespace, &ignores) {
            if db_path.is_file() {
                if let Ok(rel) = canonical.strip_prefix(dir) {
                    let rel_posix = to_posix_path(rel);
                    if let Ok(mut store) = IndexStore::open(
                        dir.to_path_buf(),
                        namespace.to_string(),
                        ignores.clone(),
                        &IndexMode::Path(db_path),
                    ) {
                        let _ = store.upsert_path(&rel_posix);
                    }
                }
            }
        }
        ancestor = dir.parent();
    }
}

pub fn status(root: &Path, namespace: &str) -> Result<IndexStatus, String> {
    let ignores: Vec<String> = DEFAULT_IGNORES.iter().map(|s| (*s).to_string()).collect();
    let db_path = index_db_path(root, namespace, &ignores)
        .ok_or_else(|| "Could not determine index cache directory".to_string())?;
    if !db_path.is_file() {
        return Ok(IndexStatus {
            db_path: db_path.to_string_lossy().into_owned(),
            exists: false,
            entries: 0,
            indexed_columns: Vec::new(),
            last_sync_ms: None,
            size_bytes: 0,
        });
    }
    let size_bytes = fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
    let store = IndexStore::open(
        root.to_path_buf(),
        namespace.to_string(),
        ignores,
        &IndexMode::Path(db_path.clone()),
    )?;
    let entries: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
        .unwrap_or(0);
    let last_sync_ms = store
        .meta_value("last_sync_ms")
        .and_then(|s| s.parse::<u64>().ok());
    let indexed_columns = store
        .tracked_columns
        .iter()
        .map(|(k, _)| k.clone())
        .collect();
    Ok(IndexStatus {
        db_path: db_path.to_string_lossy().into_owned(),
        exists: true,
        entries: entries as usize,
        indexed_columns,
        last_sync_ms,
        size_bytes,
    })
}

pub fn clear(root: &Path, namespace: &str) -> Result<PathBuf, String> {
    let ignores: Vec<String> = DEFAULT_IGNORES.iter().map(|s| (*s).to_string()).collect();
    let db_path = index_db_path(root, namespace, &ignores)
        .ok_or_else(|| "Could not determine index cache directory".to_string())?;
    if db_path.exists() {
        drop(IndexStore::open(
            root.to_path_buf(),
            namespace.to_string(),
            ignores,
            &IndexMode::Path(db_path.clone()),
        )?);
        fs::remove_file(&db_path).map_err(|e| e.to_string())?;
    }
    Ok(db_path)
}

/// Streaming cursor backed by a prepared `sqlite3_stmt` on the external index DB.
pub struct IndexedCursor {
    stmt: *mut ffi::sqlite3_stmt,
    custom_col_count: usize,
    pub current: Option<(FileInfo, Vec<IndexedValue>)>,
    pub rowid: i64,
}

impl IndexedCursor {
    fn prepare_and_step(
        conn: &Connection,
        sql: &str,
        args: &[IndexedValue],
        custom_col_count: usize,
    ) -> Result<Self, String> {
        let c_sql = CString::new(sql).map_err(|_| "Index SQL contains NUL byte".to_string())?;
        let mut stmt: *mut ffi::sqlite3_stmt = std::ptr::null_mut();
        let rc = unsafe {
            ffi::sqlite3_prepare_v2(
                conn.handle(),
                c_sql.as_ptr(),
                sql.len() as c_int,
                &mut stmt,
                std::ptr::null_mut(),
            )
        };
        if rc != ffi::SQLITE_OK || stmt.is_null() {
            return Err(format!("Failed to prepare index query (rc={rc}): {sql}"));
        }

        let mut cursor = Self {
            stmt,
            custom_col_count,
            current: None,
            rowid: 0,
        };

        for (i, val) in args.iter().enumerate() {
            let idx = (i + 1) as c_int;
            let rc = unsafe {
                match val {
                    IndexedValue::Unsupported => return Err("Unsupported index argument".into()),
                    IndexedValue::Null => ffi::sqlite3_bind_null(cursor.stmt, idx),
                    IndexedValue::Integer(n) => ffi::sqlite3_bind_int64(cursor.stmt, idx, *n),
                    IndexedValue::Real(f) => ffi::sqlite3_bind_double(cursor.stmt, idx, *f),
                    IndexedValue::Text(s) => ffi::sqlite3_bind_text(
                        cursor.stmt,
                        idx,
                        s.as_ptr().cast::<c_char>(),
                        s.len() as c_int,
                        ffi::SQLITE_TRANSIENT(),
                    ),
                }
            };
            if rc != ffi::SQLITE_OK {
                return Err(format!("Failed to bind index parameter {idx} (rc={rc})"));
            }
        }

        cursor.step()?;
        Ok(cursor)
    }

    pub fn step(&mut self) -> Result<(), String> {
        let rc = unsafe { ffi::sqlite3_step(self.stmt) };
        if rc == ffi::SQLITE_DONE {
            self.current = None;
            return Ok(());
        }
        if rc != ffi::SQLITE_ROW {
            self.current = None;
            return Err(format!("Index cursor step failed (rc={rc})"));
        }

        self.rowid += 1;
        let rel_path = unsafe { read_col_string(self.stmt, 0) }.unwrap_or_default();
        let filename = unsafe { read_col_string(self.stmt, 1) }.unwrap_or_default();
        let extension = unsafe { read_col_string(self.stmt, 2) }.unwrap_or_default();
        let size = unsafe { ffi::sqlite3_column_int64(self.stmt, 3) } as u64;
        let created_at_iso = unsafe { read_col_string(self.stmt, 4) };
        let mtime_iso = unsafe { read_col_string(self.stmt, 5) }.unwrap_or_default();
        let is_dir = unsafe { ffi::sqlite3_column_int(self.stmt, 6) } != 0;

        let mut custom = Vec::with_capacity(self.custom_col_count);
        for i in 0..self.custom_col_count {
            let col_idx = (7 + i) as c_int;
            let val = unsafe {
                match ffi::sqlite3_column_type(self.stmt, col_idx) {
                    ffi::SQLITE_NULL => IndexedValue::Null,
                    ffi::SQLITE_INTEGER => {
                        IndexedValue::Integer(ffi::sqlite3_column_int64(self.stmt, col_idx))
                    }
                    ffi::SQLITE_FLOAT => {
                        IndexedValue::Real(ffi::sqlite3_column_double(self.stmt, col_idx))
                    }
                    _ => {
                        IndexedValue::Text(read_col_string(self.stmt, col_idx).unwrap_or_default())
                    }
                }
            };
            custom.push(val);
        }

        self.current = Some((
            FileInfo {
                rel_path,
                filename,
                extension,
                size,
                created_at_iso,
                mtime_iso,
                is_dir,
            },
            custom,
        ));
        Ok(())
    }

    pub fn is_eof(&self) -> bool {
        self.current.is_none()
    }
}

impl Drop for IndexedCursor {
    fn drop(&mut self) {
        if !self.stmt.is_null() {
            unsafe {
                ffi::sqlite3_finalize(self.stmt);
            }
            self.stmt = std::ptr::null_mut();
        }
    }
}

unsafe fn read_col_string(stmt: *mut ffi::sqlite3_stmt, col: c_int) -> Option<String> {
    if ffi::sqlite3_column_type(stmt, col) == ffi::SQLITE_NULL {
        return None;
    }
    let ptr = ffi::sqlite3_column_text(stmt, col);
    if ptr.is_null() {
        return Some(String::new());
    }
    let len = ffi::sqlite3_column_bytes(stmt, col) as usize;
    let slice = std::slice::from_raw_parts(ptr, len);
    Some(String::from_utf8_lossy(slice).into_owned())
}

pub(crate) unsafe fn decode_collation_name(raw: *const c_char) -> Option<Collation> {
    if raw.is_null() {
        return Some(Collation::Binary);
    }
    let name = unsafe { CStr::from_ptr(raw) }.to_str().ok()?;
    if name.eq_ignore_ascii_case("BINARY") {
        Some(Collation::Binary)
    } else if name.eq_ignore_ascii_case("NOCASE") {
        Some(Collation::NoCase)
    } else if name.eq_ignore_ascii_case("RTRIM") {
        Some(Collation::RTrim)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::properties;
    use serde_json::json;

    #[test]
    fn incremental_sync_detects_external_xattr_and_fs_changes() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let db_path = cache.path().join("test.db");
        let ns = "space.eidos.test";

        let f1 = root.path().join("a.md");
        let f2 = root.path().join("b.md");
        fs::write(&f1, "hello").unwrap();
        fs::write(&f2, "world").unwrap();

        let mut map = Map::new();
        map.insert("rating".into(), json!(3));
        map.insert("status".into(), json!("active"));
        map.insert("tags".into(), json!(["design", "urgent"]));
        properties::patch(&f1, ns, map, &[]).unwrap();

        let cols = vec![
            ColumnDef {
                name: "rating".into(),
                data_type: "INTEGER".into(),
                storage_key: "rating".into(),
            },
            ColumnDef {
                name: "status".into(),
                data_type: "TEXT".into(),
                storage_key: "status".into(),
            },
            ColumnDef {
                name: "tags".into(),
                data_type: "TEXT".into(),
                storage_key: "tags".into(),
            },
        ];

        let mut store = IndexStore::open(
            root.path().to_path_buf(),
            ns.to_string(),
            vec![],
            &IndexMode::Path(db_path.clone()),
        )
        .unwrap();
        store.ensure_columns(&cols).unwrap();

        let s1 = store.sync(&IndexMode::Auto, 0).unwrap();
        assert_eq!(s1.total, 2);
        assert_eq!(s1.added, 2);
        assert_eq!(s1.updated, 0);

        // Second sync with no changes should be a no-op
        let s2 = store.sync(&IndexMode::Auto, 0).unwrap();
        assert_eq!(s2.added, 0);
        assert_eq!(s2.updated, 0);
        assert_eq!(s2.removed, 0);

        // External xattr update changes ctime on Unix
        std::thread::sleep(std::time::Duration::from_millis(5));
        let mut map2 = Map::new();
        map2.insert("rating".into(), json!(5));
        properties::patch(&f1, ns, map2, &[]).unwrap();
        fs::remove_file(&f2).unwrap();

        let s3 = store.sync(&IndexMode::Auto, 0).unwrap();
        assert_eq!(s3.updated, 1);
        assert_eq!(s3.removed, 1);

        // Query via streaming cursor
        let plan = QueryPlan {
            constraints: vec![PushedConstraint {
                col_sql: format!("\"{}\"", custom_column_sql_name("rating")),
                op: ConstraintOp::Ge,
                affinity: None,
                collation: Collation::Binary,
                arg_index: Some(0),
            }],
            order_by: vec![],
        };
        let mut cursor = store
            .open_cursor(&plan, &[IndexedValue::Integer(5)], &cols)
            .unwrap();
        assert!(!cursor.is_eof());
        let (info, vals) = cursor.current.as_ref().unwrap();
        assert_eq!(info.rel_path, "a.md");
        assert_eq!(vals[0], IndexedValue::Integer(5));
        cursor.step().unwrap();
        assert!(cursor.is_eof());
    }

    #[test]
    fn adding_new_column_backfills_from_stored_envelope() {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let db_path = cache.path().join("backfill.db");
        let ns = "space.eidos.test";

        let f1 = root.path().join("note.md");
        fs::write(&f1, "body").unwrap();
        let mut map = Map::new();
        map.insert("rating".into(), json!(4));
        map.insert("priority".into(), json!("P0"));
        properties::patch(&f1, ns, map, &[]).unwrap();

        let mut store = IndexStore::open(
            root.path().to_path_buf(),
            ns.to_string(),
            vec![],
            &IndexMode::Path(db_path),
        )
        .unwrap();
        let col_rating = vec![ColumnDef {
            name: "rating".into(),
            data_type: "INTEGER".into(),
            storage_key: "rating".into(),
        }];
        store.ensure_columns(&col_rating).unwrap();
        store.sync(&IndexMode::Auto, 0).unwrap();

        // Add priority column without re-syncing disk
        let cols_both = vec![
            col_rating[0].clone(),
            ColumnDef {
                name: "priority".into(),
                data_type: "TEXT".into(),
                storage_key: "priority".into(),
            },
        ];
        store.ensure_columns(&cols_both).unwrap();

        let plan = QueryPlan {
            constraints: vec![PushedConstraint {
                col_sql: format!("\"{}\"", custom_column_sql_name("priority")),
                op: ConstraintOp::Eq,
                affinity: None,
                collation: Collation::Binary,
                arg_index: Some(0),
            }],
            order_by: vec![],
        };
        let cursor = store
            .open_cursor(&plan, &[IndexedValue::Text("P0".into())], &cols_both)
            .unwrap();
        assert!(!cursor.is_eof());
        let (_, vals) = cursor.current.as_ref().unwrap();
        assert_eq!(vals[1], IndexedValue::Text("P0".into()));
    }
}
