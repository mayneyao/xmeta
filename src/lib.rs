pub mod folder_schema;
pub mod fs_scanner;
pub mod index;
pub mod meta;
pub mod properties;
pub mod property_api;
pub mod schema;
pub mod vtab;

use crate::vtab::SQLITE_OK;
use sqlite_loadable::ext::{sqlite3, sqlite3_api_routines, sqlite3_index_info};
use sqlite_loadable::prelude::*;
use sqlite_loadable::{api, define_scalar_function, Error, Result};
use std::os::raw::{c_char, c_int, c_uint};
use std::sync::atomic::{AtomicPtr, Ordering};

static HOST_SQLITE3_API: AtomicPtr<sqlite3_api_routines> = AtomicPtr::new(std::ptr::null_mut());

pub(crate) unsafe fn host_vtab_collation(
    info: *mut sqlite3_index_info,
    idx: c_int,
) -> *const c_char {
    let p_api = HOST_SQLITE3_API.load(Ordering::Acquire);
    if !p_api.is_null() {
        if let Some(f) = (*p_api).vtab_collation {
            return f(info, idx);
        }
    }
    std::ptr::null()
}

unsafe fn run_entrypoint(
    db: *mut sqlite3,
    pz_err_msg: *mut *mut c_char,
    p_api: *mut sqlite3_api_routines,
) -> c_uint {
    if !p_api.is_null() {
        HOST_SQLITE3_API.store(p_api, Ordering::Release);
    }
    register_entrypoint(db, pz_err_msg, p_api, init_fs_meta)
}

fn init_fs_meta(db: *mut sqlite3) -> Result<()> {
    property_api::register(db)?;
    define_scalar_function(
        db,
        "fs_meta_capabilities",
        0,
        |context, _| {
            api::result_text(
                context,
                "[\"storage-keys\",\"metadata-rollback\",\"database-relative-uris\",\"metadata-api\",\"directory-properties\",\"folder-schema\",\"attr-index\"]",
            )
        },
        FunctionFlags::UTF8 | FunctionFlags::DETERMINISTIC,
    )?;
    define_scalar_function(
        db,
        "fs_meta_root_mode",
        0,
        |context, _| api::result_text(context, "database"),
        FunctionFlags::UTF8 | FunctionFlags::DETERMINISTIC,
    )?;
    unsafe {
        let rc = vtab::register_fs_meta_module(db);
        if rc != SQLITE_OK {
            return Err(Error::new_message(
                "Failed to register fs_meta virtual table",
            ));
        }
    }
    Ok(())
}

/// Primary entrypoint: sqlite3_fsmeta_init (standard for libfs_meta or fs_meta)
///
/// # Safety
/// Should only be called by SQLite extension loading / `sqlite3_auto_extension`.
#[no_mangle]
pub unsafe extern "C" fn sqlite3_fsmeta_init(
    db: *mut sqlite3,
    pz_err_msg: *mut *mut c_char,
    p_api: *mut sqlite3_api_routines,
) -> c_uint {
    run_entrypoint(db, pz_err_msg, p_api)
}

/// Entrypoint for lib_fs_meta
///
/// # Safety
/// Should only be called by SQLite extension loading / `sqlite3_auto_extension`.
#[no_mangle]
pub unsafe extern "C" fn sqlite3_lib_fs_meta_init(
    db: *mut sqlite3,
    pz_err_msg: *mut *mut c_char,
    p_api: *mut sqlite3_api_routines,
) -> c_uint {
    run_entrypoint(db, pz_err_msg, p_api)
}

/// Entrypoint for libfsmeta
///
/// # Safety
/// Should only be called by SQLite extension loading / `sqlite3_auto_extension`.
#[no_mangle]
pub unsafe extern "C" fn sqlite3_libfsmeta_init(
    db: *mut sqlite3,
    pz_err_msg: *mut *mut c_char,
    p_api: *mut sqlite3_api_routines,
) -> c_uint {
    run_entrypoint(db, pz_err_msg, p_api)
}

/// Fallback entrypoint matching the library name libsqlite_fs_meta (no underscores)
///
/// # Safety
/// Should only be called by SQLite extension loading / `sqlite3_auto_extension`.
#[no_mangle]
pub unsafe extern "C" fn sqlite3_sqlitefsmeta_init(
    db: *mut sqlite3,
    pz_err_msg: *mut *mut c_char,
    p_api: *mut sqlite3_api_routines,
) -> c_uint {
    run_entrypoint(db, pz_err_msg, p_api)
}

/// Fallback entrypoint matching the library name libsqlite_fs_meta (with underscores)
///
/// # Safety
/// Should only be called by SQLite extension loading / `sqlite3_auto_extension`.
#[no_mangle]
pub unsafe extern "C" fn sqlite3_sqlite_fs_meta_init(
    db: *mut sqlite3,
    pz_err_msg: *mut *mut c_char,
    p_api: *mut sqlite3_api_routines,
) -> c_uint {
    run_entrypoint(db, pz_err_msg, p_api)
}
