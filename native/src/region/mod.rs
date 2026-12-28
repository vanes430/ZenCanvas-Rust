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
mod tests {
    use super::*;
    use std::ffi::CString;

    #[test]
    fn region_put_get_flush_reopen_clear_lifecycle() {
        assert_eq!(cs_region_abi_version(), 2);
        let dir = std::env::temp_dir().join(format!("cs_region_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("r.0.0.b_linear");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}.swp", path.display()));

        let c_path = CString::new(path.to_str().unwrap()).unwrap();
        let c_dir = CString::new(dir.to_str().unwrap()).unwrap();

        assert_eq!(cs_region_file_exists(c_path.as_ptr()), 0);
        let h = cs_region_open_linear(c_path.as_ptr(), c_dir.as_ptr(), 0, 3);
        assert_ne!(h, 0);
        assert_eq!(cs_region_file_exists(c_path.as_ptr()), 1);
        assert_eq!(cs_region_has(h, 2, 3), 0);

        // 5-byte prefix (4-byte len + 1-byte version=3) + payload
        let payload = b"hello b_linear chunk payload!";
        let mut record = vec![0u8; 5 + payload.len()];
        record[4] = 3;
        record[5..].copy_from_slice(payload);

        assert_eq!(cs_region_put(h, 2, 3, record.as_ptr(), record.len()), CS_OK);
        assert_eq!(cs_region_has(h, 2, 3), 1);
        assert_eq!(cs_region_exists(h, 2, 3), 1);

        // Size query from swap journal
        let mut out_len = 0usize;
        let mut out_ver = 0u8;
        let mut out_ext = -1i32;
        assert_eq!(
            cs_region_get(h, 2, 3, std::ptr::null_mut(), 0, &mut out_len, &mut out_ver, &mut out_ext),
            CS_ERR_TOO_LARGE
        );
        assert_eq!(out_len, payload.len());
        assert_eq!(out_ver, 3);
        assert_eq!(out_ext, 0);

        // Read from swap journal into an uninitialized buffer
        let mut uninit: Vec<u8> = Vec::with_capacity(out_len);
        assert_eq!(
            cs_region_get(h, 2, 3, uninit.as_mut_ptr(), uninit.capacity(), &mut out_len, &mut out_ver, &mut out_ext),
            CS_OK
        );
        // SAFETY: get wrote `out_len` bytes.
        unsafe { uninit.set_len(out_len) };
        assert_eq!(&uninit, payload);

        // Flush to Zstd-compressed bucket, then read back from master file into an uninitialized buffer
        assert_eq!(cs_region_flush(h), CS_OK);
        let mut uninit: Vec<u8> = Vec::with_capacity(out_len);
        assert_eq!(
            cs_region_get(h, 2, 3, uninit.as_mut_ptr(), uninit.capacity(), &mut out_len, &mut out_ver, &mut out_ext),
            CS_OK
        );
        // SAFETY: get wrote `out_len` bytes.
        unsafe { uninit.set_len(out_len) };
        assert_eq!(&uninit, payload);
        let mut buf = vec![0u8; out_len];

        // Close and verify stale handle fails
        assert_eq!(cs_region_close(h), CS_OK);
        assert_eq!(cs_region_close(h), CS_ERR_INVALID_ARG);
        assert_eq!(cs_region_has(h, 2, 3), 0);

        // Reopen and verify persistence + clear
        let h2 = cs_region_open_linear(c_path.as_ptr(), c_dir.as_ptr(), 0, 3);
        assert_ne!(h2, 0);
        assert_eq!(cs_region_has(h2, 2, 3), 1);
        buf.fill(0);
        assert_eq!(
            cs_region_get(h2, 2, 3, buf.as_mut_ptr(), buf.len(), &mut out_len, &mut out_ver, &mut out_ext),
            CS_OK
        );
        assert_eq!(&buf, payload);

        assert_eq!(cs_region_clear(h2, 2, 3), CS_OK);
        assert_eq!(cs_region_has(h2, 2, 3), 0);
        assert_eq!(cs_region_close(h2), CS_OK);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inconsistent_bucket_lengths_report_corrupt() {
        let dir = std::env::temp_dir().join(format!("cs_region_corrupt_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("r.0.0.b_linear");
        let _ = std::fs::remove_file(format!("{}.swp", path.display()));

        // Bucket 0 header: offset=0, comp_len=0, raw_len=4096 (only 0/0 denotes an empty bucket)
        let mut hdr = [0u8; LINEAR_HEADER_BYTES as usize];
        put_le32(&mut hdr, 0, LINEAR_MAGIC);
        put_le32(&mut hdr, 4, LINEAR_VERSION);
        put_le32(&mut hdr, 16 + 12, 4096);
        std::fs::write(&path, hdr).unwrap();

        let c_path = CString::new(path.to_str().unwrap()).unwrap();
        let c_dir = CString::new(dir.to_str().unwrap()).unwrap();
        let h = cs_region_open_linear(c_path.as_ptr(), c_dir.as_ptr(), 0, 3);
        assert_ne!(h, 0);

        let mut out_len = 0usize;
        let mut buf = [0u8; 16];
        assert_eq!(
            cs_region_get(h, 0, 0, buf.as_mut_ptr(), buf.len(), &mut out_len, std::ptr::null_mut(), std::ptr::null_mut()),
            CS_ERR_CORRUPT
        );
        assert_eq!(cs_region_clear(h, 0, 0), CS_ERR_CORRUPT);
        assert_eq!(cs_region_has(h, 0, 0), 0);

        // An untouched, consistently empty bucket is still reported as absent.
        assert_eq!(
            cs_region_get(h, 0, 31, buf.as_mut_ptr(), buf.len(), &mut out_len, std::ptr::null_mut(), std::ptr::null_mut()),
            CS_ERR_NOT_FOUND
        );
        assert_eq!(cs_region_clear(h, 0, 31), CS_OK);

        let _ = cs_region_close(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn region_config_parse_clamped() {
        assert_eq!(parse_clamped_i64(None, 1, -5, 9), 1);
        assert_eq!(parse_clamped_i64(Some("3".into()), 1, -5, 9), 3);
        assert_eq!(parse_clamped_i64(Some("99".into()), 1, -5, 9), 9);
        assert_eq!(parse_clamped_i64(Some("-99".into()), 1, -5, 9), -5);
        assert_eq!(parse_clamped_i64(Some("garbage".into()), 18, 15, 20), 18);
        assert_eq!(parse_clamped_i64(Some(" 17 ".into()), 18, 15, 20), 17);
        assert_eq!(parse_clamped_i64(Some("99999999".into()), 2_097_152, 0, 16_777_216), 16_777_216);
        assert_eq!(parse_clamped_i64(Some("-1".into()), 2_097_152, 0, 16_777_216), 0);
        // Defaults (no env override in test process): balanced profile.
        assert_eq!(zstd_level(), 1);
        assert_eq!(zstd_window_log(), 18);
        assert_eq!(region_cache_bytes(), 2_097_152);
        assert_eq!(swp_flush_bytes(), 4_194_304);
    }

    #[test]
    fn rollback_flush_restores_saved_header_before_truncate() {
        let dir = std::env::temp_dir().join(format!("cs_region_rollback_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("r.0.0.b_linear");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}.swp", path.display()));
        let c_path = CString::new(path.to_str().unwrap()).unwrap();
        let c_dir = CString::new(dir.to_str().unwrap()).unwrap();
        let h = cs_region_open_linear(c_path.as_ptr(), c_dir.as_ptr(), 0, 3);
        assert_ne!(h, 0);
        let payload = b"rollback-header-payload";
        let mut record = vec![0u8; 5 + payload.len()];
        record[4] = 3;
        record[5..].copy_from_slice(payload);
        assert_eq!(cs_region_put(h, 0, 0, record.as_ptr(), record.len()), CS_OK);
        assert_eq!(cs_region_flush(h), CS_OK);
        assert_eq!(cs_region_close(h), CS_OK);

        let mut r = open_linear_impl(path.to_str().unwrap().to_string(), dir.to_str().unwrap().to_string(), false, 3).unwrap();
        let saved_offsets = r.offsets;
        let saved_comp = r.comp_lens;
        let saved_raw = r.raw_lens;
        let saved_size = r.file_size;
        assert!(saved_size > LINEAR_HEADER_BYTES);
        // Simulate a failed flush: garbage header written at 0 and junk appended at EOF.
        {
            let file = r.file.as_ref().unwrap();
            pwrite_slice(file, &[0xEEu8; 512], 0).unwrap();
            pwrite_slice(file, b"appended-junk", saved_size).unwrap();
            r.file_size = saved_size + 13;
            r.offsets[0] = 999_999;
        }
        rollback_flush(&mut r, saved_offsets, saved_comp, saved_raw, saved_size, true);
        assert_eq!(r.file_size, saved_size);
        assert_eq!(r.offsets, saved_offsets);
        // On-disk header must again encode the saved (pre-flush) bucket table.
        let mut hdr = [0u8; 512];
        let file = r.file.as_ref().unwrap();
        assert_eq!(pread_slice(file, &mut hdr, 0).unwrap(), 512);
        assert_eq!(le32(&hdr, 0), LINEAR_MAGIC);
        assert_eq!(le64(&hdr, 16), saved_offsets[0]);
        assert_eq!(le32(&hdr, 16 + 8), saved_comp[0]);
        assert_eq!(le32(&hdr, 16 + 12), saved_raw[0]);
        assert_eq!(file_size(file), Some(saved_size));
        drop(r);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn put_auto_flushes_past_swp_threshold() {
        let dir = std::env::temp_dir().join(format!("cs_region_autoflush_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("r.0.0.b_linear");
        let swap = format!("{}.swp", path.display());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&swap);
        let c_path = CString::new(path.to_str().unwrap()).unwrap();
        let c_dir = CString::new(dir.to_str().unwrap()).unwrap();
        let h = cs_region_open_linear(c_path.as_ptr(), c_dir.as_ptr(), 0, 3);
        assert_ne!(h, 0);

        let make_record = |byte: u8, payload_len: usize| {
            let mut rec = vec![byte; payload_len + 5];
            rec[4] = 3;
            rec
        };
        let r1 = make_record(0xA1, 3 * 1024 * 1024);
        assert_eq!(cs_region_put(h, 0, 0, r1.as_ptr(), r1.len()), CS_OK);
        assert!(std::fs::metadata(&swap).unwrap().len() > 0);
        let r2 = make_record(0xB2, 3 * 1024 * 1024);
        assert_eq!(cs_region_put(h, 1, 0, r2.as_ptr(), r2.len()), CS_OK);
        // Second put crosses the 4 MiB default threshold: journal must have been flushed.
        assert_eq!(std::fs::metadata(&swap).unwrap().len(), 0);
        let mut out_len = 0usize;
        let mut out_ver = 0u8;
        let mut out_ext = 0i32;
        assert_eq!(
            cs_region_get(h, 1, 0, std::ptr::null_mut(), 0, &mut out_len, &mut out_ver, &mut out_ext),
            CS_ERR_TOO_LARGE
        );
        let mut buf = vec![0u8; out_len];
        assert_eq!(
            cs_region_get(h, 1, 0, buf.as_mut_ptr(), buf.len(), &mut out_len, &mut out_ver, &mut out_ext),
            CS_OK
        );
        assert!(buf.iter().all(|&b| b == 0xB2));
        assert_eq!(cs_region_close(h), CS_OK);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fsync_parent_dir_succeeds_for_temp_file() {
        let dir = std::env::temp_dir().join(format!("cs_region_dirsync_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("r.9.9.b_linear");
        std::fs::write(&path, b"x").unwrap();
        assert!(fsync_parent_dir(path.to_str().unwrap()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
