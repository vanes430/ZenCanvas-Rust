//! B_LINEAR single-file region backend (region ABI v2).
//!
//! On-disk layout (`<path>`, usually `r.X.Z.b_linear`):
//!   - 512-byte header: u32 LE magic `BLIN`, u32 LE version `1`, then 16 bucket entries
//!     of 16 bytes each: u64 LE offset, u32 LE comp_len, u32 LE raw_len.
//!   - 16 buckets x 64 slots = 1024 chunks; index = (x & 31) + ((z & 31) << 5),
//!     bucket = index >> 6, slot = index & 63.
//!   - One Zstd frame per bucket holding 64 slots: u32 LE payload length, u8 version,
//!     3 zero pad bytes, then payload bytes (len == 0 means empty).
//!
//! Writes are appended to a `.swp` journal and replayed on open after an unclean shutdown.
//! Flush appends compressed bucket blobs at EOF, updates the header, fsyncs and truncates
//! the journal. Close flushes, compacts significant dead space, and removes the journal.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use crate::ffi_guard;
#[allow(unused_imports)]
use crate::{CS_OK, CS_ERR_CORRUPT, CS_ERR_INTERNAL,
    CS_ERR_INVALID_ARG, CS_ERR_IO, CS_ERR_NOT_FOUND, CS_ERR_TOO_LARGE};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

const CS_REGION_ABI_VERSION: u32 = 2;

const LINEAR_MAGIC: u32 = 0x4E49_4C42;
const LINEAR_VERSION: u32 = 1;
const LINEAR_HEADER_BYTES: u64 = 512;
const LINEAR_BUCKETS: usize = 16;
const LINEAR_SLOTS_PER_BUCKET: usize = 64;
const LINEAR_SLOT_COUNT: usize = 1024;
const LINEAR_MAX_RAW_BUCKET: u64 = 268_435_456;
const LINEAR_DEFAULT_CACHE_BYTES: usize = 2_097_152;
const LINEAR_SWAP_MAGIC: u32 = 0x3150_5753;
const LINEAR_SWAP_HDR: u64 = 16;

const LINEAR_HANDLE_TAG: u64 = 0x8000_0000_0000_0000;
const LINEAR_HANDLE_MASK: u64 = 0x7FFF_FFFF_FFFF_FFFF;

const O_DSYNC_VALUE: c_int = libc::O_DSYNC;

/// Parse an optional env value into a clamped i64 (pure helper for testing).
fn parse_clamped_i64(value: Option<String>, default: i64, min: i64, max: i64) -> i64 {
    let parsed = value
        .as_deref()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(default);
    parsed.clamp(min, max)
}

fn env_clamped_i64(name: &str, default: i64, min: i64, max: i64) -> i64 {
    parse_clamped_i64(std::env::var(name).ok(), default, min, max)
}

/// Zstd compression level (`CANVAS_REGION_ZSTD_LEVEL`, default 1, clamp -5..=9).
pub(crate) fn zstd_level() -> i32 {
    static VALUE: OnceLock<i32> = OnceLock::new();
    *VALUE.get_or_init(|| env_clamped_i64("CANVAS_REGION_ZSTD_LEVEL", 1, -5, 9) as i32)
}

/// Zstd window log (`CANVAS_REGION_ZSTD_WINDOW_LOG`, default 18, clamp 15..=20).
pub(crate) fn zstd_window_log() -> i32 {
    static VALUE: OnceLock<i32> = OnceLock::new();
    *VALUE.get_or_init(|| env_clamped_i64("CANVAS_REGION_ZSTD_WINDOW_LOG", 18, 15, 20) as i32)
}

/// Per-region uncompressed bucket cache cap in bytes
/// (`CANVAS_REGION_CACHE_BYTES`, default 2 MiB, clamp 0..=16 MiB).
pub(crate) fn region_cache_bytes() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        env_clamped_i64(
            "CANVAS_REGION_CACHE_BYTES",
            LINEAR_DEFAULT_CACHE_BYTES as i64,
            0,
            16_777_216,
        ) as usize
    })
}

