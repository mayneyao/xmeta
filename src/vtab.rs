use crate::fs_scanner::{lookup_file, scan_directory, FileInfo};
use crate::index::{
    custom_column_sql_name, decode_collation_name, Collation, ConstraintOp, IndexStore,
    IndexedCursor, IndexedValue, PushedConstraint, QueryPlan,
};
use crate::meta::{
    clear_metadata, read_envelope, read_metadata, read_metadata_nofollow, restore_envelope,
    write_metadata,
};
use crate::schema::{IndexMode, VTabConfig};

use sha2::{Digest, Sha256};
use sqlite_loadable::api::{
    result_double, result_int, result_int64, result_null, result_text, value_bytes, value_double,
    value_int64, value_text, value_type, ValueType,
};
use sqlite_loadable::ext::*;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::path::PathBuf;
use std::slice;

// Only system columns whose exact SQLite values are already in FileInfo.
// SQLite supplies aOrderBy only for the declared (BINARY) collation and the
// default NULL ordering. Rust text comparison matches BINARY only in UTF-8
// databases, so other database encodings retain SQLite's sorter as well.
fn compare_system_column(a: &FileInfo, b: &FileInfo, column: usize) -> std::cmp::Ordering {
    match column {
        COL__ID | COL_ID | COL_PATH => a.rel_path.cmp(&b.rel_path),
        COL_NAME => a.filename.cmp(&b.filename),
        // Missing extensions are stored as an empty string in FileInfo and
        // exposed as SQL NULL. Both sort before nonempty text in ascending order.
        COL_EXTENSION => a.extension.cmp(&b.extension),
        COL_SIZE => (a.size as i64).cmp(&(b.size as i64)),
        COL__CREATED_AT => a.created_at_iso.cmp(&b.created_at_iso),
        COL__UPDATED_AT | COL_MTIME => a.mtime_iso.cmp(&b.mtime_iso),
        COL_IS_DIR => a.is_dir.cmp(&b.is_dir),
        _ => unreachable!("unsupported system sort column"),
    }
}

fn supports_system_sort(column: c_int) -> bool {
    matches!(
        column as usize,
        COL__ID
            | COL_ID
            | COL_PATH
            | COL_NAME
            | COL_EXTENSION
            | COL_SIZE
            | COL__CREATED_AT
            | COL__UPDATED_AT
            | COL_MTIME
            | COL_IS_DIR
    )
}

unsafe fn database_uses_utf8(db: *mut sqlite3) -> bool {
    let mut statement = std::ptr::null_mut();
    if sqlite3ext_prepare_v2(
        db,
        c"PRAGMA encoding".as_ptr(),
        -1,
        &mut statement,
        std::ptr::null_mut(),
    ) != SQLITE_OK
    {
        return false;
    }
    let utf8 = if sqlite3ext_step(statement) == 100 {
        let value = sqlite3ext_column_text(statement, 0);
        !value.is_null() && CStr::from_ptr(value.cast()).to_bytes() == b"UTF-8"
    } else {
        false
    };
    sqlite3ext_finalize(statement);
    utf8
}

// database_list also handles attached databases: argv[1] names the schema that
// owns this virtual table, which need not be main.
unsafe fn database_directory(db: *mut sqlite3, schema: &str) -> Result<Option<PathBuf>, String> {
    let sql = CString::new("PRAGMA database_list").unwrap();
    let mut statement = std::ptr::null_mut();
    if sqlite3ext_prepare_v2(db, sql.as_ptr(), -1, &mut statement, std::ptr::null_mut())
        != SQLITE_OK
    {
        return Err("Could not resolve fs_meta database directory".into());
    }
    let mut directory = None;
    let result = loop {
        let rc = sqlite3ext_step(statement);
        if rc == 101 {
            break Ok(directory);
        }
        if rc != 100 {
            break Err("Could not read fs_meta database directory".into());
        }
        let name = sqlite3ext_column_text(statement, 1);
        let file = sqlite3ext_column_text(statement, 2);
        if !name.is_null()
            && !file.is_null()
            && CStr::from_ptr(name.cast()).to_bytes() == schema.as_bytes()
        {
            let file = CStr::from_ptr(file.cast())
                .to_str()
                .map_err(|_| "Database path is not UTF-8");
            match file {
                Ok(file) if !file.is_empty() => {
                    directory = PathBuf::from(file).parent().map(|p| p.to_path_buf())
                }
                Ok(_) => {}
                Err(error) => break Err(error.into()),
            }
        }
    };
    sqlite3ext_finalize(statement);
    result
}

pub const SQLITE_OK: c_int = 0;
pub const SQLITE_ERROR: c_int = 1;

pub const SYSTEM_COLUMNS_COUNT: usize = 14;
pub const COL__ID: usize = 0;
pub const COL_ID: usize = 1;
pub const COL_NAME: usize = 2;
pub const COL_EXTENSION: usize = 3;
pub const COL_SIZE: usize = 4;
pub const COL__CREATED_AT: usize = 5;
pub const COL__UPDATED_AT: usize = 6;
pub const COL_MTIME: usize = 7;
pub const COL_PATH: usize = 8;
pub const COL_IS_DIR: usize = 9;
pub const COL_FILE: usize = 10;
pub const COL_MIMETYPE: usize = 11;
pub const COL_MIME_TYPE: usize = 12;
pub const COL_REMOVE_KEY: usize = 13;

pub fn deterministic_uuid_v7(path: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(path.as_bytes());
    let result = hasher.finalize();

    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&result[0..16]);

    // Set version to 7 (0b0111_xxxx in high nibble of byte 6)
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    // Set variant to RFC 4122 (0b10xx_xxxx in byte 8)
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    )
}

pub fn guess_media_type(ext: &str) -> &'static str {
    match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        "tiff" | "tif" => "image/tiff",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "tar" => "application/x-tar",
        "gz" | "gzip" => "application/gzip",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "json" => "application/json",
        "xml" => "application/xml",
        "yaml" | "yml" => "text/yaml",
        "md" | "markdown" => "text/markdown",
        "txt" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" | "cjs" => "text/javascript",
        "ts" | "mts" | "cts" => "text/typescript",
        "tsx" | "jsx" => "text/javascript",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        _ => "application/octet-stream",
    }
}

pub fn encode_uri_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for b in path.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                encoded.push(b as char);
            }
            _ => {
                use std::fmt::Write;
                let _ = write!(encoded, "%{:02X}", b);
            }
        }
    }
    encoded
}

