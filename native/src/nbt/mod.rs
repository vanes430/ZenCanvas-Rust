//! Zero-allocation, bounds-checked wire-NBT <-> flat CNBT slab codec.
//!
//! All internal parsing, validation, and slab encoding/decoding operate on safe
//! Rust slices (`&[u8]` / `&mut [u8]`). `unsafe` is confined strictly to the C
//! ABI boundary where caller-owned buffers are converted to slices.

mod validate;

#[allow(unused_imports)]
pub(crate) use validate::*;
#[allow(unused_imports)]
use crate::{CS_OK, CS_ERR_CORRUPT, CS_ERR_INTERNAL,
    CS_ERR_INVALID_ARG, CS_ERR_IO, CS_ERR_NOT_FOUND, CS_ERR_TOO_LARGE};

const CS_NBT_ABI_VERSION: u32 = 1;
const CS_NBT_MAGIC: u32 = 0x5442_4E43; // "CNBT" LE
const CS_NBT_MAX_DEPTH: u32 = 512;

const TAG_END: u8 = 0;
const TAG_BYTE: u8 = 1;
const TAG_SHORT: u8 = 2;
const TAG_INT: u8 = 3;
const TAG_LONG: u8 = 4;
const TAG_FLOAT: u8 = 5;
const TAG_DOUBLE: u8 = 6;
const TAG_BYTE_ARRAY: u8 = 7;
const TAG_STRING: u8 = 8;
const TAG_LIST: u8 = 9;
const TAG_COMPOUND: u8 = 10;
const TAG_INT_ARRAY: u8 = 11;
const TAG_LONG_ARRAY: u8 = 12;

// Slab layout (all little-endian):
//   Header (32 bytes):
//     0..4   magic ("CNBT")
//     4..8   version (1)
//     8..12  root_type (10)
//     12..16 token_count
//     16..20 arena_len
//     20..24 flags
//     24..32 reserved (0)
//   Followed by the validated raw wire payload bytes (v1 layout).
const SLAB_HEADER_BYTES: usize = 32;

#[inline]
fn read_le_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
fn write_le_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn write_le_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

/// # Safety
/// `slab` must be valid for writing `SLAB_HEADER_BYTES + wire.len()` bytes (it may be
/// uninitialized) and must not overlap `wire`.
unsafe fn write_slab(wire: &[u8], flags: u32, meta: &DecodedMeta, slab: *mut u8) {
    let mut header = [0u8; SLAB_HEADER_BYTES];
    write_le_u32(&mut header, 0, CS_NBT_MAGIC);
    write_le_u32(&mut header, 4, CS_NBT_ABI_VERSION);
    write_le_u32(&mut header, 8, meta.root as u32);
    write_le_u32(&mut header, 12, meta.tags);
    write_le_u32(&mut header, 16, wire.len() as u32);
    write_le_u32(&mut header, 20, flags);
    write_le_u64(&mut header, 24, 0u64);
    // SAFETY: Upheld by the caller.
    unsafe {
        std::ptr::copy_nonoverlapping(header.as_ptr(), slab, SLAB_HEADER_BYTES);
        std::ptr::copy_nonoverlapping(wire.as_ptr(), slab.add(SLAB_HEADER_BYTES), wire.len());
    }
}

