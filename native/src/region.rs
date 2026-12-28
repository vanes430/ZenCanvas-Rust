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
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

const CS_OK: i32 = 0;
const CS_ERR_INVALID_ARG: i32 = -1;
const CS_ERR_IO: i32 = -2;
const CS_ERR_CORRUPT: i32 = -3;
const CS_ERR_TOO_LARGE: i32 = -7;
const CS_ERR_INTERNAL: i32 = -8;
const CS_ERR_NOT_FOUND: i32 = -9;

const CS_REGION_ABI_VERSION: u32 = 2;

const LINEAR_MAGIC: u32 = 0x4E49_4C42;
const LINEAR_VERSION: u32 = 1;
const LINEAR_HEADER_BYTES: u64 = 512;
const LINEAR_BUCKETS: usize = 16;
const LINEAR_SLOTS_PER_BUCKET: usize = 64;
const LINEAR_SLOT_COUNT: usize = 1024;
const LINEAR_MAX_RAW_BUCKET: u64 = 268_435_456;
const LINEAR_MAX_CACHE_BYTES: usize = 4_194_304;
const LINEAR_SWAP_MAGIC: u32 = 0x3150_5753;
const LINEAR_SWAP_HDR: u64 = 16;

const LINEAR_HANDLE_TAG: u64 = 0x8000_0000_0000_0000;
const LINEAR_HANDLE_MASK: u64 = 0x7FFF_FFFF_FFFF_FFFF;

const O_DSYNC_VALUE: c_int = libc::O_DSYNC;

fn region_index(x: i32, z: i32) -> u32 {
    ((x & 31) + (z & 31) * 32) as u32
}