pub fn format_file_entry(rel_path: &str, filename: &str, ext: &str, size: u64) -> String {
    format_file_entry_with_uri(rel_path, rel_path, filename, ext, size)
}

fn format_file_entry_with_uri(
    rel_path: &str,
    uri_path: &str,
    filename: &str,
    ext: &str,
    size: u64,
) -> String {
    let id = deterministic_uuid_v7(rel_path);
    let media_type = guess_media_type(ext);
    let size_str = size.to_string();
    let uri = encode_uri_path(uri_path);

    let mut entry = BTreeMap::new();
    entry.insert("id", id.as_str());
    entry.insert("mediaType", media_type);
    entry.insert("name", filename);
    entry.insert("size", size_str.as_str());
    entry.insert("uri", uri.as_str());

    serde_json::to_string(&vec![entry]).unwrap_or_else(|_| "[]".to_string())
}

#[repr(C)]
pub struct FsMetaVTab {
    pub base: sqlite3_vtab,
    pub config: VTabConfig,
    pub attachment_prefix: PathBuf,
    database_uses_utf8: bool,
    index: Option<IndexStore>,
    active_cursors: usize,
    journal: Vec<(PathBuf, Option<Vec<u8>>)>,
    savepoints: BTreeMap<c_int, usize>,
    dirty_rel_paths: Vec<String>,
    dirty_savepoints: BTreeMap<c_int, usize>,
}

enum CursorBackend {
    Vec {
        rows: Vec<FileInfo>,
        rowids: Vec<i64>,
        current_idx: usize,
        cached_meta: Option<HashMap<String, serde_json::Value>>,
        cached_meta_idx: usize,
    },
    Indexed(IndexedCursor),
}

#[repr(C)]
pub struct FsMetaCursor {
    pub base: sqlite3_vtab_cursor,
    backend: CursorBackend,
    counted_active: bool,
}

unsafe extern "C" fn vtab_connect(
    db: *mut sqlite3,
    _p_aux: *mut c_void,
    argc: c_int,
    argv: *const *const c_char,
    pp_vtab: *mut *mut sqlite3_vtab,
    pz_err: *mut *mut c_char,
) -> c_int {
    let raw_args = slice::from_raw_parts(argv, argc as usize);
    let mut args = Vec::with_capacity(argc as usize);
    for arg in raw_args {
        if arg.is_null() {
            continue;
        }
        if let Ok(s) = CStr::from_ptr(*arg).to_str() {
            args.push(s.to_string());
        }
    }

    if args.len() < 3 {
        return SQLITE_ERROR as c_int;
    }

    let table_name = &args[2];
    let module_args = if args.len() > 3 { &args[3..] } else { &[] };

    let mut attachment_prefix = PathBuf::new();
    let config = match VTabConfig::parse(module_args).and_then(|mut config| {
        let directory = database_directory(db, &args[1])?;
        attachment_prefix = if directory.is_none() {
            PathBuf::new()
        } else if config.root.is_relative() {
            config.root.clone()
        } else {
            directory
                .as_ref()
                .and_then(|base| config.root.strip_prefix(base).ok())
                .unwrap_or(&config.root)
                .to_path_buf()
        };
        if config.root.is_relative() {
            if let Some(directory) = directory {
                config.root = directory.join(&config.root);
            }
        }
        if !config.fields_explicit {
            config.custom_columns = crate::folder_schema::read(&config.root, &config.namespace)
                .map_err(|error| format!("Could not read folder schema: {error}"))?
                .columns()?;
        }
        Ok(config)
    }) {
        Ok(c) => c,
        Err(err_msg) => {
            let c_err = CString::new(err_msg.replace('%', "%%")).unwrap_or_default();
            *pz_err = sqlite3ext_mprintf(c_err.as_ptr());
            return SQLITE_ERROR as c_int;
        }
    };

    let declare_sql = config.to_declare_sql(table_name);
    let c_sql = match CString::new(declare_sql) {
        Ok(s) => s,
        Err(_) => return SQLITE_ERROR as c_int,
    };

    let rc = sqlite3ext_declare_vtab(db, c_sql.as_ptr());
    if rc != SQLITE_OK as c_int {
        return rc;
    }

    let index = match &config.index_mode {
        IndexMode::None => None,
        IndexMode::Path(_) => {
            match IndexStore::open(
                config.root.clone(),
                config.namespace.clone(),
                config.ignore_patterns.clone(),
                &config.index_mode,
            )
            .and_then(|mut store| {
                store.ensure_columns(&config.custom_columns)?;
                Ok(store)
            }) {
                Ok(store) => Some(store),
                Err(err_msg) => {
                    let c_err = CString::new(err_msg.replace('%', "%%")).unwrap_or_default();
                    *pz_err = sqlite3ext_mprintf(c_err.as_ptr());
                    return SQLITE_ERROR as c_int;
                }
            }
        }
        IndexMode::Auto | IndexMode::Cached => IndexStore::open(
            config.root.clone(),
            config.namespace.clone(),
            config.ignore_patterns.clone(),
            &config.index_mode,
        )
        .and_then(|mut store| {
            store.ensure_columns(&config.custom_columns)?;
            Ok(store)
        })
        .ok(),
    };

    let vtab = Box::new(FsMetaVTab {
        base: sqlite3_vtab {
            pModule: std::ptr::null(),
            nRef: 0,
            zErrMsg: std::ptr::null_mut(),
        },
        config,
        attachment_prefix,
        database_uses_utf8: database_uses_utf8(db),
        index,
        active_cursors: 0,
        journal: Vec::new(),
        savepoints: BTreeMap::new(),
        dirty_rel_paths: Vec::new(),
        dirty_savepoints: BTreeMap::new(),
    });

    *pp_vtab = Box::into_raw(vtab) as *mut sqlite3_vtab;
    SQLITE_OK as c_int
}

unsafe extern "C" fn vtab_disconnect(p_vtab: *mut sqlite3_vtab) -> c_int {
    if !p_vtab.is_null() {
        let _ = Box::from_raw(p_vtab as *mut FsMetaVTab);
    }
    SQLITE_OK as c_int
}

unsafe extern "C" fn vtab_destroy(p: *mut sqlite3_vtab) -> c_int {
    // SQLite disconnects dropped tables before rollback callbacks. Never discard
    // a journal: the caller must commit/rollback its data writes before DDL.
    if !(&*(p as *mut FsMetaVTab)).journal.is_empty() {
        return SQLITE_ERROR;
    }
    vtab_disconnect(p)
}