fn validate_slab_header(slab: &[u8]) -> Result<usize, i32> {
    if slab.len() < SLAB_HEADER_BYTES {
        return Err(CS_ERR_INVALID_ARG);
    }
    if read_le_u32(slab, 0) != CS_NBT_MAGIC {
        return Err(CS_ERR_CORRUPT);
    }
    if read_le_u32(slab, 4) != CS_NBT_ABI_VERSION {
        return Err(CS_ERR_CORRUPT);
    }
    let need = read_le_u32(slab, 16) as usize;
    if need > slab.len() - SLAB_HEADER_BYTES {
        return Err(CS_ERR_CORRUPT);
    }
    Ok(need)
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_nbt_abi_version() -> u32 {
    crate::ffi_guard(CS_NBT_ABI_VERSION, || cs_nbt_abi_version_inner())
}

fn cs_nbt_abi_version_inner() -> u32 {
    CS_NBT_ABI_VERSION
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_nbt_decode(
    wire: *const u8,
    wire_len: usize,
    flags: u32,
    slab: *mut u8,
    slab_cap: usize,
    out_slab_len: *mut u64,
    out_root_type: *mut u32,
    out_tag_count: *mut u32,
) -> i32 {
    crate::ffi_guard(CS_ERR_INTERNAL, || cs_nbt_decode_inner(wire, wire_len, flags, slab, slab_cap, out_slab_len, out_root_type, out_tag_count))
}

fn cs_nbt_decode_inner(
    wire: *const u8,
    wire_len: usize,
    flags: u32,
    slab: *mut u8,
    slab_cap: usize,
    out_slab_len: *mut u64,
    out_root_type: *mut u32,
    out_tag_count: *mut u32,
) -> i32 {
    if wire.is_null() || wire_len < 3 || wire_len > isize::MAX as usize {
        return CS_ERR_INVALID_ARG;
    }
    // SAFETY: Caller guarantees `wire` is valid for reading `wire_len` bytes.
    let wire_slice = unsafe { std::slice::from_raw_parts(wire, wire_len) };
    let meta = match validate_wire(wire_slice) {
        Ok(m) => m,
        Err(rc) => return rc,
    };

    // SAFETY: Caller guarantees non-null out pointers are valid and aligned for writes.
    unsafe {
        if !out_slab_len.is_null() {
            out_slab_len.write(meta.need as u64);
        }
        if !out_root_type.is_null() {
            out_root_type.write(meta.root as u32);
        }
        if !out_tag_count.is_null() {
            out_tag_count.write(meta.tags);
        }
    }

    if slab.is_null() || slab_cap < meta.need || meta.need > isize::MAX as usize {
        return CS_ERR_TOO_LARGE;
    }
    // SAFETY: Caller guarantees `slab` is valid for writing `slab_cap >= meta.need` bytes
    // and does not overlap `wire`; the slab may be uninitialized.
    unsafe { write_slab(wire_slice, flags, &meta, slab) };
    CS_OK
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_nbt_encode(
    slab: *const u8,
    slab_len: usize,
    wire: *mut u8,
    wire_cap: usize,
    out_wire_len: *mut u64,
) -> i32 {
    crate::ffi_guard(CS_ERR_INTERNAL, || cs_nbt_encode_inner(slab, slab_len, wire, wire_cap, out_wire_len))
}

fn cs_nbt_encode_inner(
    slab: *const u8,
    slab_len: usize,
    wire: *mut u8,
    wire_cap: usize,
    out_wire_len: *mut u64,
) -> i32 {
    if slab.is_null() || slab_len < SLAB_HEADER_BYTES || slab_len > isize::MAX as usize {
        return CS_ERR_INVALID_ARG;
    }
    // SAFETY: Caller guarantees `slab` is valid for reading `slab_len` bytes.
    let slab_slice = unsafe { std::slice::from_raw_parts(slab, slab_len) };
    let need = match validate_slab_header(slab_slice) {
        Ok(n) => n,
        Err(rc) => return rc,
    };

    if !out_wire_len.is_null() {
        // SAFETY: Caller guarantees non-null `out_wire_len` is valid for writes.
        unsafe { out_wire_len.write(need as u64) };
    }
    if wire.is_null() || wire_cap < need {
        return CS_ERR_TOO_LARGE;
    }
    if need > 0 {
        let src = &slab_slice[SLAB_HEADER_BYTES..SLAB_HEADER_BYTES + need];
        // SAFETY: Caller guarantees `wire` is valid for writing `wire_cap >= need` bytes
        // (possibly uninitialized) and does not overlap `slab`.
        unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), wire, need) };
    }
    CS_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_wire_nbt() -> Vec<u8> {
        let mut w = Vec::new();
        // Root TAG_COMPOUND, name ""
        w.push(TAG_COMPOUND);
        w.extend_from_slice(&0u16.to_be_bytes());
        // TAG_INT "x" = 42
        w.push(TAG_INT);
        w.extend_from_slice(&1u16.to_be_bytes());
        w.push(b'x');
        w.extend_from_slice(&42i32.to_be_bytes());
        // TAG_STRING "s" = "hi"
        w.push(TAG_STRING);
        w.extend_from_slice(&1u16.to_be_bytes());
        w.push(b's');
        w.extend_from_slice(&2u16.to_be_bytes());
        w.extend_from_slice(b"hi");
        // TAG_LIST "l" of 2 TAG_BYTEs
        w.push(TAG_LIST);
        w.extend_from_slice(&1u16.to_be_bytes());
        w.push(b'l');
        w.push(TAG_BYTE);
        w.extend_from_slice(&2u32.to_be_bytes());
        w.extend_from_slice(&[7, 8]);
        // TAG_END
        w.push(TAG_END);
        w
    }

    #[test]
    fn decode_encode_roundtrip_and_size_query() {
        assert_eq!(cs_nbt_abi_version(), 1);
        let wire = sample_wire_nbt();

        let mut slab_len = 0u64;
        let mut root_type = 0u32;
        let mut tag_count = 0u32;

        // Size query with null slab
        let rc = cs_nbt_decode(
            wire.as_ptr(),
            wire.len(),
            0,
            std::ptr::null_mut(),
            0,
            &mut slab_len,
            &mut root_type,
            &mut tag_count,
        );
        assert_eq!(rc, CS_ERR_TOO_LARGE);
        assert_eq!(slab_len as usize, SLAB_HEADER_BYTES + wire.len());
        assert_eq!(root_type, TAG_COMPOUND as u32);
        assert_eq!(tag_count, 6); // root + int + string + list + 2 list elements

        // Deliberately uninitialized output: the C ABI only requires writable memory.
        let mut slab: Vec<u8> = Vec::with_capacity(slab_len as usize);
        let rc = cs_nbt_decode(
            wire.as_ptr(),
            wire.len(),
            0x55,
            slab.as_mut_ptr(),
            slab.capacity(),
            &mut slab_len,
            &mut root_type,
            &mut tag_count,
        );
        assert_eq!(rc, CS_OK);
        // SAFETY: decode wrote `slab_len` bytes.
        unsafe { slab.set_len(slab_len as usize) };

        let mut out_wire_len = 0u64;
        let rc = cs_nbt_encode(
            slab.as_ptr(),
            slab.len(),
            std::ptr::null_mut(),
            0,
            &mut out_wire_len,
        );
        assert_eq!(rc, CS_ERR_TOO_LARGE);
        assert_eq!(out_wire_len as usize, wire.len());

        let mut roundtrip: Vec<u8> = Vec::with_capacity(out_wire_len as usize);
        let rc = cs_nbt_encode(
            slab.as_ptr(),
            slab.len(),
            roundtrip.as_mut_ptr(),
            roundtrip.capacity(),
            &mut out_wire_len,
        );
        assert_eq!(rc, CS_OK);
        // SAFETY: encode wrote `out_wire_len` bytes.
        unsafe { roundtrip.set_len(out_wire_len as usize) };
        assert_eq!(roundtrip, wire);
    }

    fn decode_size_query(wire: &[u8]) -> (i32, u64, u32, u32) {
        let mut slab_len = 0u64;
        let mut root_type = 0u32;
        let mut tag_count = 0u32;
        let rc = cs_nbt_decode(
            wire.as_ptr(),
            wire.len(),
            0,
            std::ptr::null_mut(),
            0,
            &mut slab_len,
            &mut root_type,
            &mut tag_count,
        );
        (rc, slab_len, root_type, tag_count)
    }

    #[test]
    fn signed_lengths_and_deep_nesting() {
        // Negative byte-array length is corrupt in Java semantics.
        let mut bad = vec![TAG_COMPOUND, 0, 0];
        bad.push(TAG_BYTE_ARRAY);
        bad.extend_from_slice(&0u16.to_be_bytes());
        bad.extend_from_slice(&(-1i32).to_be_bytes());
        bad.push(TAG_END);
        assert_eq!(decode_size_query(&bad).0, CS_ERR_CORRUPT);

        // Negative list length reads as an empty list (vanilla behavior).
        let mut empty_list = vec![TAG_COMPOUND, 0, 0];
        empty_list.push(TAG_LIST);
        empty_list.extend_from_slice(&1u16.to_be_bytes());
        empty_list.push(b'l');
        empty_list.push(TAG_END);
        empty_list.extend_from_slice(&(-3i32).to_be_bytes());
        empty_list.push(TAG_END);
        let (rc, _, _, tags) = decode_size_query(&empty_list);
        assert_eq!(rc, CS_ERR_TOO_LARGE); // size query: valid wire, null slab
        assert_eq!(tags, 2); // root compound + the list itself

        // 600 nested compounds exceed the depth cap without recursion blowup.
        let mut deep = vec![TAG_COMPOUND];
        deep.extend_from_slice(&0u16.to_be_bytes());
        for _ in 0..600 {
            deep.push(TAG_COMPOUND);
            deep.extend_from_slice(&0u16.to_be_bytes());
        }
        assert_eq!(decode_size_query(&deep).0, CS_ERR_CORRUPT);
    }

    #[test]
    fn rejects_corrupt_wire_and_mutf8() {
        // Embedded NUL in key is invalid in Java modified-UTF-8
        let bad_mutf8 = [TAG_COMPOUND, 0, 1, 0, TAG_END];
        assert_eq!(
            cs_nbt_decode(
                bad_mutf8.as_ptr(),
                bad_mutf8.len(),
                0,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ),
            CS_ERR_CORRUPT
        );

        // Trailing garbage after TAG_END
        let trailing = [TAG_COMPOUND, 0, 0, TAG_END, 0xFF];
        assert_eq!(
            cs_nbt_decode(
                trailing.as_ptr(),
                trailing.len(),
                0,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ),
            CS_ERR_CORRUPT
        );
    }
}
