//! ZenCanvas-Rust native stream layer: B_LINEAR region storage, MC 26.1.2 noise/tape
//! evaluation, DivineMC worldgen helpers, and CNBT codec, exported through the C ABI.

#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(not(unix))]
compile_error!("canvas_stream native layer requires Unix (Linux/macOS); Windows is not supported");

#[cfg(feature = "region")]
mod region;
#[cfg(feature = "noise")]
mod noise;
#[cfg(feature = "nbt")]
mod nbt;

#[cfg(all(test, feature = "region", feature = "noise", feature = "nbt", feature = "experimental-worldgen"))]
mod ffi_tests;

use std::cell::RefCell;
use std::ffi::CString;

thread_local! {
    static LAST_TRAP_CODE: RefCell<i32> = const { RefCell::new(0) };
    static LAST_TRAP_MSG: RefCell<CString> = RefCell::new(CString::new("").unwrap());
}

/// Record a caught panic/error for the Java FFM bridge. Cleared by every new export entry.
pub(crate) fn note_trap(code: i32, msg: &str) {
    LAST_TRAP_CODE.with(|c| *c.borrow_mut() = code);
    LAST_TRAP_MSG.with(|m| {
        let clean = msg.replace('\0', " ");
        *m.borrow_mut() = CString::new(clean).unwrap_or_else(|_| CString::new("native trap").unwrap());
    });
}

pub(crate) fn clear_trap() {
    let had_trap = LAST_TRAP_CODE.with(|c| {
        let prev = *c.borrow();
        if prev != 0 {
            *c.borrow_mut() = 0;
        }
        prev != 0
    });
    if had_trap {
        LAST_TRAP_MSG.with(|m| *m.borrow_mut() = CString::default());
    }
}

/// Error code reported (and returned via `default`) when a panic is caught at the
/// FFI boundary. Panics must never unwind across `extern "C"` (that aborts the JVM
/// process on edition 2024); every export in `noise`/`nbt`/`region` goes through
/// this guard. The no-panic path is a single `catch_unwind` + trap check.
pub(crate) const CS_OK: i32 = 0;
pub(crate) const CS_ERR_INVALID_ARG: i32 = -1;
pub(crate) const CS_ERR_IO: i32 = -2;
pub(crate) const CS_ERR_CORRUPT: i32 = -3;
pub(crate) const CS_ERR_TOO_LARGE: i32 = -7;
pub(crate) const CS_ERR_NOT_FOUND: i32 = -9;
pub(crate) const CS_ERR_INTERNAL: i32 = -8;

pub(crate) fn ffi_guard<T>(default: T, f: impl FnOnce() -> T) -> T {
    clear_trap();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(payload) => {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "native panic".to_string()
            };
            note_trap(CS_ERR_INTERNAL, &msg);
            default
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn canvas_last_trap_code() -> i32 {
    LAST_TRAP_CODE.with(|c| *c.borrow())
}

#[unsafe(no_mangle)]
pub extern "C" fn canvas_last_trap_msg() -> *const libc::c_char {
    LAST_TRAP_MSG.with(|m| m.borrow().as_ptr())
}

/// Copy the last trap message (UTF-8, without trailing NUL) into a caller-owned buffer.
/// Returns the number of bytes written (truncated to `cap`), avoiding `MemorySegment.reinterpret`
/// on raw native pointers in Java Panama FFM.
#[unsafe(no_mangle)]
pub extern "C" fn canvas_last_trap_msg_copy(out: *mut u8, cap: usize) -> usize {
    if out.is_null() || cap == 0 || cap > isize::MAX as usize {
        return 0;
    }
    LAST_TRAP_MSG.with(|m| {
        let msg = m.borrow();
        let bytes = msg.as_bytes();
        let n = bytes.len().min(cap);
        if n > 0 {
            // SAFETY: Caller guarantees `out` is valid for writing `cap >= n` bytes; the
            // buffer may be uninitialized.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, n) };
        }
        n
    })
}