fn column_to_index_sql(vtab: &FsMetaVTab, i_col: c_int) -> Option<(String, Option<String>, bool)> {
    if i_col < 0 {
        return None;
    }
    let col = i_col as usize;
    match col {
        COL__ID | COL_ID | COL_PATH => Some(("id".into(), None, false)),
        COL_NAME => Some(("name".into(), None, false)),
        COL_EXTENSION => Some(("extension".into(), None, false)),
        COL_SIZE => Some(("size".into(), None, true)),
        COL__CREATED_AT => Some(("created_at".into(), None, false)),
        COL__UPDATED_AT | COL_MTIME => Some(("mtime".into(), None, false)),
        COL_IS_DIR => Some(("is_dir".into(), None, true)),
        _ if col >= SYSTEM_COLUMNS_COUNT => {
            let custom_idx = col - SYSTEM_COLUMNS_COUNT;
            let def = vtab.config.custom_columns.get(custom_idx)?;
            let sql_name = format!("\"{}\"", custom_column_sql_name(&def.storage_key));
            Some((sql_name, Some(def.storage_key.clone()), false))
        }
        _ => None,
    }
}

unsafe fn sqlite_value_to_indexed(val: *mut sqlite3_value) -> IndexedValue {
    match value_type(&val) {
        ValueType::Null => IndexedValue::Null,
        ValueType::Integer => IndexedValue::Integer(value_int64(&val)),
        ValueType::Float => IndexedValue::Real(value_double(&val)),
        ValueType::Text => IndexedValue::Text(value_text(&val).unwrap_or_default().to_owned()),
        ValueType::Blob => IndexedValue::Unsupported,
    }
}

unsafe extern "C" fn vtab_best_index(
    p_vtab: *mut sqlite3_vtab,
    p_idx_info: *mut sqlite3_index_info,
) -> c_int {
    let vtab = &*(p_vtab as *const FsMetaVTab);
    let info = &mut *p_idx_info;
    let n_constraints = info.nConstraint as usize;
    let constraints = slice::from_raw_parts(info.aConstraint, n_constraints);
    let usages = slice::from_raw_parts_mut(info.aConstraintUsage, n_constraints);

    // Look for equality constraint on _id (col 0), id (col 1), or path (col 8)
    let mut point_lookup_idx = None;
    for (i, c) in constraints.iter().enumerate() {
        if c.usable != 0
            && (c.iColumn == COL__ID as i32
                || c.iColumn == COL_ID as i32
                || c.iColumn == COL_PATH as i32)
            && c.op == 2
        {
            // op 2 is SQLITE_INDEX_CONSTRAINT_EQ
            point_lookup_idx = Some(i);
            break;
        }
    }

    if let Some(i) = point_lookup_idx {
        usages[i].argvIndex = 1;
        usages[i].omit = 1;
        info.idxNum = 1; // 1 represents point lookup
        info.estimatedCost = 1.0;
        info.estimatedRows = 1;
        return SQLITE_OK as c_int;
    }

    if vtab.index.is_some() {
        let mut pushed_constraints = Vec::new();
        let mut next_arg_index: c_int = 1;
        let mut has_selective = false;
        let mut has_range = false;

        for (i, c) in constraints.iter().enumerate() {
            if c.usable == 0 {
                continue;
            }
            let Some((col_sql, storage_key, is_numeric_sys)) = column_to_index_sql(vtab, c.iColumn)
            else {
                continue;
            };

            match c.op {
                2 | 4 | 8 | 16 | 32 => {
                    // Range ops on text/custom columns depend on UTF-8 BINARY ordering.
                    if c.op != 2 && !vtab.database_uses_utf8 && !is_numeric_sys {
                        continue;
                    }
                    let coll_ptr = crate::host_vtab_collation(p_idx_info, i as c_int);
                    let Some(collation) = decode_collation_name(coll_ptr) else {
                        continue;
                    };
                    if c.op != 2 && collation != Collation::Binary && !is_numeric_sys {
                        continue;
                    }
                    let op = match c.op {
                        2 => {
                            has_selective = true;
                            ConstraintOp::Eq
                        }
                        4 => {
                            has_range = true;
                            ConstraintOp::Gt
                        }
                        8 => {
                            has_range = true;
                            ConstraintOp::Le
                        }
                        16 => {
                            has_range = true;
                            ConstraintOp::Lt
                        }
                        32 => {
                            has_range = true;
                            ConstraintOp::Ge
                        }
                        _ => unreachable!(),
                    };
                    let arg_idx = (next_arg_index - 1) as usize;
                    usages[i].argvIndex = next_arg_index;
                    usages[i].omit = 0;
                    next_arg_index += 1;
                    pushed_constraints.push(PushedConstraint {
                        affinity: storage_key.as_ref().map(|_| {
                            vtab.config.custom_columns[c.iColumn as usize - SYSTEM_COLUMNS_COUNT]
                                .data_type
                                .clone()
                        }),
                        col_sql,
                        op,
                        collation,
                        arg_index: Some(arg_idx),
                    });
                }
                71 => {
                    // SQLITE_INDEX_CONSTRAINT_ISNULL
                    has_range = true;
                    pushed_constraints.push(PushedConstraint {
                        affinity: None,
                        col_sql,
                        op: ConstraintOp::IsNull,
                        collation: Collation::Binary,
                        arg_index: None,
                    });
                }
                70 => {
                    // SQLITE_INDEX_CONSTRAINT_ISNOTNULL
                    has_range = true;
                    pushed_constraints.push(PushedConstraint {
                        affinity: None,
                        col_sql,
                        op: ConstraintOp::IsNotNull,
                        collation: Collation::Binary,
                        arg_index: None,
                    });
                }
                _ => {}
            }
        }

        let mut order_by = Vec::new();
        if vtab.database_uses_utf8 && info.nOrderBy > 0 {
            let order = slice::from_raw_parts(info.aOrderBy, info.nOrderBy as usize);
            let mut mapped = Vec::with_capacity(order.len());
            let mut all_supported = true;
            for term in order {
                if let Some((col_sql, _, _)) = column_to_index_sql(vtab, term.iColumn) {
                    mapped.push((col_sql, term.desc != 0));
                } else {
                    all_supported = false;
                    break;
                }
            }
            if all_supported {
                order_by = mapped;
                info.orderByConsumed = 1;
            }
        }

        let plan = QueryPlan {
            constraints: pushed_constraints,
            order_by,
        };
        let Ok(allocation) = sqlite_loadable::api::mprintf(&serde_json::to_string(&plan).unwrap())
        else {
            return 7; // SQLITE_NOMEM
        };
        info.idxStr = allocation;
        info.needToFreeIdxStr = 1;
        info.idxNum = 2; // 2 represents indexed query plan
        if has_selective {
            info.estimatedCost = 10.0;
            info.estimatedRows = 20;
        } else if has_range {
            info.estimatedCost = 50.0;
            info.estimatedRows = 50;
        } else if info.orderByConsumed != 0 {
            info.estimatedCost = 100.0;
            info.estimatedRows = 100;
        } else {
            info.estimatedCost = 500.0;
            info.estimatedRows = 100;
        }
        return SQLITE_OK as c_int;
    }

    info.idxNum = 0; // 0 represents full scan
    info.estimatedCost = 1000.0;
    info.estimatedRows = 100;

    if vtab.database_uses_utf8 && info.nOrderBy > 0 {
        let order = slice::from_raw_parts(info.aOrderBy, info.nOrderBy as usize);
        if order.iter().all(|term| supports_system_sort(term.iColumn)) {
            let terms: Vec<(usize, bool)> = order
                .iter()
                .map(|term| (term.iColumn as usize, term.desc != 0))
                .collect();
            let Ok(allocation) =
                sqlite_loadable::api::mprintf(&serde_json::to_string(&terms).unwrap())
            else {
                return 7; // SQLITE_NOMEM
            };
            info.idxStr = allocation;
            info.needToFreeIdxStr = 1;
            info.orderByConsumed = 1;
        }
    }

    SQLITE_OK as c_int
}

