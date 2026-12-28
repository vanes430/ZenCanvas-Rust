//! ZenCanvas-Rust native stream layer: B_LINEAR region storage, MC 26.1.2 noise/tape
//! evaluation, DivineMC worldgen helpers, and CNBT codec, exported through the C ABI.

#![deny(unsafe_op_in_unsafe_fn)]

mod region;
mod noise;
mod nbt;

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
    LAST_TRAP_CODE.with(|c| *c.borrow_mut() = 0);
    LAST_TRAP_MSG.with(|m| *m.borrow_mut() = CString::new("").unwrap());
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