fn le32(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

fn le64(buf: &[u8], at: usize) -> u64 {
    u64::from_le_bytes([
        buf[at],
        buf[at + 1],
        buf[at + 2],
        buf[at + 3],
        buf[at + 4],
        buf[at + 5],
        buf[at + 6],
        buf[at + 7],
    ])
}

fn put_le32(buf: &mut [u8], at: usize, v: u32) {
    buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_le64(buf: &mut [u8], at: usize, v: u64) {
    buf[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/* ----------------------------- std::fs file helpers ----------------------------- */

fn open_region_file(path: &str, sync: bool) -> Option<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    if sync {
        opts.custom_flags(O_DSYNC_VALUE);
    }
    loop {
        match opts.open(path) {
            Ok(f) => return Some(f),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
}

fn fsync_file(file: &File) -> bool {
    loop {
        match file.sync_all() {
            Ok(()) => return true,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
}

fn ftruncate_file(file: &File, length: u64) -> bool {
    loop {
        match file.set_len(length) {
            Ok(()) => return true,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
}

fn file_size(file: &File) -> Option<u64> {
    file.metadata().ok().map(|m| m.len())
}

fn regular_file_size(path: &str) -> Option<u64> {
    std::fs::metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
}

fn unlink_quiet(path: &str) {
    let _ = std::fs::remove_file(path);
}

fn rename_path(from: &str, to: &str) -> bool {
    std::fs::rename(from, to).is_ok()
}

fn pread_slice(file: &File, buf: &mut [u8], off: u64) -> Result<u64, ()> {
    let total = buf.len();
    let mut done: usize = 0;
    while done < total {
        match file.read_at(&mut buf[done..], off + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(()),
        }
    }
    Ok(done as u64)
}

/// `pread` directly into a caller-owned raw buffer (no zero-fill, no temporary slice
/// over possibly-uninitialized memory). Loops on EINTR and short reads.
fn pread_into_ptr(file: &File, out: *mut u8, len: usize, off: u64) -> Result<u64, ()> {
    let mut done: usize = 0;
    while done < len {
        // SAFETY: Caller guarantees `out` is valid for writing `len` bytes.
        let rc = unsafe {
            libc::pread(
                file.as_raw_fd(),
                out.add(done) as *mut c_void,
                len - done,
                (off + done as u64) as libc::off_t,
            )
        };
        if rc > 0 {
            done += rc as usize;
        } else if rc == 0 {
            break;
        } else {
            match std::io::Error::last_os_error().kind() {
                ErrorKind::Interrupted => continue,
                _ => return Err(()),
            }
        }
    }
    Ok(done as u64)
}

fn pwrite_slice(file: &File, buf: &[u8], off: u64) -> Result<(), ()> {
    let total = buf.len();
    let mut done: usize = 0;
    while done < total {
        match file.write_at(&buf[done..], off + done as u64) {
            Ok(0) => return Err(()),
            Ok(n) => done += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(()),
        }
    }
    Ok(())
}

/* ----------------------------------- Zstd ----------------------------------- */

type ZstdCreateCCtx = unsafe extern "C" fn() -> *mut c_void;
type ZstdFreeCCtx = unsafe extern "C" fn(*mut c_void) -> usize;
type ZstdCCtxSetParameter = unsafe extern "C" fn(*mut c_void, c_int, c_int) -> usize;
type ZstdCCtxReset = unsafe extern "C" fn(*mut c_void, c_int) -> usize;
type ZstdCompressStream2 =
    unsafe extern "C" fn(*mut c_void, *mut ZstdOutBuffer, *mut ZstdInBuffer, c_int) -> usize;
type ZstdCreateDStream = unsafe extern "C" fn() -> *mut c_void;
type ZstdFreeDStream = unsafe extern "C" fn(*mut c_void) -> usize;
type ZstdInitDStream = unsafe extern "C" fn(*mut c_void) -> usize;
type ZstdDecompressStream =
    unsafe extern "C" fn(*mut c_void, *mut ZstdOutBuffer, *mut ZstdInBuffer) -> usize;
type ZstdIsError = unsafe extern "C" fn(usize) -> c_uint;

#[repr(C)]
struct ZstdInBuffer {
    src: *const c_void,
    size: usize,
    pos: usize,
}

#[repr(C)]
struct ZstdOutBuffer {
    dst: *mut c_void,
    size: usize,
    pos: usize,
}

struct Zstd {
    _handle: usize,
    create_cctx: ZstdCreateCCtx,
    free_cctx: ZstdFreeCCtx,
    cctx_set_parameter: ZstdCCtxSetParameter,
    cctx_reset: ZstdCCtxReset,
    compress_stream2: ZstdCompressStream2,
    create_dstream: ZstdCreateDStream,
    free_dstream: ZstdFreeDStream,
    init_dstream: ZstdInitDStream,
    decompress_stream: ZstdDecompressStream,
    is_error: ZstdIsError,
}

fn get_zstd() -> Option<&'static Zstd> {
    static ZSTD: OnceLock<Option<Zstd>> = OnceLock::new();
    ZSTD.get_or_init(load_zstd).as_ref()
}

fn load_zstd() -> Option<Zstd> {
    // SAFETY: Dynamically loads system `libzstd` and resolves documented C ABI symbols
    // matching the exact function signatures above. The handle is kept alive for the
    // lifetime of the process via `OnceLock`.
    unsafe {
        let mut handle: *mut c_void = std::ptr::null_mut();
        #[cfg(target_os = "macos")]
        let lib_names = [c"libzstd.1.dylib", c"libzstd.dylib"];
        #[cfg(not(target_os = "macos"))]
        let lib_names = [c"libzstd.so.1", c"libzstd.so"];
        for name in lib_names {
            handle = libc::dlopen(name.as_ptr(), libc::RTLD_LAZY);
            if !handle.is_null() {
                break;
            }
        }
        if handle.is_null() {
            return None;
        }
        macro_rules! load_sym {
            ($name:literal, $ty:ty) => {{
                let p = libc::dlsym(handle, concat!($name, "\0").as_ptr() as *const c_char);
                if p.is_null() {
                    return None;
                }
                std::mem::transmute::<*mut c_void, $ty>(p)
            }};
        }
        Some(Zstd {
            _handle: handle as usize,
            create_cctx: load_sym!("ZSTD_createCCtx", ZstdCreateCCtx),
            free_cctx: load_sym!("ZSTD_freeCCtx", ZstdFreeCCtx),
            cctx_set_parameter: load_sym!("ZSTD_CCtx_setParameter", ZstdCCtxSetParameter),
            cctx_reset: load_sym!("ZSTD_CCtx_reset", ZstdCCtxReset),
            compress_stream2: load_sym!("ZSTD_compressStream2", ZstdCompressStream2),
            create_dstream: load_sym!("ZSTD_createDStream", ZstdCreateDStream),
            free_dstream: load_sym!("ZSTD_freeDStream", ZstdFreeDStream),
            init_dstream: load_sym!("ZSTD_initDStream", ZstdInitDStream),
            decompress_stream: load_sym!("ZSTD_decompressStream", ZstdDecompressStream),
            is_error: load_sym!("ZSTD_isError", ZstdIsError),
        })
    }
}

struct Encoder {
    z: &'static Zstd,
    cctx: *mut c_void,
    chunk: Vec<u8>,
}

impl Encoder {
    fn new(z: &'static Zstd) -> Option<Self> {
        // SAFETY: `z` holds valid resolved `libzstd` function pointers.
        let cctx = unsafe { (z.create_cctx)() };
        if cctx.is_null() {
            return None;
        }
        // ZSTD_c_compressionLevel=100 (level 1 for fast live chunk saves),
        // ZSTD_c_windowLog=101 (18), ZSTD_c_checksumFlag=201 (enabled).
        for (param, value) in [(100, 1), (101, 18), (201, 1)] {
            // SAFETY: `cctx` is a valid non-null `ZSTD_CCtx*` owned by this constructor.
            let is_err = unsafe {
                let rc = (z.cctx_set_parameter)(cctx, param, value);
                (z.is_error)(rc) != 0
            };
            if is_err {
                // SAFETY: Free `cctx` on setup failure before returning `None`.
                unsafe {
                    (z.free_cctx)(cctx);
                }
                return None;
            }
        }
        Some(Self {
            z,
            cctx,
            chunk: vec![0u8; 65536],
        })
    }

    fn reset(&mut self) -> bool {
        // ZSTD_reset_session_only = 1; keeps compression parameters.
        // SAFETY: `self.cctx` is a valid `ZSTD_CCtx*` exclusively owned by `&mut self`.
        unsafe {
            let rc = (self.z.cctx_reset)(self.cctx, 1);
            (self.z.is_error)(rc) == 0
        }
    }

    fn feed_into(
        &mut self,
        input: &[u8],
        mut emit: impl FnMut(&[u8]) -> bool,
    ) -> bool {
        if input.is_empty() {
            return true;
        }
        let mut inb = ZstdInBuffer {
            src: input.as_ptr() as *const c_void,
            size: input.len(),
            pos: 0,
        };
        loop {
            let prev_in = inb.pos;
            let mut outb = ZstdOutBuffer {
                dst: self.chunk.as_mut_ptr() as *mut c_void,
                size: self.chunk.len(),
                pos: 0,
            };
            // ZSTD_e_continue = 0.
            // SAFETY: `self.cctx`, `inb` (pointing to `input`), and `outb` (pointing to
            // `self.chunk`) are all valid for the duration of the call.
            let is_err = unsafe {
                let ret = (self.z.compress_stream2)(self.cctx, &mut outb, &mut inb, 0);
                (self.z.is_error)(ret) != 0
            };
            if is_err {
                return false;
            }
            if outb.pos > 0 && !emit(&self.chunk[..outb.pos]) {
                return false;
            }
            if inb.pos >= inb.size && outb.pos < outb.size {
                return true;
            }
            if inb.pos == prev_in && outb.pos == 0 {
                return false;
            }
        }
    }

    fn finish_into(&mut self, mut emit: impl FnMut(&[u8]) -> bool) -> bool {
        let mut inb = ZstdInBuffer {
            src: std::ptr::null(),
            size: 0,
            pos: 0,
        };
        loop {
            let mut outb = ZstdOutBuffer {
                dst: self.chunk.as_mut_ptr() as *mut c_void,
                size: self.chunk.len(),
                pos: 0,
            };
            // ZSTD_e_end = 2.
            // SAFETY: `self.cctx` and `outb` (pointing to `self.chunk`) are valid; `inb` is empty.
            let (ret, is_err) = unsafe {
                let ret = (self.z.compress_stream2)(self.cctx, &mut outb, &mut inb, 2);
                (ret, (self.z.is_error)(ret) != 0)
            };
            if is_err {
                return false;
            }
            if outb.pos > 0 && !emit(&self.chunk[..outb.pos]) {
                return false;
            }
            if ret == 0 {
                return true;
            }
            if outb.pos == 0 {
                return false;
            }
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if !self.cctx.is_null() {
            // SAFETY: `self.cctx` was created by `ZSTD_createCCtx` and is freed once on drop.
            unsafe {
                (self.z.free_cctx)(self.cctx);
            }
        }
    }
}

struct DStream {
    z: &'static Zstd,
    ptr: *mut c_void,
}

impl DStream {
    fn new(z: &'static Zstd) -> Option<Self> {
        // SAFETY: `z` holds valid resolved `libzstd` function pointers.
        let ptr = unsafe { (z.create_dstream)() };
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is a valid non-null `ZSTD_DStream*` owned by this constructor.
        let is_err = unsafe {
            let rc = (z.init_dstream)(ptr);
            (z.is_error)(rc) != 0
        };
        if is_err {
            // SAFETY: Free `ptr` on init failure before returning `None`.
            unsafe {
                (z.free_dstream)(ptr);
            }
            return None;
        }
        Some(Self { z, ptr })
    }

    fn reset(&mut self) -> bool {
        // SAFETY: `self.ptr` is a valid `ZSTD_DStream*` exclusively owned by `&mut self`.
        unsafe {
            let rc = (self.z.init_dstream)(self.ptr);
            (self.z.is_error)(rc) == 0
        }
    }
}

impl Drop for DStream {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` was created by `ZSTD_createDStream` and is freed once on drop.
            unsafe {
                (self.z.free_dstream)(self.ptr);
            }
        }
    }
}

thread_local! {
    static TLS_ENCODER: RefCell<Option<Encoder>> = const { RefCell::new(None) };
    static TLS_DSTREAM: RefCell<Option<DStream>> = const { RefCell::new(None) };
}

fn with_tls_encoder<R>(z: &'static Zstd, f: impl FnOnce(&mut Encoder) -> R) -> Option<R> {
    TLS_ENCODER.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Encoder::new(z);
        }
        slot.as_mut().map(f)
    })
}

fn zstd_decompress(z: &'static Zstd, compressed: &[u8], raw_len: usize) -> Option<Vec<u8>> {
    if raw_len as u64 > LINEAR_MAX_RAW_BUCKET {
        return None;
    }
    let mut output = Vec::new();
    if output.try_reserve_exact(raw_len).is_err() {
        return None;
    }
    output.resize(raw_len, 0);

    TLS_DSTREAM.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = DStream::new(z);
        }
        let stream = slot.as_mut()?;
        if !stream.reset() {
            return None;
        }
        let mut inb = ZstdInBuffer {
            src: compressed.as_ptr() as *const c_void,
            size: compressed.len(),
            pos: 0,
        };
        let mut outb = ZstdOutBuffer {
            dst: output.as_mut_ptr() as *mut c_void,
            size: raw_len,
            pos: 0,
        };
        loop {
            let prev_in = inb.pos;
            let prev_out = outb.pos;
            // SAFETY: `stream.ptr`, `inb` (`compressed`), and `outb` (`output`) are valid.
            let (ret, is_err) = unsafe {
                let ret = (z.decompress_stream)(stream.ptr, &mut outb, &mut inb);
                (ret, (z.is_error)(ret) != 0)
            };
            if is_err {
                return None;
            }
            if ret == 0 {
                if inb.pos != inb.size || outb.pos != raw_len {
                    return None;
                }
                return Some(output);
            }
            if inb.pos == inb.size {
                // Frame incomplete with no more input.
                return None;
            }
            if outb.pos == outb.size {
                // Output filled before frame end.
                return None;
            }
            if inb.pos == prev_in && outb.pos == prev_out {
                return None;
            }
        }
    })
}

/* --------------------------------- Region ---------------------------------- */

struct LinearRegion {
    file: Option<File>,
    path: String,
    offsets: [u64; LINEAR_BUCKETS],
    comp_lens: [u32; LINEAR_BUCKETS],
    raw_lens: [u32; LINEAR_BUCKETS],
    loaded: [u8; LINEAR_BUCKETS],
    dirty: [u8; LINEAR_BUCKETS],
    slot_len: [u32; LINEAR_SLOT_COUNT],
    slot_ver: [u8; LINEAR_SLOT_COUNT],
    slot_off: [u64; LINEAR_SLOT_COUNT],
    in_swap: [u8; LINEAR_SLOT_COUNT],
    bucket_data: [Vec<u8>; LINEAR_BUCKETS],
    file_size: u64,
    swap_file: Option<File>,
    swap_path: String,
    swap_size: u64,
    closed: bool,
}

impl LinearRegion {
    fn unload_bucket(&mut self, bi: usize) {
        self.loaded[bi] = 0;
        self.bucket_data[bi] = Vec::new();
        for s in 0..LINEAR_SLOTS_PER_BUCKET {
            let idx = bi * LINEAR_SLOTS_PER_BUCKET + s;
            if self.in_swap[idx] == 0 {
                self.slot_off[idx] = 0;
                self.slot_len[idx] = 0;
                self.slot_ver[idx] = 0;
            }
        }
    }

    fn clear_clean_cache(&mut self) {
        for cb in 0..LINEAR_BUCKETS {
            if self.dirty[cb] == 0 {
                self.unload_bucket(cb);
            }
        }
    }

    fn bucket_raw_len(&self, bucket: usize) -> u64 {
        let mut raw_len = (LINEAR_SLOTS_PER_BUCKET * 8) as u64;
        for s in 0..LINEAR_SLOTS_PER_BUCKET {
            raw_len += self.slot_len[bucket * LINEAR_SLOTS_PER_BUCKET + s] as u64;
        }
        raw_len
    }

    fn ensure_loaded(&mut self, bucket: u32) -> i32 {
        self.ensure_loaded_with(bucket, None)
    }

    fn ensure_loaded_with(&mut self, bucket: u32, file_override: Option<&File>) -> i32 {
        let bi = bucket as usize;
        if bi >= LINEAR_BUCKETS {
            return CS_ERR_INVALID_ARG;
        }
        if self.loaded[bi] != 0 {
            return CS_OK;
        }

        // A bucket fully superseded by the journal (writes or tombstones) does not need
        // its master blob, so complete-journal recovery survives an unreadable master.
        let mut all_in_swap = true;
        for s in 0..LINEAR_SLOTS_PER_BUCKET {
            if self.in_swap[bi * LINEAR_SLOTS_PER_BUCKET + s] == 0 {
                all_in_swap = false;
                break;
            }
        }
        if all_in_swap {
            self.bucket_data[bi] = Vec::new();
            self.loaded[bi] = 1;
            return CS_OK;
        }

        let cached_bytes: usize = self.bucket_data.iter().map(Vec::len).sum();
        if cached_bytes > LINEAR_MAX_CACHE_BYTES {
            self.clear_clean_cache();
        }

        let comp_len = self.comp_lens[bi] as u64;
        let raw_len = self.raw_lens[bi] as u64;
        let off = self.offsets[bi];
        if comp_len == 0 && raw_len == 0 {
            self.bucket_data[bi] = Vec::new();
            self.loaded[bi] = 1;
            return CS_OK;
        }
        if comp_len == 0 || raw_len == 0 {
            return CS_ERR_CORRUPT;
        }
        if off < LINEAR_HEADER_BYTES || off > self.file_size || comp_len > self.file_size - off {
            return CS_ERR_CORRUPT;
        }
        if raw_len > LINEAR_MAX_RAW_BUCKET {
            return CS_ERR_CORRUPT;
        }

        let mut comp = Vec::new();
        if comp.try_reserve_exact(comp_len as usize).is_err() {
            return CS_ERR_CORRUPT;
        }
        comp.resize(comp_len as usize, 0);
        let file = match file_override {
            Some(f) => f,
            None => match self.file.as_ref() {
                Some(f) => f,
                None => return CS_ERR_IO,
            },
        };
        let got = match pread_slice(file, &mut comp, off) {
            Ok(g) => g,
            Err(_) => return CS_ERR_IO,
        };
        if got != comp_len {
            return CS_ERR_CORRUPT;
        }

        let z = match get_zstd() {
            Some(z) => z,
            None => return CS_ERR_IO,
        };
        let raw = match zstd_decompress(z, &comp, raw_len as usize) {
            Some(r) if r.len() as u64 == raw_len => r,
            _ => return CS_ERR_CORRUPT,
        };

        // First pass validates the bucket structure without mutating region state.
        let mut slens = [0u32; LINEAR_SLOTS_PER_BUCKET];
        let mut svers = [0u8; LINEAR_SLOTS_PER_BUCKET];
        let mut soffs = [0usize; LINEAR_SLOTS_PER_BUCKET];
        let mut pos: usize = 0;
        for s in 0..LINEAR_SLOTS_PER_BUCKET {
            if raw.len() - pos < 8 {
                return CS_ERR_CORRUPT;
            }
            let ln = le32(&raw, pos);
            let ver = raw[pos + 4];
            pos += 8;
            if ln as usize > raw.len() - pos {
                return CS_ERR_CORRUPT;
            }
            slens[s] = ln;
            if ln != 0 {
                svers[s] = ver;
                soffs[s] = pos;
            }
            pos += ln as usize;
        }
        if pos != raw.len() {
            return CS_ERR_CORRUPT;
        }

        for slot in 0..LINEAR_SLOTS_PER_BUCKET {
            let ln = slens[slot];
            let idx = bi * LINEAR_SLOTS_PER_BUCKET + slot;
            if self.in_swap[idx] == 0 {
                self.slot_len[idx] = 0;
                self.slot_ver[idx] = 0;
                self.slot_off[idx] = 0;
                if ln != 0 {
                    let src_off = soffs[slot];
                    let Some(src_end) = src_off.checked_add(ln as usize) else {
                        return CS_ERR_CORRUPT;
                    };
                    if src_end > raw.len() {
                        return CS_ERR_CORRUPT;
                    }
                    // Keep the decompressed bucket in place and point slots into it,
                    // avoiding a second full copy of the bucket payloads.
                    self.slot_off[idx] = src_off as u64;
                    self.slot_len[idx] = ln;
                    self.slot_ver[idx] = svers[slot];
                }
            }
        }
        self.bucket_data[bi] = raw;
        self.loaded[bi] = 1;
        CS_OK
    }
}

fn replay_swap(r: &mut LinearRegion) -> bool {
    let Some(swap_file) = r.swap_file.as_ref() else {
        return false;
    };
    let Some(size) = file_size(swap_file) else {
        return false;
    };
    if size == 0 {
        r.swap_size = 0;
        return true;
    }
    let mut pos: u64 = 0;
    while pos + LINEAR_SWAP_HDR <= size {
        let mut hdr = [0u8; LINEAR_SWAP_HDR as usize];
        let got = match pread_slice(swap_file, &mut hdr, pos) {
            Ok(g) => g,
            Err(_) => return false,
        };
        if got != LINEAR_SWAP_HDR {
            break;
        }
        if le32(&hdr, 0) != LINEAR_SWAP_MAGIC {
            break;
        }
        let idx32 = le32(&hdr, 4);
        let ln = le32(&hdr, 8);
        let ver = hdr[12];
        if idx32 >= LINEAR_SLOT_COUNT as u32 {
            break;
        }
        let Some(end) = pos
            .checked_add(LINEAR_SWAP_HDR)
            .and_then(|v| v.checked_add(ln as u64))
        else {
            break;
        };
        if end > size {
            break;
        }
        let idx = idx32 as usize;
        let payload_off = pos + LINEAR_SWAP_HDR;
        if ln == 0 {
            r.slot_len[idx] = 0;
            r.slot_ver[idx] = 0;
            r.slot_off[idx] = 0;
            r.in_swap[idx] = 2;
        } else {
            r.slot_off[idx] = payload_off;
            r.slot_len[idx] = ln;
            r.slot_ver[idx] = ver;
            r.in_swap[idx] = 1;
        }
        r.dirty[idx >> 6] = 1;
        pos = end;
    }
    r.swap_size = pos;
    true
}

fn open_linear_impl(
    path: String,
    _folder: String,
    sync: bool,
    _version_id: i32,
) -> Option<LinearRegion> {
    let file = open_region_file(&path, sync)?;
    let current_size = file_size(&file)?;
    let mut offsets = [0u64; LINEAR_BUCKETS];
    let mut comp_lens = [0u32; LINEAR_BUCKETS];
    let mut raw_lens = [0u32; LINEAR_BUCKETS];
    let mut total_size = current_size;

    if current_size == 0 {
        let mut hdr = [0u8; 512];
        put_le32(&mut hdr, 0, LINEAR_MAGIC);
        put_le32(&mut hdr, 4, LINEAR_VERSION);
        if pwrite_slice(&file, &hdr, 0).is_err() {
            return None;
        }
        total_size = LINEAR_HEADER_BYTES;
    } else {
        if current_size < LINEAR_HEADER_BYTES {
            return None;
        }
        let mut hdr = [0u8; 512];
        let got = pread_slice(&file, &mut hdr, 0).unwrap_or(0);
        if got != LINEAR_HEADER_BYTES {
            return None;
        }
        if le32(&hdr, 0) != LINEAR_MAGIC || le32(&hdr, 4) != LINEAR_VERSION {
            return None;
        }
        for b in 0..LINEAR_BUCKETS {
            let base = 16 + b * 16;
            offsets[b] = le64(&hdr, base);
            comp_lens[b] = le32(&hdr, base + 8);
            raw_lens[b] = le32(&hdr, base + 12);
        }
    }

    let swap_path = format!("{}.swp", path);
    let swap_file = open_region_file(&swap_path, sync)?;
    let mut state = LinearRegion {
        file: Some(file),
        path,
        offsets,
        comp_lens,
        raw_lens,
        loaded: [0u8; LINEAR_BUCKETS],
        dirty: [0u8; LINEAR_BUCKETS],
        slot_len: [0u32; LINEAR_SLOT_COUNT],
        slot_ver: [0u8; LINEAR_SLOT_COUNT],
        slot_off: [0u64; LINEAR_SLOT_COUNT],
        in_swap: [0u8; LINEAR_SLOT_COUNT],
        bucket_data: std::array::from_fn(|_| Vec::new()),
        file_size: total_size,
        swap_file: Some(swap_file),
        swap_path,
        swap_size: 0,
        closed: false,
    };
    if !replay_swap(&mut state) {
        return None;
    }
    Some(state)
}

struct MasterSink<'a> {
    file: &'a File,
    start: u64,
    pos: u64,
}

impl MasterSink<'_> {
    fn write(&mut self, chunk: &[u8]) -> bool {
        if chunk.is_empty() {
            return true;
        }
        if pwrite_slice(self.file, chunk, self.pos).is_err() {
            return false;
        }
        self.pos += chunk.len() as u64;
        true
    }

    fn len(&self) -> u64 {
        self.pos - self.start
    }
}

fn encode_bucket(
    r: &mut LinearRegion,
    enc: &mut Encoder,
    read_buf: &mut [u8],
    bucket: usize,
    sink: &mut MasterSink<'_>,
) -> i32 {
    if !enc.reset() {
        return CS_ERR_IO;
    }
    let mut raw_len: u64 = 0;
    for s in 0..LINEAR_SLOTS_PER_BUCKET {
        let idx = bucket * LINEAR_SLOTS_PER_BUCKET + s;
        let ln = r.slot_len[idx];
        let mut hdr = [0u8; 8];
        put_le32(&mut hdr, 0, ln);
        if ln != 0 {
            hdr[4] = r.slot_ver[idx];
        }
        if !enc.feed_into(&hdr, |chunk| sink.write(chunk)) {
            return CS_ERR_IO;
        }
        raw_len += 8;
        if ln != 0 {
            let ln64 = ln as u64;
            raw_len += ln64;
            let off = r.slot_off[idx];
            if r.in_swap[idx] != 0 {
                let Some(swap_file) = r.swap_file.as_ref() else {
                    return CS_ERR_IO;
                };
                let mut pos = off;
                let mut remaining = ln64;
                while remaining > 0 {
                    let chunk_len = remaining.min(read_buf.len() as u64) as usize;
                    let got = match pread_slice(swap_file, &mut read_buf[..chunk_len], pos) {
                        Ok(g) => g,
                        Err(_) => return CS_ERR_IO,
                    };
                    if got != chunk_len as u64 {
                        return CS_ERR_IO;
                    }
                    if !enc.feed_into(&read_buf[..chunk_len], |chunk| sink.write(chunk)) {
                        return CS_ERR_IO;
                    }
                    pos += chunk_len as u64;
                    remaining -= chunk_len as u64;
                }
            } else {
                let data = &r.bucket_data[bucket];
                if off > data.len() as u64 || ln64 > data.len() as u64 - off {
                    return CS_ERR_CORRUPT;
                }
                let start = off as usize;
                let end = start + ln as usize;
                if !enc.feed_into(&data[start..end], |chunk| sink.write(chunk)) {
                    return CS_ERR_IO;
                }
            }
        }
    }
    if !enc.finish_into(|chunk| sink.write(chunk)) {
        return CS_ERR_IO;
    }
    if raw_len > u32::MAX as u64 {
        return CS_ERR_IO;
    }
    CS_OK
}

fn rollback_flush(
    r: &mut LinearRegion,
    saved_offsets: [u64; LINEAR_BUCKETS],
    saved_comp_lens: [u32; LINEAR_BUCKETS],
    saved_raw_lens: [u32; LINEAR_BUCKETS],
    start_file_size: u64,
    touched_master: bool,
) {
    r.offsets = saved_offsets;
    r.comp_lens = saved_comp_lens;
    r.raw_lens = saved_raw_lens;
    r.file_size = start_file_size;
    if touched_master {
        if let Some(file) = r.file.as_ref() {
            let _ = ftruncate_file(file, start_file_size);
        }
    }
    for b in 0..LINEAR_BUCKETS {
        if r.dirty[b] != 0 {
            r.unload_bucket(b);
        }
    }
}

fn flush_locked(r: &mut LinearRegion) -> i32 {
    let any_dirty = r.dirty.iter().any(|&d| d != 0);
    if !any_dirty {
        if r.bucket_data.iter().any(|data| !data.is_empty()) {
            r.clear_clean_cache();
        }
        return CS_OK;
    }

    let Some(z) = get_zstd() else {
        return CS_ERR_IO;
    };
    let saved_offsets = r.offsets;
    let saved_comp_lens = r.comp_lens;
    let saved_raw_lens = r.raw_lens;
    let start_file_size = r.file_size;
    let mut touched_master = false;
    let mut read_buf = [0u8; 65536];

    // Encode one dirty bucket at a time and stream compressed output straight to the
    // master file. This keeps peak RAM bounded to one bucket instead of accumulating
    // every dirty bucket's uncompressed slots up front.
    let encode_res = with_tls_encoder(z, |enc| {
        // Borrow the master file by taking it out of the region state for the
        // duration of the encode (no dup syscall per flush); `ensure_loaded_with`
        // and the sink both use it, and it is restored before returning.
        let Some(write_file) = r.file.take() else {
            return CS_ERR_IO;
        };
        let rc = (|| {
        for b in 0..LINEAR_BUCKETS {
            if r.dirty[b] == 0 {
                continue;
            }
            let lrc = r.ensure_loaded_with(b as u32, Some(&write_file));
            if lrc != CS_OK {
                return lrc;
            }
            let raw_len = r.bucket_raw_len(b);
            if raw_len > LINEAR_MAX_RAW_BUCKET {
                return CS_ERR_TOO_LARGE;
            }
            let off = r.file_size;
            let mut sink = MasterSink {
                file: &write_file,
                start: off,
                pos: off,
            };
            touched_master = true;
            let erc = encode_bucket(r, enc, &mut read_buf, b, &mut sink);
            if erc != CS_OK {
                return erc;
            }
            let comp_len = sink.len();
            if comp_len == 0 || comp_len > u32::MAX as u64 {
                return CS_ERR_IO;
            }
            r.offsets[b] = off;
            r.comp_lens[b] = comp_len as u32;
            r.raw_lens[b] = raw_len as u32;
            r.file_size = off + comp_len;
            // Free this bucket's uncompressed cache before moving to the next one.
            r.unload_bucket(b);
        }
        CS_OK
        })();
        r.file = Some(write_file);
        rc
    });
    let encode_rc = encode_res.unwrap_or(CS_ERR_IO);
    if encode_rc != CS_OK {
        rollback_flush(r, saved_offsets, saved_comp_lens, saved_raw_lens, start_file_size, touched_master);
        return encode_rc;
    }

    let mut hdr = [0u8; 512];
    put_le32(&mut hdr, 0, LINEAR_MAGIC);
    put_le32(&mut hdr, 4, LINEAR_VERSION);
    for b in 0..LINEAR_BUCKETS {
        let base = 16 + b * 16;
        put_le64(&mut hdr, base, r.offsets[b]);
        put_le32(&mut hdr, base + 8, r.comp_lens[b]);
        put_le32(&mut hdr, base + 12, r.raw_lens[b]);
    }
    let Some(file) = r.file.as_ref() else {
        rollback_flush(r, saved_offsets, saved_comp_lens, saved_raw_lens, start_file_size, touched_master);
        return CS_ERR_IO;
    };
    if pwrite_slice(file, &hdr, 0).is_err() || !fsync_file(file) {
        // Header may be partially written and is not durable: roll the in-memory
        // offsets/file_size back to the pre-flush state and truncate any appended
        // blobs. The journal (.swp) is intentionally left intact so the dirty
        // buckets replay on the next open.
        rollback_flush(r, saved_offsets, saved_comp_lens, saved_raw_lens, start_file_size, touched_master);
        return CS_ERR_IO;
    }
    // The master header is durable before the journal is cleared. Persist the journal
    // truncation too, otherwise a crash could resurrect stale records that would be
    // replayed after newer journal writes. If truncation fails, keep swap_size so new
    // puts append after the old records (which are idempotent against the new master).
    let mut journal_ok = true;
    if let Some(swap_file) = r.swap_file.as_ref() {
        if r.swap_size > 0 {
            if ftruncate_file(swap_file, 0) {
                r.swap_size = 0;
                if !fsync_file(swap_file) {
                    journal_ok = false;
                }
            } else {
                journal_ok = false;
            }
        }
    }

    for b in 0..LINEAR_BUCKETS {
        r.dirty[b] = 0;
        r.loaded[b] = 0;
        r.bucket_data[b] = Vec::new();
        for s in 0..LINEAR_SLOTS_PER_BUCKET {
            let idx = b * LINEAR_SLOTS_PER_BUCKET + s;
            r.in_swap[idx] = 0;
            r.slot_off[idx] = 0;
            r.slot_len[idx] = 0;
            r.slot_ver[idx] = 0;
        }
    }
    if journal_ok { CS_OK } else { CS_ERR_IO }
}

fn compact_locked(r: &mut LinearRegion) -> bool {
    let tmp_path = format!("{}.tmp", r.path);
    unlink_quiet(&tmp_path);
    let Some(tfile) = open_region_file(&tmp_path, false) else {
        return false;
    };
    let mut hdr = [0u8; 512];
    put_le32(&mut hdr, 0, LINEAR_MAGIC);
    put_le32(&mut hdr, 4, LINEAR_VERSION);
    let mut new_offsets = [0u64; LINEAR_BUCKETS];
    let mut new_off = LINEAR_HEADER_BYTES;
    let mut max_cl: u64 = 0;
    for &cl in &r.comp_lens {
        if cl as u64 > max_cl {
            max_cl = cl as u64;
        }
    }
    let mut comp: Vec<u8> = Vec::new();
    if max_cl > 0 && comp.try_reserve_exact(max_cl as usize).is_err() {
        drop(tfile);
        unlink_quiet(&tmp_path);
        return false;
    }
    let Some(src_file) = r.file.as_ref() else {
        drop(tfile);
        unlink_quiet(&tmp_path);
        return false;
    };
    for b in 0..LINEAR_BUCKETS {
        let cl = r.comp_lens[b] as u64;
        if cl > 0 {
            comp.resize(cl as usize, 0);
            let got = pread_slice(src_file, &mut comp[..cl as usize], r.offsets[b]).unwrap_or(0);
            if got != cl {
                drop(tfile);
                unlink_quiet(&tmp_path);
                return false;
            }
            if pwrite_slice(&tfile, &comp[..cl as usize], new_off).is_err() {
                drop(tfile);
                unlink_quiet(&tmp_path);
                return false;
            }
            new_offsets[b] = new_off;
            new_off += cl;
            let base = 16 + b * 16;
            put_le64(&mut hdr, base, new_offsets[b]);
            put_le32(&mut hdr, base + 8, r.comp_lens[b]);
            put_le32(&mut hdr, base + 12, r.raw_lens[b]);
        }
    }
    if pwrite_slice(&tfile, &hdr, 0).is_err() || !fsync_file(&tfile) {
        drop(tfile);
        unlink_quiet(&tmp_path);
        return false;
    }
    drop(tfile);
    r.file = None;
    if !rename_path(&tmp_path, &r.path) {
        unlink_quiet(&tmp_path);
        return false;
    }
    r.offsets = new_offsets;
    r.file_size = new_off;
    true
}

fn close_linear(r: &mut LinearRegion) -> i32 {
    let rc = flush_locked(r);
    let mut live: u64 = LINEAR_HEADER_BYTES;
    for &cl in &r.comp_lens {
        live += cl as u64;
    }
    if rc == CS_OK && r.file.is_some() && r.file_size > live + live / 4 + 1_048_576 {
        let _ = compact_locked(r);
    }
    r.file = None;
    r.swap_file = None;
    if rc == CS_OK {
        unlink_quiet(&r.swap_path);
    }
    rc
}

fn put_locked(r: &mut LinearRegion, x: i32, z: i32, data: &[u8]) -> i32 {
    let len = data.len() as u64;
    let payload_len = len - 5;
    if payload_len > u32::MAX as u64 {
        return CS_ERR_INVALID_ARG;
    }
    let idx32 = region_index(x, z);
    let idx = idx32 as usize;
    let bucket = idx32 >> 6;
    // Stage directly into the .swp journal without decompressing the master bucket;
    // flush_locked loads untouched slots lazily when committing dirty buckets.
    let Some(swap_file) = r.swap_file.as_ref() else {
        return CS_ERR_IO;
    };
    let ver = data[4];
    let off = r.swap_size;
    let mut hdr = [0u8; LINEAR_SWAP_HDR as usize];
    put_le32(&mut hdr, 0, LINEAR_SWAP_MAGIC);
    put_le32(&mut hdr, 4, idx32);
    put_le32(&mut hdr, 8, payload_len as u32);
    hdr[12] = ver;
    if pwrite_slice(swap_file, &hdr, off).is_err() {
        return CS_ERR_IO;
    }
    if payload_len > 0 && pwrite_slice(swap_file, &data[5..], off + LINEAR_SWAP_HDR).is_err() {
        return CS_ERR_IO;
    }
    r.swap_size = off + LINEAR_SWAP_HDR + payload_len;
    r.slot_off[idx] = off + LINEAR_SWAP_HDR;
    r.slot_len[idx] = payload_len as u32;
    r.slot_ver[idx] = ver;
    r.in_swap[idx] = if payload_len == 0 { 2 } else { 1 };
    r.dirty[bucket as usize] = 1;
    CS_OK
}

fn clear_locked(r: &mut LinearRegion, x: i32, z: i32) -> i32 {
    let idx32 = region_index(x, z);
    let idx = idx32 as usize;
    let bucket = idx32 >> 6;
    let bi = bucket as usize;
    let sw = r.in_swap[idx];
    if sw == 2 {
        return CS_OK;
    }
    if sw == 0 {
        if r.loaded[bi] == 0 && r.comp_lens[bi] == 0 && r.raw_lens[bi] == 0 {
            return CS_OK;
        }
        let rc = r.ensure_loaded(bucket);
        if rc != CS_OK {
            return rc;
        }
    }
    if r.slot_len[idx] != 0 || sw == 1 {
        let Some(swap_file) = r.swap_file.as_ref() else {
            return CS_ERR_IO;
        };
        let off = r.swap_size;
        let mut hdr = [0u8; LINEAR_SWAP_HDR as usize];
        put_le32(&mut hdr, 0, LINEAR_SWAP_MAGIC);
        put_le32(&mut hdr, 4, idx32);
        put_le32(&mut hdr, 8, 0);
        if pwrite_slice(swap_file, &hdr, off).is_err() {
            return CS_ERR_IO;
        }
        r.swap_size = off + LINEAR_SWAP_HDR;
        r.slot_len[idx] = 0;
        r.slot_ver[idx] = 0;
        r.slot_off[idx] = 0;
        r.in_swap[idx] = 2;
        r.dirty[bi] = 1;
    }
    CS_OK
}

struct ChunkMeta {
    len: usize,
    version: u8,
}

fn read_chunk_locked(
    r: &mut LinearRegion,
    x: i32,
    z: i32,
    out: *mut u8,
    out_cap: usize,
    meta: &mut Option<ChunkMeta>,
) -> i32 {
    let idx32 = region_index(x, z);
    let idx = idx32 as usize;
    let bucket = idx32 >> 6;
    let bi = bucket as usize;
    let sw = r.in_swap[idx];
    if sw == 2 {
        return CS_ERR_NOT_FOUND;
    }
    if sw == 0 {
        if r.loaded[bi] == 0 && r.comp_lens[bi] == 0 && r.raw_lens[bi] == 0 {
            return CS_ERR_NOT_FOUND;
        }
        let rc = r.ensure_loaded(bucket);
        if rc != CS_OK {
            return rc;
        }
    }
    let need = r.slot_len[idx] as u64;
    if need == 0 {
        return CS_ERR_NOT_FOUND;
    }
    let off = r.slot_off[idx];
    if r.in_swap[idx] != 0 {
        if off > r.swap_size || need > r.swap_size - off {
            return CS_ERR_CORRUPT;
        }
    } else if off > r.bucket_data[bi].len() as u64
        || need > r.bucket_data[bi].len() as u64 - off
    {
        return CS_ERR_CORRUPT;
    }
    let need_usize = need as usize;
    *meta = Some(ChunkMeta {
        len: need_usize,
        version: r.slot_ver[idx],
    });
    if out.is_null() || out_cap < need_usize {
        return CS_ERR_TOO_LARGE;
    }
    if r.in_swap[idx] != 0 {
        let Some(swap_file) = r.swap_file.as_ref() else {
            return CS_ERR_IO;
        };
        // SAFETY: Caller guarantees `out` is valid for `out_cap >= need_usize` writable bytes
        // (possibly uninitialized); `pread` writes directly into it.
        return match pread_into_ptr(swap_file, out, need_usize, off) {
            Ok(got) if got == need => CS_OK,
            _ => CS_ERR_IO,
        };
    }
    let start = off as usize;
    let end = start + need_usize;
    let data = &r.bucket_data[bi];
    if end > data.len() {
        return CS_ERR_CORRUPT;
    }
    // SAFETY: Caller guarantees `out` is valid for `out_cap >= need_usize` writable bytes
    // (possibly uninitialized) and does not alias the region cache.
    unsafe { std::ptr::copy_nonoverlapping(data[start..end].as_ptr(), out, need_usize) };
    CS_OK
}

fn has_locked(r: &mut LinearRegion, x: i32, z: i32) -> bool {
    let idx32 = region_index(x, z);
    let idx = idx32 as usize;
    let bucket = idx32 >> 6;
    let bi = bucket as usize;
    let sw = r.in_swap[idx];
    if sw == 1 {
        return true;
    }
    if sw == 2 {
        return false;
    }
    if r.loaded[bi] == 0 && r.comp_lens[bi] == 0 && r.raw_lens[bi] == 0 {
        return false;
    }
    if r.ensure_loaded(bucket) != CS_OK {
        return false;
    }
    r.slot_len[idx] != 0
}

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
}