/// Journal auto-flush threshold in bytes
/// (`CANVAS_REGION_SWP_FLUSH_BYTES`, default 4 MiB, clamp 0..=256 MiB; 0 disables).
pub(crate) fn swp_flush_bytes() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        env_clamped_i64("CANVAS_REGION_SWP_FLUSH_BYTES", 4_194_304, 0, 268_435_456) as usize
    })
}


mod flush;
mod io;
mod linear;
mod zstd;

#[allow(unused_imports)]
pub(crate) use self::{flush::*, io::*, linear::*, zstd::*};

/* -------------------------------- Handle table ------------------------------ */

type RegionTable = HashMap<u64, Arc<Mutex<LinearRegion>>>;

fn table() -> &'static RwLock<RegionTable> {
    static TABLE: OnceLock<RwLock<RegionTable>> = OnceLock::new();
    TABLE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn lock_table() -> RwLockWriteGuard<'static, RegionTable> {
    match table().write() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

fn read_table() -> RwLockReadGuard<'static, RegionTable> {
    match table().read() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

fn lookup(handle: u64) -> Option<Arc<Mutex<LinearRegion>>> {
    if handle == 0 {
        return None;
    }
    read_table().get(&handle).cloned()
}

fn insert_region(region: LinearRegion) -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        if id == 0 {
            continue;
        }
        let handle = (id & LINEAR_HANDLE_MASK) | LINEAR_HANDLE_TAG;
        if handle == 0 {
            continue;
        }
        let mut t = lock_table();
        if !t.contains_key(&handle) {
            t.insert(handle, Arc::new(Mutex::new(region)));
            return handle;
        }
    }
}

fn with_region<R>(
    handle: u64,
    invalid: R,
    closed: R,
    f: impl FnOnce(&mut LinearRegion) -> R,
) -> R {
    let Some(arc) = lookup(handle) else {
        return invalid;
    };
    let mut guard = match arc.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if guard.closed {
        return closed;
    }
    f(&mut guard)
}

/* ------------------------------- Trap wrapping ------------------------------ */
// `ffi_guard` lives in lib.rs and is shared by region/noise/nbt exports.

/// # Safety
/// If `ptr` is non-null, it must point to a valid NUL-terminated C string.
unsafe fn cstr_to_owned(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `ptr` is a valid NUL-terminated C string.
    let c = unsafe { CStr::from_ptr(ptr) };
    c.to_str().ok().map(|s| s.to_owned())
}

/* ---------------------------------- Exports --------------------------------- */

