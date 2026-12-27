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

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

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
const LINEAR_MAX_CACHE_BYTES: usize = 16_777_216;
const LINEAR_SWAP_MAGIC: u32 = 0x3150_5753;
const LINEAR_SWAP_HDR: u64 = 16;

const LINEAR_HANDLE_TAG: u64 = 0x8000_0000_0000_0000;
const LINEAR_HANDLE_MASK: u64 = 0x7FFF_FFFF_FFFF_FFFF;

#[cfg(target_os = "linux")]
const O_DSYNC_VALUE: c_int = 4096;
#[cfg(not(target_os = "linux"))]
const O_DSYNC_VALUE: c_int = 0x400000;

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

fn is_eintr() -> bool {
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
}

unsafe extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/* ----------------------------- libc file helpers ----------------------------- */

fn open_retry(path: &str, flags: c_int, mode: c_uint) -> i32 {
    let cpath = match CString::new(path) {
        Ok(c) => c,
        Err(_) => return -1,
    };
    let flags = flags | libc::O_CLOEXEC;
    loop {
        let fd = unsafe { libc::open(cpath.as_ptr(), flags, mode) };
        if fd >= 0 {
            return fd;
        }
        if is_eintr() {
            continue;
        }
        return -1;
    }
}

fn open_region_fd(path: &str, sync: bool) -> i32 {
    let mut flags = libc::O_RDWR | libc::O_CREAT;
    if sync {
        flags |= O_DSYNC_VALUE;
    }
    open_retry(path, flags, 0o666)
}

fn close_fd(fd: i32) -> bool {
    loop {
        let rc = unsafe { libc::close(fd) };
        if rc == 0 {
            return true;
        }
        if is_eintr() {
            continue;
        }
        return false;
    }
}

fn fsync_fd(fd: i32) -> bool {
    loop {
        let rc = unsafe { libc::fsync(fd) };
        if rc == 0 {
            return true;
        }
        if is_eintr() {
            continue;
        }
        return false;
    }
}

fn ftruncate_fd(fd: i32, length: u64) -> bool {
    loop {
        let rc = unsafe { libc::ftruncate(fd, length as libc::off_t) };
        if rc == 0 {
            return true;
        }
        if is_eintr() {
            continue;
        }
        return false;
    }
}

fn fstat_size(fd: i32) -> Option<u64> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut st) };
    if rc != 0 {
        return None;
    }
    if st.st_size < 0 {
        return None;
    }
    Some(st.st_size as u64)
}

fn regular_file_size(path: &str) -> Option<u64> {
    let cpath = CString::new(path).ok()?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::stat(cpath.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return None;
    }
    if st.st_size < 0 {
        return None;
    }
    Some(st.st_size as u64)
}

fn unlink_quiet(path: &str) {
    if let Ok(cpath) = CString::new(path) {
        unsafe {
            libc::unlink(cpath.as_ptr());
        }
    }
}

fn rename_path(from: &str, to: &str) -> bool {
    let (Ok(cfrom), Ok(cto)) = (CString::new(from), CString::new(to)) else {
        return false;
    };
    unsafe { libc::rename(cfrom.as_ptr(), cto.as_ptr()) == 0 }
}

fn pread_slice(fd: i32, buf: &mut [u8], off: u64) -> Result<u64, ()> {
    let total = buf.len();
    let mut done: usize = 0;
    while done < total {
        let n = unsafe {
            libc::pread(
                fd,
                buf[done..].as_mut_ptr() as *mut c_void,
                (total - done) as libc::size_t,
                (off + done as u64) as libc::off_t,
            )
        };
        if n < 0 {
            if is_eintr() {
                continue;
            }
            return Err(());
        }
        if n == 0 {
            break;
        }
        done += n as usize;
    }
    Ok(done as u64)
}

fn pwrite_slice(fd: i32, buf: &[u8], off: u64) -> Result<(), ()> {
    let total = buf.len();
    let mut done: usize = 0;
    while done < total {
        let n = unsafe {
            libc::pwrite(
                fd,
                buf[done..].as_ptr() as *const c_void,
                (total - done) as libc::size_t,
                (off + done as u64) as libc::off_t,
            )
        };
        if n < 0 {
            if is_eintr() {
                continue;
            }
            return Err(());
        }
        if n == 0 {
            return Err(());
        }
        done += n as usize;
    }
    Ok(())
}

