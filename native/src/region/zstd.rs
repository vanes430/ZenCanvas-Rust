#[allow(unused_imports)]
use crate::{CS_OK, CS_ERR_CORRUPT, CS_ERR_INTERNAL,
    CS_ERR_INVALID_ARG, CS_ERR_IO, CS_ERR_NOT_FOUND, CS_ERR_TOO_LARGE};
use super::*;

/* ----------------------------------- Zstd ----------------------------------- */

type ZstdCreateCCtx = unsafe extern "C" fn() -> *mut c_void;
type ZstdFreeCCtx = unsafe extern "C" fn(*mut c_void) -> usize;
type ZstdCCtxSetParameter = unsafe extern "C" fn(*mut c_void, c_int, c_int) -> usize;
type ZstdCCtxReset = unsafe extern "C" fn(*mut c_void, c_int) -> usize;
type ZstdCCtxSetPledgedSrcSize = unsafe extern "C" fn(*mut c_void, u64) -> usize;
type ZstdCompressStream2 =
    unsafe extern "C" fn(*mut c_void, *mut ZstdOutBuffer, *mut ZstdInBuffer, c_int) -> usize;
type ZstdCreateDStream = unsafe extern "C" fn() -> *mut c_void;
type ZstdFreeDStream = unsafe extern "C" fn(*mut c_void) -> usize;
type ZstdInitDStream = unsafe extern "C" fn(*mut c_void) -> usize;
type ZstdDecompressStream =
    unsafe extern "C" fn(*mut c_void, *mut ZstdOutBuffer, *mut ZstdInBuffer) -> usize;
type ZstdIsError = unsafe extern "C" fn(usize) -> c_uint;

#[repr(C)]
pub(crate) struct ZstdInBuffer {
    pub(crate) src: *const c_void,
    pub(crate) size: usize,
    pub(crate) pos: usize,
}

#[repr(C)]
pub(crate) struct ZstdOutBuffer {
    pub(crate) dst: *mut c_void,
    pub(crate) size: usize,
    pub(crate) pos: usize,
}

pub(crate) struct Zstd {
    pub(crate) _handle: usize,
    pub(crate) create_cctx: ZstdCreateCCtx,
    pub(crate) free_cctx: ZstdFreeCCtx,
    pub(crate) cctx_set_parameter: ZstdCCtxSetParameter,
    pub(crate) cctx_reset: ZstdCCtxReset,
    pub(crate) cctx_set_pledged_src_size: Option<ZstdCCtxSetPledgedSrcSize>,
    pub(crate) compress_stream2: ZstdCompressStream2,
    pub(crate) create_dstream: ZstdCreateDStream,
    pub(crate) free_dstream: ZstdFreeDStream,
    pub(crate) init_dstream: ZstdInitDStream,
    pub(crate) decompress_stream: ZstdDecompressStream,
    pub(crate) is_error: ZstdIsError,
}

pub(crate) fn get_zstd() -> Option<&'static Zstd> {
    static ZSTD: OnceLock<Option<Zstd>> = OnceLock::new();
    ZSTD.get_or_init(load_zstd).as_ref()
}

pub(crate) fn load_zstd() -> Option<Zstd> {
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
        macro_rules! load_sym_opt {
            ($name:literal, $ty:ty) => {{
                let p = libc::dlsym(handle, concat!($name, "\0").as_ptr() as *const c_char);
                if p.is_null() {
                    None
                } else {
                    Some(std::mem::transmute::<*mut c_void, $ty>(p))
                }
            }};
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
            cctx_set_pledged_src_size: load_sym_opt!("ZSTD_CCtx_setPledgedSrcSize", ZstdCCtxSetPledgedSrcSize),
            compress_stream2: load_sym!("ZSTD_compressStream2", ZstdCompressStream2),
            create_dstream: load_sym!("ZSTD_createDStream", ZstdCreateDStream),
            free_dstream: load_sym!("ZSTD_freeDStream", ZstdFreeDStream),
            init_dstream: load_sym!("ZSTD_initDStream", ZstdInitDStream),
            decompress_stream: load_sym!("ZSTD_decompressStream", ZstdDecompressStream),
            is_error: load_sym!("ZSTD_isError", ZstdIsError),
        })
    }
}

pub(crate) struct Encoder {
    pub(crate) z: &'static Zstd,
    pub(crate) cctx: *mut c_void,
    pub(crate) chunk: Vec<u8>,
}

impl Encoder {
    pub(crate) fn new(z: &'static Zstd) -> Option<Self> {
        // SAFETY: `z` holds valid resolved `libzstd` function pointers.
        let cctx = unsafe { (z.create_cctx)() };
        if cctx.is_null() {
            return None;
        }
        // ZSTD_c_compressionLevel=100, ZSTD_c_windowLog=101 (configurable via env,
        // clamped in region::zstd_level/zstd_window_log), ZSTD_c_checksumFlag=201 (always on).
        for (param, value) in [(100, zstd_level()), (101, zstd_window_log()), (201, 1)] {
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

    pub(crate) fn reset(&mut self) -> bool {
        // ZSTD_reset_session_only = 1; keeps compression parameters.
        // SAFETY: `self.cctx` is a valid `ZSTD_CCtx*` exclusively owned by `&mut self`.
        unsafe {
            let rc = (self.z.cctx_reset)(self.cctx, 1);
            (self.z.is_error)(rc) == 0
        }
    }

    pub(crate) fn set_pledged_src_size(&mut self, raw_len: u64) -> bool {
        let Some(set_pledged) = self.z.cctx_set_pledged_src_size else {
            return true;
        };
        // SAFETY: `self.cctx` is a valid non-null `ZSTD_CCtx*` exclusively owned by `&mut self`;
        // called after `reset` and before feeding this frame's input.
        unsafe {
            let rc = set_pledged(self.cctx, raw_len);
            (self.z.is_error)(rc) == 0
        }
    }

    pub(crate) fn feed_into(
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

    pub(crate) fn finish_into(&mut self, mut emit: impl FnMut(&[u8]) -> bool) -> bool {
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

pub(crate) struct DStream {
    pub(crate) z: &'static Zstd,
    pub(crate) ptr: *mut c_void,
}

impl DStream {
    pub(crate) fn new(z: &'static Zstd) -> Option<Self> {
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

    pub(crate) fn reset(&mut self) -> bool {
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

pub(crate) fn with_tls_encoder<R>(z: &'static Zstd, f: impl FnOnce(&mut Encoder) -> R) -> Option<R> {
    TLS_ENCODER.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Encoder::new(z);
        }
        slot.as_mut().map(f)
    })
}

pub(crate) fn zstd_decompress(z: &'static Zstd, compressed: &[u8], raw_len: usize) -> Option<Vec<u8>> {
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