#[unsafe(no_mangle)]
pub extern "C" fn cs_region_abi_version() -> u32 {
    ffi_guard(CS_REGION_ABI_VERSION, || {
        crate::clear_trap();
        CS_REGION_ABI_VERSION
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_region_file_exists(path: *const c_char) -> i32 {
    ffi_guard(0, || {
        if get_zstd().is_none() {
            crate::note_trap(CS_ERR_IO, "libzstd not found: system libzstd is required to open a linear region");
            return 0;
        }
        let Some(p) = (unsafe { cstr_to_owned(path) }) else {
            return 0;
        };
        if regular_file_size(&p).is_some() { 1 } else { 0 }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_region_open_linear(
    path: *const c_char,
    folder: *const c_char,
    sync: c_int,
    version_id: i32,
) -> u64 {
    ffi_guard(0, || {
        if get_zstd().is_none() {
            crate::note_trap(CS_ERR_IO, "libzstd not found: system libzstd is required to open a linear region");
            return 0;
        }
        let Some(p) = (unsafe { cstr_to_owned(path) }) else {
            return 0;
        };
        let Some(f) = (unsafe { cstr_to_owned(folder) }) else {
            return 0;
        };
        match open_linear_impl(p, f, sync != 0, version_id) {
            Some(region) => insert_region(region),
            None => 0,
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_region_close(handle: u64) -> i32 {
    ffi_guard(CS_ERR_INTERNAL, || {
        if handle == 0 {
            return CS_ERR_INVALID_ARG;
        }
        let removed = lock_table().remove(&handle);
        let Some(arc) = removed else {
            return CS_ERR_INVALID_ARG;
        };
        let mut guard = match arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if guard.closed {
            return CS_ERR_INVALID_ARG;
        }
        let rc = close_linear(&mut guard);
        guard.closed = true;
        guard.file = None;
        guard.swap_file = None;
        rc
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_region_get(
    handle: u64,
    x: i32,
    z: i32,
    out: *mut u8,
    out_cap: usize,
    out_len: *mut usize,
    out_version: *mut u8,
    out_external: *mut i32,
) -> i32 {
    ffi_guard(CS_ERR_INTERNAL, || {
        if out_len.is_null() {
            return CS_ERR_INVALID_ARG;
        }
        if !out.is_null() && out_cap > isize::MAX as usize {
            return CS_ERR_INVALID_ARG;
        }
        let mut meta = None;
        let rc = with_region(handle, CS_ERR_INVALID_ARG, CS_ERR_INVALID_ARG, |r| {
            read_chunk_locked(r, x, z, out, out_cap, &mut meta)
        });
        if let Some(m) = meta {
            // SAFETY: Caller guarantees `out_len` (checked non-null) and optional
            // `out_version`/`out_external` pointers are valid for writes.
            unsafe {
                out_len.write(m.len);
                if !out_version.is_null() {
                    out_version.write(m.version);
                }
                if !out_external.is_null() {
                    out_external.write(0);
                }
            }
        }
        rc
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_region_put(
    handle: u64,
    x: i32,
    z: i32,
    data: *const u8,
    len: usize,
) -> i32 {
    ffi_guard(CS_ERR_INTERNAL, || {
        if data.is_null() || len < 5 || len > isize::MAX as usize {
            return CS_ERR_INVALID_ARG;
        }
        let bytes = unsafe { std::slice::from_raw_parts(data, len) };
        with_region(handle, CS_ERR_INVALID_ARG, CS_ERR_INVALID_ARG, |r| {
            put_locked(r, x, z, bytes)
        })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_region_clear(handle: u64, x: i32, z: i32) -> i32 {
    ffi_guard(CS_ERR_INTERNAL, || {
        with_region(handle, CS_ERR_INVALID_ARG, CS_ERR_INVALID_ARG, |r| {
            clear_locked(r, x, z)
        })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_region_has(handle: u64, x: i32, z: i32) -> i32 {
    ffi_guard(0, || {
        with_region(handle, 0, 0, |r| {
            if has_locked(r, x, z) { 1 } else { 0 }
        })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_region_exists(handle: u64, x: i32, z: i32) -> i32 {
    cs_region_has(handle, x, z)
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_region_flush(handle: u64) -> i32 {
    ffi_guard(CS_ERR_INTERNAL, || {
        with_region(handle, CS_ERR_INVALID_ARG, CS_ERR_INVALID_ARG, |r| {
            flush_locked(r)
        })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_region_recover(handle: u64, retire: c_int) -> i32 {
    ffi_guard(CS_ERR_INTERNAL, || {
        if handle == 0 {
            return CS_ERR_INVALID_ARG;
        }
        if retire != 0 {
            let removed = lock_table().remove(&handle);
            let Some(arc) = removed else {
                return CS_ERR_INVALID_ARG;
            };
            let mut guard = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if !guard.closed {
                let _ = close_linear(&mut guard);
                guard.closed = true;
                guard.file = None;
                guard.swap_file = None;
            }
            CS_OK
        } else {
            let exists = read_table().contains_key(&handle);
            if exists { CS_OK } else { CS_ERR_INVALID_ARG }
        }
    })
}

#[cfg(test)]
mod tests;