unsafe extern "C" fn vtab_open(
    _p_vtab: *mut sqlite3_vtab,
    pp_cursor: *mut *mut sqlite3_vtab_cursor,
) -> c_int {
    let cursor = Box::new(FsMetaCursor {
        base: sqlite3_vtab_cursor {
            pVtab: std::ptr::null_mut(),
        },
        backend: CursorBackend::Vec {
            rows: Vec::new(),
            rowids: Vec::new(),
            current_idx: 0,
            cached_meta: None,
            cached_meta_idx: usize::MAX,
        },
        counted_active: false,
    });
    *pp_cursor = Box::into_raw(cursor) as *mut sqlite3_vtab_cursor;
    SQLITE_OK as c_int
}

unsafe fn release_cursor_active(cursor: &mut FsMetaCursor) {
    if cursor.counted_active {
        if !cursor.base.pVtab.is_null() {
            let vtab = &mut *(cursor.base.pVtab as *mut FsMetaVTab);
            vtab.active_cursors = vtab.active_cursors.saturating_sub(1);
        }
        cursor.counted_active = false;
    }
}

unsafe extern "C" fn vtab_close(p_cursor: *mut sqlite3_vtab_cursor) -> c_int {
    if !p_cursor.is_null() {
        let mut cursor = Box::from_raw(p_cursor as *mut FsMetaCursor);
        release_cursor_active(&mut cursor);
        drop(cursor);
    }
    SQLITE_OK as c_int
}

fn compare_indexed_value(a: &IndexedValue, b: &IndexedValue) -> std::cmp::Ordering {
    fn rank(v: &IndexedValue) -> u8 {
        match v {
            IndexedValue::Null | IndexedValue::Unsupported => 0,
            IndexedValue::Integer(_) | IndexedValue::Real(_) => 1,
            IndexedValue::Text(_) => 2,
        }
    }
    let ra = rank(a);
    let rb = rank(b);
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (IndexedValue::Null, IndexedValue::Null) => std::cmp::Ordering::Equal,
        (IndexedValue::Integer(x), IndexedValue::Integer(y)) => x.cmp(y),
        (IndexedValue::Real(x), IndexedValue::Real(y)) => x.total_cmp(y),
        (IndexedValue::Integer(x), IndexedValue::Real(y)) => (*x as f64).total_cmp(y),
        (IndexedValue::Real(x), IndexedValue::Integer(y)) => x.total_cmp(&(*y as f64)),
        (IndexedValue::Text(x), IndexedValue::Text(y)) => x.cmp(y),
        _ => std::cmp::Ordering::Equal,
    }
}

fn json_val_to_indexed(val: &serde_json::Value) -> IndexedValue {
    match val {
        serde_json::Value::Null => IndexedValue::Null,
        serde_json::Value::Bool(b) => IndexedValue::Integer(if *b { 1 } else { 0 }),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                IndexedValue::Integer(i)
            } else if let Some(f) = n.as_f64() {
                IndexedValue::Real(f)
            } else {
                IndexedValue::Null
            }
        }
        serde_json::Value::String(s) => IndexedValue::Text(s.clone()),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            IndexedValue::Text(serde_json::to_string(val).unwrap_or_default())
        }
    }
}