fn pread_raw_full(fd: i32, dst: *mut u8, len: u64, off: u64) -> bool {
    if len == 0 {
        return true;
    }
    let mut done: u64 = 0;
    while done < len {
        let n = unsafe {
            libc::pread(
                fd,
                dst.add(done as usize) as *mut c_void,
                (len - done) as libc::size_t,
                (off + done) as libc::off_t,
            )
        };
        if n < 0 {
            if is_eintr() {
                continue;
            }
            return false;
        }
        if n == 0 {
            return false;
        }
        done += n as u64;
    }
    true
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
    unsafe {
        let mut handle: *mut c_void = std::ptr::null_mut();
        for name in [c"libzstd.so.1", c"libzstd.so"] {
            handle = dlopen(name.as_ptr(), 1);
            if !handle.is_null() {
                break;
            }
        }
        if handle.is_null() {
            return None;
        }
        macro_rules! load_sym {
            ($name:literal, $ty:ty) => {{
                let p = dlsym(handle, concat!($name, "\0").as_ptr() as *const c_char);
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
        let cctx = unsafe { (z.create_cctx)() };
        if cctx.is_null() {
            return None;
        }
        // ZSTD_c_compressionLevel=100, ZSTD_c_windowLog=101, ZSTD_c_checksumFlag=201.
        for (param, value) in [(100, 3), (101, 18), (201, 1)] {
            let rc = unsafe { (z.cctx_set_parameter)(cctx, param, value) };
            if unsafe { (z.is_error)(rc) } != 0 {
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
        let rc = unsafe { (self.z.cctx_reset)(self.cctx, 1) };
        let err = unsafe { (self.z.is_error)(rc) };
        err == 0
    }

    fn feed(&mut self, input: &[u8], out: &mut Vec<u8>) -> bool {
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
            let ret = unsafe {
                (self.z.compress_stream2)(self.cctx, &mut outb, &mut inb, 0)
            };
            if unsafe { (self.z.is_error)(ret) } != 0 {
                return false;
            }
            if outb.pos > 0 {
                out.extend_from_slice(&self.chunk[..outb.pos]);
            }
            if inb.pos >= inb.size && outb.pos < outb.size {
                return true;
            }
            if inb.pos == prev_in && outb.pos == 0 {
                return false;
            }
        }
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> bool {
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
            let ret = unsafe {
                (self.z.compress_stream2)(self.cctx, &mut outb, &mut inb, 2)
            };
            if unsafe { (self.z.is_error)(ret) } != 0 {
                return false;
            }
            if outb.pos > 0 {
                out.extend_from_slice(&self.chunk[..outb.pos]);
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
        let ptr = unsafe { (z.create_dstream)() };
        if ptr.is_null() {
            return None;
        }
        let rc = unsafe { (z.init_dstream)(ptr) };
        if unsafe { (z.is_error)(rc) } != 0 {
            unsafe {
                (z.free_dstream)(ptr);
            }
            return None;
        }
        Some(Self { z, ptr })
    }
}

impl Drop for DStream {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                (self.z.free_dstream)(self.ptr);
            }
        }
    }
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

    let stream = DStream::new(z)?;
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
        let ret = unsafe { (z.decompress_stream)(stream.ptr, &mut outb, &mut inb) };
        if unsafe { (z.is_error)(ret) } != 0 {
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
}

/* --------------------------------- Region ---------------------------------- */

struct LinearRegion {
    fd: i32,
    _sync: bool,
    _version_id: i32,
    path: String,
    _folder: String,
    offsets: [u64; LINEAR_BUCKETS],
    comp_lens: [u32; LINEAR_BUCKETS],
    raw_lens: [u32; LINEAR_BUCKETS],
    loaded: [u8; LINEAR_BUCKETS],
    dirty: [u8; LINEAR_BUCKETS],
    slot_len: [u32; LINEAR_SLOT_COUNT],
    slot_ver: [u8; LINEAR_SLOT_COUNT],
    slot_off: [u64; LINEAR_SLOT_COUNT],
    in_swap: [u8; LINEAR_SLOT_COUNT],
    data: Vec<u8>,
    file_size: u64,
    swap_fd: i32,
    swap_path: String,
    swap_size: u64,
    closed: bool,
}

impl LinearRegion {
    fn clear_clean_cache(&mut self) {
        for cb in 0..LINEAR_BUCKETS {
            self.loaded[cb] = 0;
            for s in 0..LINEAR_SLOTS_PER_BUCKET {
                let idx = cb * LINEAR_SLOTS_PER_BUCKET + s;
                if self.in_swap[idx] == 0 {
                    self.slot_off[idx] = 0;
                    self.slot_len[idx] = 0;
                    self.slot_ver[idx] = 0;
                }
            }
        }
        self.data = Vec::new();
    }

    fn bucket_raw_len(&self, bucket: usize) -> u64 {
        let mut raw_len = (LINEAR_SLOTS_PER_BUCKET * 8) as u64;
        for s in 0..LINEAR_SLOTS_PER_BUCKET {
            raw_len += self.slot_len[bucket * LINEAR_SLOTS_PER_BUCKET + s] as u64;
        }
        raw_len
    }

    fn ensure_loaded(&mut self, bucket: u32) -> i32 {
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
            self.loaded[bi] = 1;
            return CS_OK;
        }

        if self.data.len() > LINEAR_MAX_CACHE_BYTES {
            let any_dirty = self.dirty.iter().any(|&d| d != 0);
            if !any_dirty {
                self.clear_clean_cache();
            }
        }

        let comp_len = self.comp_lens[bi] as u64;
        let raw_len = self.raw_lens[bi] as u64;
        let off = self.offsets[bi];
        if comp_len == 0 && raw_len == 0 {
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
        let got = match pread_slice(self.fd, &mut comp, off) {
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

        let mut add_bytes: usize = 0;
        for rs in 0..LINEAR_SLOTS_PER_BUCKET {
            if self.in_swap[bi * LINEAR_SLOTS_PER_BUCKET + rs] == 0 {
                add_bytes += slens[rs] as usize;
            }
        }
        if add_bytes > 0 && self.data.try_reserve(add_bytes).is_err() {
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
                    let ln_usize = ln as usize;
                    let pool_off = self.data.len() as u64;
                    let src_off = soffs[slot];
                    let Some(src_end) = src_off.checked_add(ln_usize) else {
                        return CS_ERR_CORRUPT;
                    };
                    if src_end > raw.len() {
                        return CS_ERR_CORRUPT;
                    }
                    self.data.extend_from_slice(&raw[src_off..src_end]);
                    self.slot_off[idx] = pool_off;
                    self.slot_len[idx] = ln;
                    self.slot_ver[idx] = svers[slot];
                }
            }
        }
        self.loaded[bi] = 1;
        CS_OK
    }
}

fn replay_swap(r: &mut LinearRegion) -> bool {
    let Some(size) = fstat_size(r.swap_fd) else {
        return false;
    };
    if size == 0 {
        r.swap_size = 0;
        return true;
    }
    let mut pos: u64 = 0;
    while pos + LINEAR_SWAP_HDR <= size {
        let mut hdr = [0u8; LINEAR_SWAP_HDR as usize];
        let got = match pread_slice(r.swap_fd, &mut hdr, pos) {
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
    folder: String,
    sync: bool,
    version_id: i32,
) -> Option<LinearRegion> {
    let fd = open_region_fd(&path, sync);
    if fd < 0 {
        return None;
    }
    let Some(current_size) = fstat_size(fd) else {
        let _ = close_fd(fd);
        return None;
    };
    let mut offsets = [0u64; LINEAR_BUCKETS];
    let mut comp_lens = [0u32; LINEAR_BUCKETS];
    let mut raw_lens = [0u32; LINEAR_BUCKETS];
    let mut file_size = current_size;

    if current_size == 0 {
        let mut hdr = [0u8; 512];
        put_le32(&mut hdr, 0, LINEAR_MAGIC);
        put_le32(&mut hdr, 4, LINEAR_VERSION);
        if pwrite_slice(fd, &hdr, 0).is_err() {
            let _ = close_fd(fd);
            return None;
        }
        file_size = LINEAR_HEADER_BYTES;
    } else {
        if current_size < LINEAR_HEADER_BYTES {
            let _ = close_fd(fd);
            return None;
        }
        let mut hdr = [0u8; 512];
        let got = match pread_slice(fd, &mut hdr, 0) {
            Ok(g) => g,
            Err(_) => 0,
        };
        if got != LINEAR_HEADER_BYTES {
            let _ = close_fd(fd);
            return None;
        }
        if le32(&hdr, 0) != LINEAR_MAGIC || le32(&hdr, 4) != LINEAR_VERSION {
            let _ = close_fd(fd);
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
    let swap_fd = open_region_fd(&swap_path, false);
    if swap_fd < 0 {
        let _ = close_fd(fd);
        return None;
    }
    let mut state = LinearRegion {
        fd,
        _sync: sync,
        _version_id: version_id,
        path,
        _folder: folder,
        offsets,
        comp_lens,
        raw_lens,
        loaded: [0u8; LINEAR_BUCKETS],
        dirty: [0u8; LINEAR_BUCKETS],
        slot_len: [0u32; LINEAR_SLOT_COUNT],
        slot_ver: [0u8; LINEAR_SLOT_COUNT],
        slot_off: [0u64; LINEAR_SLOT_COUNT],
        in_swap: [0u8; LINEAR_SLOT_COUNT],
        data: Vec::new(),
        file_size,
        swap_fd,
        swap_path,
        swap_size: 0,
        closed: false,
    };
    if !replay_swap(&mut state) {
        let _ = close_fd(state.swap_fd);
        let _ = close_fd(state.fd);
        return None;
    }
    Some(state)
}

fn encode_bucket(
    r: &mut LinearRegion,
    enc: &mut Encoder,
    comp_buf: &mut Vec<u8>,
    read_buf: &mut Vec<u8>,
    bucket: usize,
) -> i32 {
    comp_buf.clear();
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
        if !enc.feed(&hdr, comp_buf) {
            return CS_ERR_IO;
        }
        raw_len += 8;
        if ln != 0 {
            let ln64 = ln as u64;
            raw_len += ln64;
            let off = r.slot_off[idx];
            if r.in_swap[idx] != 0 {
                read_buf.clear();
                read_buf.resize(ln64 as usize, 0);
                let got = match pread_slice(r.swap_fd, read_buf, off) {
                    Ok(g) => g,
                    Err(_) => return CS_ERR_IO,
                };
                if got != ln64 {
                    return CS_ERR_IO;
                }
                if !enc.feed(read_buf, comp_buf) {
                    return CS_ERR_IO;
                }
            } else {
                if off > r.data.len() as u64
                    || ln64 > r.data.len() as u64 - off
                {
                    return CS_ERR_CORRUPT;
                }
                let start = off as usize;
                let end = start + ln as usize;
                if !enc.feed(&r.data[start..end], comp_buf) {
                    return CS_ERR_IO;
                }
            }
        }
    }
    if !enc.finish(comp_buf) {
        return CS_ERR_IO;
    }
    if !comp_buf.is_empty() && raw_len > u32::MAX as u64 {
        return CS_ERR_IO;
    }
    CS_OK
}

fn flush_locked(r: &mut LinearRegion) -> i32 {
    let any_dirty = r.dirty.iter().any(|&d| d != 0);
    if !any_dirty {
        if !r.data.is_empty() {
            r.clear_clean_cache();
        }
        return CS_OK;
    }

    // Preflight every dirty bucket before touching the master file.
    for pre in 0..LINEAR_BUCKETS {
        if r.dirty[pre] != 0 {
            let lrc = r.ensure_loaded(pre as u32);
            if lrc != CS_OK {
                return lrc;
            }
            if r.bucket_raw_len(pre) > LINEAR_MAX_RAW_BUCKET {
                return CS_ERR_TOO_LARGE;
            }
        }
    }

    let Some(z) = get_zstd() else {
        return CS_ERR_IO;
    };
    let Some(mut enc) = Encoder::new(z) else {
        return CS_ERR_IO;
    };
    let mut comp_buf: Vec<u8> = Vec::new();
    let mut read_buf: Vec<u8> = Vec::new();

    for b in 0..LINEAR_BUCKETS {
        if r.dirty[b] == 0 {
            continue;
        }
        let raw_len = r.bucket_raw_len(b);
        let erc = encode_bucket(r, &mut enc, &mut comp_buf, &mut read_buf, b);
        if erc != CS_OK {
            return erc;
        }
        let comp_len = comp_buf.len() as u64;
        if comp_len == 0 || comp_len > u32::MAX as u64 || raw_len > u32::MAX as u64 {
            return CS_ERR_IO;
        }
        let off = r.file_size;
        if pwrite_slice(r.fd, &comp_buf, off).is_err() {
            return CS_ERR_IO;
        }
        r.offsets[b] = off;
        r.comp_lens[b] = comp_len as u32;
        r.raw_lens[b] = raw_len as u32;
        r.file_size = off + comp_len;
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
    if pwrite_slice(r.fd, &hdr, 0).is_err() || !fsync_fd(r.fd) {
        return CS_ERR_IO;
    }
    if r.swap_fd >= 0 && r.swap_size > 0 && ftruncate_fd(r.swap_fd, 0) {
        r.swap_size = 0;
    }

    for b in 0..LINEAR_BUCKETS {
        r.dirty[b] = 0;
        r.loaded[b] = 0;
        for s in 0..LINEAR_SLOTS_PER_BUCKET {
            let idx = b * LINEAR_SLOTS_PER_BUCKET + s;
            r.in_swap[idx] = 0;
            r.slot_off[idx] = 0;
            r.slot_len[idx] = 0;
            r.slot_ver[idx] = 0;
        }
    }
    r.data = Vec::new();
    CS_OK
}

fn compact_locked(r: &mut LinearRegion) -> bool {
    let tmp_path = format!("{}.tmp", r.path);
    unlink_quiet(&tmp_path);
    let tfd = open_region_fd(&tmp_path, false);
    if tfd < 0 {
        return false;
    }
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
    if max_cl > 0 {
        if comp.try_reserve_exact(max_cl as usize).is_err() {
            let _ = close_fd(tfd);
            unlink_quiet(&tmp_path);
            return false;
        }
    }
    for b in 0..LINEAR_BUCKETS {
        let cl = r.comp_lens[b] as u64;
        if cl > 0 {
            comp.resize(cl as usize, 0);
            let got = match pread_slice(r.fd, &mut comp[..cl as usize], r.offsets[b]) {
                Ok(g) => g,
                Err(_) => 0,
            };
            if got != cl {
                let _ = close_fd(tfd);
                unlink_quiet(&tmp_path);
                return false;
            }
            if pwrite_slice(tfd, &comp[..cl as usize], new_off).is_err() {
                let _ = close_fd(tfd);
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
    if pwrite_slice(tfd, &hdr, 0).is_err() || !fsync_fd(tfd) {
        let _ = close_fd(tfd);
        unlink_quiet(&tmp_path);
        return false;
    }
    let _ = close_fd(tfd);
    let _ = close_fd(r.fd);
    r.fd = -1;
    if !rename_path(&tmp_path, &r.path) {
        unlink_quiet(&tmp_path);
        return false;
    }
    r.offsets = new_offsets;
    r.file_size = new_off;
    true
}

fn close_linear(r: &mut LinearRegion) -> i32 {
    let mut rc = flush_locked(r);
    let mut live: u64 = LINEAR_HEADER_BYTES;
    for &cl in &r.comp_lens {
        live += cl as u64;
    }
    if rc == CS_OK && r.fd >= 0 && r.file_size > live + live / 4 + 1_048_576 {
        let _ = compact_locked(r);
    }
    if r.fd >= 0 {
        if !close_fd(r.fd) {
            rc = CS_ERR_IO;
        }
        r.fd = -1;
    }
    if r.swap_fd >= 0 {
        let _ = close_fd(r.swap_fd);
        r.swap_fd = -1;
    }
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
    let rc = r.ensure_loaded(bucket);
    if rc != CS_OK {
        return rc;
    }
    let ver = data[4];
    let off = r.swap_size;
    let mut hdr = [0u8; LINEAR_SWAP_HDR as usize];
    put_le32(&mut hdr, 0, LINEAR_SWAP_MAGIC);
    put_le32(&mut hdr, 4, idx32);
    put_le32(&mut hdr, 8, payload_len as u32);
    hdr[12] = ver;
    if pwrite_slice(r.swap_fd, &hdr, off).is_err() {
        return CS_ERR_IO;
    }
    if payload_len > 0 && pwrite_slice(r.swap_fd, &data[5..], off + LINEAR_SWAP_HDR).is_err() {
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
    let rc = r.ensure_loaded(bucket);
    if rc != CS_OK {
        return rc;
    }
    if r.slot_len[idx] != 0 || r.in_swap[idx] == 1 {
        let off = r.swap_size;
        let mut hdr = [0u8; LINEAR_SWAP_HDR as usize];
        put_le32(&mut hdr, 0, LINEAR_SWAP_MAGIC);
        put_le32(&mut hdr, 4, idx32);
        put_le32(&mut hdr, 8, 0);
        if pwrite_slice(r.swap_fd, &hdr, off).is_err() {
            return CS_ERR_IO;
        }
        r.swap_size = off + LINEAR_SWAP_HDR;
        r.slot_len[idx] = 0;
        r.slot_ver[idx] = 0;
        r.slot_off[idx] = 0;
        r.in_swap[idx] = 2;
        r.dirty[bucket as usize] = 1;
    }
    CS_OK
}

#[allow(clippy::too_many_arguments)]
fn read_chunk_locked(
    r: &mut LinearRegion,
    x: i32,
    z: i32,
    out: Option<*mut u8>,
    out_cap: usize,
    out_len: *mut usize,
    out_version: *mut u8,
    out_external: *mut i32,
) -> i32 {
    let idx32 = region_index(x, z);
    let idx = idx32 as usize;
    let bucket = idx32 >> 6;
    let rc = r.ensure_loaded(bucket);
    if rc != CS_OK {
        return rc;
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
    } else if off > r.data.len() as u64 || need > r.data.len() as u64 - off {
        return CS_ERR_CORRUPT;
    }
    unsafe {
        if !out_len.is_null() {
            out_len.write(need as usize);
        }
        if !out_version.is_null() {
            out_version.write(r.slot_ver[idx]);
        }
        if !out_external.is_null() {
            out_external.write(0);
        }
    }
    match out {
        Some(op) => {
            if out_cap < need as usize {
                return CS_ERR_TOO_LARGE;
            }
            if r.in_swap[idx] != 0 {
                if !pread_raw_full(r.swap_fd, op, need, off) {
                    return CS_ERR_IO;
                }
                return CS_OK;
            }
            let start = off as usize;
            let end = start + need as usize;
            if end > r.data.len() {
                return CS_ERR_CORRUPT;
            }
            unsafe {
                std::ptr::copy_nonoverlapping(r.data.as_ptr().add(start), op, need as usize);
            }
            CS_OK
        }
        None => CS_ERR_TOO_LARGE,
    }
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
    if r.loaded[bi] == 0 && r.comp_lens[bi] == 0 {
        return false;
    }
    if r.ensure_loaded(bucket) != CS_OK {
        return false;
    }
    r.slot_len[idx] != 0
}

/* -------------------------------- Handle table ------------------------------ */

type RegionTable = HashMap<u64, Arc<Mutex<LinearRegion>>>;

fn table() -> &'static Mutex<RegionTable> {
    static TABLE: OnceLock<Mutex<RegionTable>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_table() -> MutexGuard<'static, RegionTable> {
    match table().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

fn lookup(handle: u64) -> Option<Arc<Mutex<LinearRegion>>> {
    if handle == 0 {
        return None;
    }
    lock_table().get(&handle).cloned()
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

fn ffi_guard<T>(default: T, f: impl FnOnce() -> T) -> T {
    crate::clear_trap();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(payload) => {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "native region panic".to_string()
            };
            crate::note_trap(CS_ERR_INTERNAL, &msg);
            default
        }
    }
}

unsafe fn cstr_to_owned(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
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
        guard.fd = -1;
        guard.swap_fd = -1;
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
        let out_opt = if out.is_null() { None } else { Some(out) };
        with_region(handle, CS_ERR_INVALID_ARG, CS_ERR_INVALID_ARG, |r| {
            read_chunk_locked(
                r,
                x,
                z,
                out_opt,
                out_cap,
                out_len,
                out_version,
                out_external,
            )
        })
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
    ffi_guard(0, || {
        with_region(handle, 0, 0, |r| {
            if has_locked(r, x, z) { 1 } else { 0 }
        })
    })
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
                guard.fd = -1;
                guard.swap_fd = -1;
            }
            CS_OK
        } else {
            let exists = lock_table().contains_key(&handle);
            if exists { CS_OK } else { CS_ERR_INVALID_ARG }
        }
    })
}