unsafe extern "C" fn vtab_filter(
    p_cursor: *mut sqlite3_vtab_cursor,
    idx_num: c_int,
    idx_str: *const c_char,
    argc: c_int,
    argv: *mut *mut sqlite3_value,
) -> c_int {
    let cursor = &mut *(p_cursor as *mut FsMetaCursor);
    let vtab = &mut *((*p_cursor).pVtab as *mut FsMetaVTab);

    release_cursor_active(cursor);

    if idx_num == 2 && !idx_str.is_null() {
        let plan: QueryPlan = serde_json::from_slice(CStr::from_ptr(idx_str).to_bytes()).unwrap();

        if vtab.journal.is_empty() {
            if let Some(store) = vtab.index.as_mut() {
                let raw_args = if argc > 0 {
                    slice::from_raw_parts(argv, argc as usize)
                } else {
                    &[]
                };
                let arg_vals: Vec<IndexedValue> = raw_args
                    .iter()
                    .map(|&v| sqlite_value_to_indexed(v))
                    .collect();

                let sync_ok = if vtab.active_cursors == 0 {
                    store
                        .sync(&vtab.config.index_mode, vtab.config.index_ttl_ms)
                        .is_ok()
                } else {
                    true
                };
                if sync_ok {
                    if let Ok(idx_cursor) =
                        store.open_cursor(&plan, &arg_vals, &vtab.config.custom_columns)
                    {
                        cursor.backend = CursorBackend::Indexed(idx_cursor);
                        vtab.active_cursors += 1;
                        cursor.counted_active = true;
                        return SQLITE_OK as c_int;
                    }
                }
            }
        }

        // Fallback for uncommitted writes inside an active transaction or index error:
        // live scan and honor plan.order_by in memory so orderByConsumed=1 holds.
        let mut rows = scan_directory(&vtab.config.root, &vtab.config.ignore_patterns);
        let mut rowids = Vec::new();
        if !plan.order_by.is_empty() {
            let mut key_map: HashMap<String, String> = HashMap::new();
            for col in &vtab.config.custom_columns {
                key_map.insert(
                    format!("\"{}\"", custom_column_sql_name(&col.storage_key)),
                    col.storage_key.clone(),
                );
            }
            let needs_meta = plan
                .order_by
                .iter()
                .any(|(col, _)| key_map.contains_key(col));
            let metas: Vec<Option<HashMap<String, serde_json::Value>>> = if needs_meta {
                rows.iter()
                    .map(|f| {
                        read_metadata_nofollow(
                            &vtab.config.root.join(&f.rel_path),
                            &vtab.config.namespace,
                        )
                        .ok()
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let mut indexed: Vec<usize> = (0..rows.len()).collect();
            indexed.sort_by(|&ia, &ib| {
                let a = &rows[ia];
                let b = &rows[ib];
                for (col_sql, descending) in &plan.order_by {
                    let ordering = match col_sql.as_str() {
                        "id" => a.rel_path.cmp(&b.rel_path),
                        "name" => a.filename.cmp(&b.filename),
                        "extension" => a.extension.cmp(&b.extension),
                        "size" => (a.size as i64).cmp(&(b.size as i64)),
                        "created_at" => a.created_at_iso.cmp(&b.created_at_iso),
                        "mtime" => a.mtime_iso.cmp(&b.mtime_iso),
                        "is_dir" => a.is_dir.cmp(&b.is_dir),
                        other => {
                            if let Some(storage_key) = key_map.get(other) {
                                let va = metas
                                    .get(ia)
                                    .and_then(|m| m.as_ref())
                                    .and_then(|m| m.get(storage_key))
                                    .map(json_val_to_indexed)
                                    .unwrap_or(IndexedValue::Null);
                                let vb = metas
                                    .get(ib)
                                    .and_then(|m| m.as_ref())
                                    .and_then(|m| m.get(storage_key))
                                    .map(json_val_to_indexed)
                                    .unwrap_or(IndexedValue::Null);
                                compare_indexed_value(&va, &vb)
                            } else {
                                std::cmp::Ordering::Equal
                            }
                        }
                    };
                    if !ordering.is_eq() {
                        return if *descending {
                            ordering.reverse()
                        } else {
                            ordering
                        };
                    }
                }
                std::cmp::Ordering::Equal
            });
            let mut sorted_rows = Vec::with_capacity(rows.len());
            for idx in indexed {
                rowids.push((idx + 1) as i64);
                sorted_rows.push(rows[idx].clone());
            }
            rows = sorted_rows;
        }
        cursor.backend = CursorBackend::Vec {
            rows,
            rowids,
            current_idx: 0,
            cached_meta: None,
            cached_meta_idx: usize::MAX,
        };
        return SQLITE_OK as c_int;
    }

    let mut rows = Vec::new();
    let mut rowids = Vec::new();

    if idx_num == 1 && argc > 0 {
        // Point lookup
        let arg0 = *argv;
        if let Ok(id_str) = value_text(&arg0) {
            if let Some(file_info) = lookup_file(&vtab.config.root, id_str) {
                rows.push(file_info);
            }
        }
    } else {
        // Full directory scan
        rows = scan_directory(&vtab.config.root, &vtab.config.ignore_patterns);
    }

    if !idx_str.is_null() {
        let terms: Vec<(usize, bool)> =
            serde_json::from_slice(CStr::from_ptr(idx_str).to_bytes()).unwrap();
        // A stable sort retains enumeration order for equal keys. Do not apply
        // LIMIT/OFFSET here: SQLite must still evaluate every residual filter.
        let mut indexed: Vec<_> = rows.drain(..).enumerate().collect();
        indexed.sort_by(|(_, a), (_, b)| {
            for &(column, descending) in &terms {
                let ordering = compare_system_column(a, b, column);
                if !ordering.is_eq() {
                    return if descending {
                        ordering.reverse()
                    } else {
                        ordering
                    };
                }
            }
            std::cmp::Ordering::Equal
        });
        for (original_index, file) in indexed {
            rowids.push((original_index + 1) as i64);
            rows.push(file);
        }
    }

    cursor.backend = CursorBackend::Vec {
        rows,
        rowids,
        current_idx: 0,
        cached_meta: None,
        cached_meta_idx: usize::MAX,
    };

    SQLITE_OK as c_int
}

unsafe extern "C" fn vtab_next(p_cursor: *mut sqlite3_vtab_cursor) -> c_int {
    let cursor = &mut *(p_cursor as *mut FsMetaCursor);
    match &mut cursor.backend {
        CursorBackend::Vec { current_idx, .. } => {
            *current_idx += 1;
            SQLITE_OK as c_int
        }
        CursorBackend::Indexed(idx_cursor) => {
            if idx_cursor.step().is_ok() {
                SQLITE_OK as c_int
            } else {
                SQLITE_ERROR as c_int
            }
        }
    }
}

unsafe extern "C" fn vtab_eof(p_cursor: *mut sqlite3_vtab_cursor) -> c_int {
    let cursor = &*(p_cursor as *mut FsMetaCursor);
    match &cursor.backend {
        CursorBackend::Vec {
            rows, current_idx, ..
        } => {
            if *current_idx >= rows.len() {
                1
            } else {
                0
            }
        }
        CursorBackend::Indexed(idx_cursor) => {
            if idx_cursor.is_eof() {
                1
            } else {
                0
            }
        }
    }
}

unsafe fn emit_system_column(
    vtab: &FsMetaVTab,
    file: &FileInfo,
    col: usize,
    ctx: *mut sqlite3_context,
) -> bool {
    match col {
        COL__ID | COL_ID | COL_PATH => {
            let _ = result_text(ctx, &file.rel_path);
            true
        }
        COL_NAME => {
            let _ = result_text(ctx, &file.filename);
            true
        }
        COL_EXTENSION if file.extension.is_empty() => {
            result_null(ctx);
            true
        }
        COL_EXTENSION => {
            let _ = result_text(ctx, &file.extension);
            true
        }
        COL_SIZE => {
            result_int64(ctx, file.size as i64);
            true
        }
        COL__CREATED_AT => {
            if let Some(created_at) = &file.created_at_iso {
                let _ = result_text(ctx, created_at);
            } else {
                result_null(ctx);
            }
            true
        }
        COL__UPDATED_AT | COL_MTIME => {
            let _ = result_text(ctx, &file.mtime_iso);
            true
        }
        COL_IS_DIR => {
            result_int(ctx, if file.is_dir { 1 } else { 0 });
            true
        }
        COL_FILE => {
            if file.is_dir {
                result_null(ctx);
            } else {
                let uri = vtab.attachment_prefix.join(&file.rel_path);
                let uri = uri
                    .components()
                    .filter(|component| *component != std::path::Component::CurDir)
                    .collect::<PathBuf>();
                let entry = format_file_entry_with_uri(
                    &file.rel_path,
                    &crate::fs_scanner::to_posix_path(&uri),
                    &file.filename,
                    &file.extension,
                    file.size,
                );
                let _ = result_text(ctx, &entry);
            }
            true
        }
        COL_MIMETYPE | COL_MIME_TYPE => {
            if file.is_dir {
                result_null(ctx);
            } else {
                let media_type = guess_media_type(&file.extension);
                let _ = result_text(ctx, media_type);
            }
            true
        }
        COL_REMOVE_KEY => {
            result_null(ctx);
            true
        }
        _ => false,
    }
}

unsafe extern "C" fn vtab_column(
    p_cursor: *mut sqlite3_vtab_cursor,
    ctx: *mut sqlite3_context,
    i_col: c_int,
) -> c_int {
    let cursor = &mut *(p_cursor as *mut FsMetaCursor);
    let vtab = &*(cursor.base.pVtab as *mut FsMetaVTab);
    let col = i_col as usize;

    match &mut cursor.backend {
        CursorBackend::Indexed(idx_cursor) => {
            let Some((file, custom_vals)) = idx_cursor.current.as_ref() else {
                result_null(ctx);
                return SQLITE_OK as c_int;
            };
            if emit_system_column(vtab, file, col, ctx) {
                return SQLITE_OK as c_int;
            }
            let custom_idx = col - SYSTEM_COLUMNS_COUNT;
            if let Some(val) = custom_vals.get(custom_idx) {
                match val {
                    IndexedValue::Null | IndexedValue::Unsupported => result_null(ctx),
                    IndexedValue::Integer(i) => result_int64(ctx, *i),
                    IndexedValue::Real(f) => result_double(ctx, *f),
                    IndexedValue::Text(s) => {
                        let _ = result_text(ctx, s);
                    }
                }
            } else {
                result_null(ctx);
            }
        }
        CursorBackend::Vec {
            rows,
            current_idx,
            cached_meta,
            cached_meta_idx,
            ..
        } => {
            if *current_idx >= rows.len() {
                result_null(ctx);
                return SQLITE_OK as c_int;
            }
            let file = &rows[*current_idx];
            if emit_system_column(vtab, file, col, ctx) {
                return SQLITE_OK as c_int;
            }
            // User-defined custom metadata column
            let custom_idx = col - SYSTEM_COLUMNS_COUNT;
            if custom_idx < vtab.config.custom_columns.len() {
                let col_name = &vtab.config.custom_columns[custom_idx].storage_key;

                // Lazily load metadata for the current file if not cached
                if *cached_meta_idx != *current_idx {
                    let full_path = vtab.config.root.join(&file.rel_path);
                    *cached_meta = read_metadata_nofollow(&full_path, &vtab.config.namespace).ok();
                    *cached_meta_idx = *current_idx;
                }

                if let Some(ref meta) = cached_meta {
                    if let Some(val) = meta.get(col_name) {
                        match val {
                            serde_json::Value::Null => result_null(ctx),
                            serde_json::Value::Bool(b) => result_int(ctx, if *b { 1 } else { 0 }),
                            serde_json::Value::Number(n) => {
                                if let Some(i) = n.as_i64() {
                                    result_int64(ctx, i);
                                } else if let Some(f) = n.as_f64() {
                                    result_double(ctx, f);
                                } else {
                                    result_null(ctx);
                                }
                            }
                            serde_json::Value::String(s) => {
                                let _ = result_text(ctx, s);
                            }
                            serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                                let serialized = serde_json::to_string(val).unwrap_or_default();
                                let _ = result_text(ctx, &serialized);
                            }
                        }
                        return SQLITE_OK as c_int;
                    }
                }
            }
            result_null(ctx);
        }
    }

    SQLITE_OK as c_int
}

unsafe extern "C" fn vtab_rowid(p_cursor: *mut sqlite3_vtab_cursor, p_rowid: *mut i64) -> c_int {
    let cursor = &*(p_cursor as *mut FsMetaCursor);
    *p_rowid = match &cursor.backend {
        CursorBackend::Vec {
            rowids,
            current_idx,
            ..
        } => rowids
            .get(*current_idx)
            .copied()
            .unwrap_or((*current_idx + 1) as i64),
        CursorBackend::Indexed(idx_cursor) => idx_cursor.rowid,
    };
    SQLITE_OK as c_int
}

unsafe extern "C" fn vtab_update(
    p_vtab: *mut sqlite3_vtab,
    argc: c_int,
    argv: *mut *mut sqlite3_value,
    _p_rowid: *mut i64,
) -> c_int {
    let vtab = &mut *(p_vtab as *mut FsMetaVTab);
    let args = slice::from_raw_parts(argv, argc as usize);

    if argc == 1 {
        // DELETE operation
        // argv[0] contains the primary key / rowid to delete
        let val0 = args[0];
        let rel_path = match value_text(&val0) {
            Ok(s) => s,
            Err(_) => return SQLITE_ERROR as c_int,
        };
        let Some(info) = lookup_file(&vtab.config.root, rel_path) else {
            return SQLITE_ERROR;
        };
        let full_path = vtab.config.root.join(rel_path);

        // Opt-in physical deletion retains its non-transactional semantics.
        if vtab.config.delete_physical_file {
            // remove_dir only deletes empty directories; never recurse into children.
            let result = if info.is_dir {
                std::fs::remove_dir(full_path)
            } else {
                std::fs::remove_file(full_path)
            };
            return if result.is_ok() {
                if let Some(store) = vtab.index.as_mut() {
                    let _ = store.upsert_path(rel_path);
                }
                SQLITE_OK
            } else {
                SQLITE_ERROR
            };
        }
        let Ok(before) = read_envelope(&full_path, &vtab.config.namespace) else {
            return SQLITE_ERROR;
        };
        vtab.journal.push((full_path.clone(), before));
        vtab.dirty_rel_paths.push(rel_path.to_string());
        if clear_metadata(&full_path, &vtab.config.namespace).is_err() {
            return SQLITE_ERROR;
        }
        return SQLITE_OK as c_int;
    }

    if argc > 1 {
        let val0 = args[0];
        // If val0 is NULL, this is an INSERT
        if value_type(&val0) == ValueType::Null {
            // Virtual table does not create physical files on INSERT by default
            return SQLITE_ERROR as c_int;
        }

        // UPDATE operation
        let rel_path = if args.len() > 2 && value_type(&args[2]) == ValueType::Text {
            match value_text(&args[2]) {
                Ok(s) => s,
                Err(_) => return SQLITE_ERROR as c_int,
            }
        } else {
            match value_text(&val0) {
                Ok(s) => s,
                Err(_) => return SQLITE_ERROR as c_int,
            }
        };
        let full_path = vtab.config.root.join(rel_path);

        if lookup_file(&vtab.config.root, rel_path).is_none() {
            return SQLITE_ERROR as c_int;
        }

        let Ok(mut meta) = read_metadata(&full_path, &vtab.config.namespace) else {
            return SQLITE_ERROR;
        };
        let Ok(before) = read_envelope(&full_path, &vtab.config.namespace) else {
            return SQLITE_ERROR;
        };

        // The hidden command lets a rebuilt table remove a retired storage key
        // while keeping the cleanup in the new table's rollback journal.
        if let Some(value) = args.get(2 + COL_REMOVE_KEY) {
            if value_type(value) == ValueType::Text {
                let Ok(key) = value_text(value) else {
                    return SQLITE_ERROR;
                };
                if meta.remove(key).is_none() {
                    return SQLITE_OK;
                }
                vtab.journal.push((full_path.clone(), before));
                vtab.dirty_rel_paths.push(rel_path.to_string());
                return if write_metadata(&full_path, &vtab.config.namespace, &meta).is_ok() {
                    SQLITE_OK
                } else {
                    SQLITE_ERROR
                };
            }
        }

        // Custom columns follow the intrinsic and hidden columns.
        for (i, col_def) in vtab.config.custom_columns.iter().enumerate() {
            let arg_idx = 2 + SYSTEM_COLUMNS_COUNT + i;
            if arg_idx < args.len() {
                let col_val = args[arg_idx];
                match value_type(&col_val) {
                    ValueType::Null => {
                        meta.remove(&col_def.storage_key);
                    }
                    ValueType::Integer => {
                        let num = value_int64(&col_val);
                        meta.insert(col_def.storage_key.clone(), serde_json::json!(num));
                    }
                    ValueType::Float => {
                        let f = value_double(&col_val);
                        meta.insert(col_def.storage_key.clone(), serde_json::json!(f));
                    }
                    ValueType::Text => {
                        if let Ok(text) = value_text(&col_val) {
                            // TEXT scalars stay text, including "123", "null" and empty strings.
                            let parsed = match serde_json::from_str::<serde_json::Value>(text) {
                                Ok(
                                    json @ (serde_json::Value::Array(_)
                                    | serde_json::Value::Object(_)),
                                ) => json,
                                _ => serde_json::Value::String(text.to_string()),
                            };
                            meta.insert(col_def.storage_key.clone(), parsed);
                        }
                    }
                    ValueType::Blob => {
                        let bytes = value_bytes(&col_val);
                        let _ = bytes;
                    }
                }
            }
        }

        vtab.journal.push((full_path.clone(), before));
        vtab.dirty_rel_paths.push(rel_path.to_string());
        if write_metadata(&full_path, &vtab.config.namespace, &meta).is_err() {
            return SQLITE_ERROR as c_int;
        }

        return SQLITE_OK as c_int;
    }

    SQLITE_ERROR as c_int
}

unsafe extern "C" fn vtab_begin(_p: *mut sqlite3_vtab) -> c_int {
    SQLITE_OK
}
unsafe extern "C" fn vtab_sync(_p: *mut sqlite3_vtab) -> c_int {
    SQLITE_OK
}
unsafe extern "C" fn vtab_commit(p: *mut sqlite3_vtab) -> c_int {
    let vtab = &mut *(p as *mut FsMetaVTab);
    vtab.journal.clear();
    vtab.savepoints.clear();
    vtab.dirty_savepoints.clear();
    if !vtab.dirty_rel_paths.is_empty() {
        let mut seen = std::collections::HashSet::new();
        let dirty: Vec<String> = vtab
            .dirty_rel_paths
            .drain(..)
            .filter(|p| seen.insert(p.clone()))
            .collect();
        if let Some(store) = vtab.index.as_mut() {
            for rel_path in dirty {
                let _ = store.upsert_path(&rel_path);
            }
        }
    }
    SQLITE_OK
}
fn restore_to(vtab: &mut FsMetaVTab, offset: usize) -> c_int {
    let mut failed = Vec::new();
    for (file, bytes) in vtab.journal.split_off(offset).into_iter().rev() {
        // A failed write may have left the envelope unchanged (e.g. read-only
        // media). It must not prevent restoration of earlier successful writes.
        if read_envelope(&file, &vtab.config.namespace).ok().as_ref() == Some(&bytes) {
            continue;
        }
        if restore_envelope(&file, &vtab.config.namespace, bytes.as_deref()).is_err() {
            failed.push((file, bytes));
        }
    }
    let rc = if failed.is_empty() {
        SQLITE_OK
    } else {
        SQLITE_ERROR
    };
    vtab.journal.extend(failed.into_iter().rev());
    rc
}
unsafe extern "C" fn vtab_rollback(p: *mut sqlite3_vtab) -> c_int {
    let vtab = &mut *(p as *mut FsMetaVTab);
    let rc = restore_to(vtab, 0);
    vtab.savepoints.clear();
    vtab.dirty_rel_paths.clear();
    vtab.dirty_savepoints.clear();
    rc
}
unsafe extern "C" fn vtab_savepoint(p: *mut sqlite3_vtab, id: c_int) -> c_int {
    let vtab = &mut *(p as *mut FsMetaVTab);
    vtab.savepoints.insert(id, vtab.journal.len());
    vtab.dirty_savepoints.insert(id, vtab.dirty_rel_paths.len());
    SQLITE_OK
}
unsafe extern "C" fn vtab_release(p: *mut sqlite3_vtab, id: c_int) -> c_int {
    let vtab = &mut *(p as *mut FsMetaVTab);
    vtab.savepoints.retain(|key, _| *key < id);
    vtab.dirty_savepoints.retain(|key, _| *key < id);
    SQLITE_OK
}
unsafe extern "C" fn vtab_rollback_to(p: *mut sqlite3_vtab, id: c_int) -> c_int {
    let vtab = &mut *(p as *mut FsMetaVTab);
    let offset = vtab.savepoints.get(&id).copied().unwrap_or(0);
    let rc = restore_to(vtab, offset);
    vtab.savepoints.retain(|key, _| *key <= id);
    let dirty_offset = vtab.dirty_savepoints.get(&id).copied().unwrap_or(0);
    vtab.dirty_rel_paths.truncate(dirty_offset);
    vtab.dirty_savepoints.retain(|key, _| *key <= id);
    rc
}

static FS_META_MODULE: sqlite3_module = sqlite3_module {
    iVersion: 2,
    xCreate: Some(vtab_connect),
    xConnect: Some(vtab_connect),
    xBestIndex: Some(vtab_best_index),
    xDisconnect: Some(vtab_disconnect),
    xDestroy: Some(vtab_destroy),
    xOpen: Some(vtab_open),
    xClose: Some(vtab_close),
    xFilter: Some(vtab_filter),
    xNext: Some(vtab_next),
    xEof: Some(vtab_eof),
    xColumn: Some(vtab_column),
    xRowid: Some(vtab_rowid),
    xUpdate: Some(vtab_update),
    xBegin: Some(vtab_begin),
    xSync: Some(vtab_sync),
    xCommit: Some(vtab_commit),
    xRollback: Some(vtab_rollback),
    xFindFunction: None,
    xRename: None,
    xSavepoint: Some(vtab_savepoint),
    xRelease: Some(vtab_release),
    xRollbackTo: Some(vtab_rollback_to),
    xShadowName: None,
};

/// Registers the fs_meta module with SQLite.
///
/// # Safety
///
/// `db` must be a valid, open SQLite database connection pointer.
pub unsafe fn register_fs_meta_module(db: *mut sqlite3) -> c_int {
    let mod_name = CString::new("fs_meta").unwrap_or_default();
    sqlite3ext_create_module_v2(
        db,
        mod_name.as_ptr(),
        &FS_META_MODULE,
        std::ptr::null_mut(),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_continues_after_one_unrecoverable_path() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("proof.txt");
        std::fs::write(&file, "proof").unwrap();
        let mut vtab = FsMetaVTab {
            base: sqlite3_vtab {
                pModule: std::ptr::null(),
                nRef: 0,
                zErrMsg: std::ptr::null_mut(),
            },
            config: VTabConfig::parse(&["root='.'".into()]).unwrap(),
            attachment_prefix: PathBuf::new(),
            database_uses_utf8: true,
            index: None,
            active_cursors: 0,
            journal: vec![
                (file.clone(), Some(b"{\"rating\":4}".to_vec())),
                (root.path().join("missing.txt"), Some(b"{}".to_vec())),
            ],
            savepoints: BTreeMap::new(),
            dirty_rel_paths: Vec::new(),
            dirty_savepoints: BTreeMap::new(),
        };
        restore_envelope(&file, &vtab.config.namespace, Some(b"{\"rating\":1}")).unwrap();
        assert_eq!(restore_to(&mut vtab, 0), SQLITE_ERROR);
        assert_eq!(
            read_metadata(&file, &vtab.config.namespace).unwrap()["rating"],
            4
        );
        assert_eq!(vtab.journal.len(), 1);
    }

    #[test]
    fn test_uuid_v7_format() {
        let uuid = deterministic_uuid_v7("sub/test-image.png");
        assert_eq!(uuid.len(), 36);
        let chars: Vec<char> = uuid.chars().collect();
        assert_eq!(chars[8], '-');
        assert_eq!(chars[13], '-');
        assert_eq!(chars[14], '7'); // version 7
        assert_eq!(chars[18], '-');
        assert!(matches!(chars[19], '8' | '9' | 'a' | 'b')); // variant RFC 4122
        assert_eq!(chars[23], '-');

        // Deterministic check
        let uuid2 = deterministic_uuid_v7("sub/test-image.png");
        assert_eq!(uuid, uuid2);

        // Different path yields different UUID
        let uuid3 = deterministic_uuid_v7("sub/other.png");
        assert_ne!(uuid, uuid3);
    }

    #[test]
    fn test_format_file_entry_canonical_json() {
        let json_str = format_file_entry("photos/cat.png", "cat.png", "png", 1024);
        assert!(json_str.starts_with(r#"[{"id":""#));
        assert!(json_str.contains(r#""mediaType":"image/png""#));
        assert!(json_str.contains(r#""name":"cat.png""#));
        assert!(json_str.contains(r#""size":"1024""#));
        assert!(json_str.contains(r#""uri":"photos/cat.png""#));
        assert!(json_str.ends_with("}]"));

        // Ensure keys are in exact alphabetical order: id, mediaType, name, size, uri
        let id_idx = json_str.find(r#""id""#).unwrap();
        let mt_idx = json_str.find(r#""mediaType""#).unwrap();
        let name_idx = json_str.find(r#""name""#).unwrap();
        let size_idx = json_str.find(r#""size""#).unwrap();
        let uri_idx = json_str.find(r#""uri""#).unwrap();

        assert!(id_idx < mt_idx);
        assert!(mt_idx < name_idx);
        assert!(name_idx < size_idx);
        assert!(size_idx < uri_idx);
    }

    #[test]
    fn test_encode_uri_path_unicode_and_spaces() {
        let uri = encode_uri_path("photos/my photo 2026.png");
        assert_eq!(uri, "photos/my%20photo%202026.png");

        let uri_unicode = encode_uri_path("文档/封面.png");
        assert!(uri_unicode.starts_with("%"));
        assert!(uri_unicode.contains("/"));
        assert!(uri_unicode.ends_with(".png"));
    }
}
