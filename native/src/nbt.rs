//! Zero-allocation, bounds-checked wire-NBT <-> flat CNBT slab codec.
//!
//! C ABI exports (`cs_nbt_*`) use only raw pointer operations and caller-owned
//! buffers; no native allocation occurs on any path.

const CS_NBT_ABI_VERSION: u32 = 1;
const CS_NBT_MAGIC: u32 = 0x5442_4E43; // "CNBT" LE
const CS_NBT_MAX_DEPTH: u32 = 512;

const CS_OK: i32 = 0;
const CS_ERR_INVALID_ARG: i32 = -1;
const CS_ERR_CORRUPT: i32 = -3;
const CS_ERR_TOO_LARGE: i32 = -7;

// Standard NBT tag IDs.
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
unsafe fn read_u8(base: *const u8, off: usize) -> u8 {
    unsafe { *base.add(off) }
}

#[inline]
unsafe fn write_u8(base: *mut u8, off: usize, v: u8) {
    unsafe { *base.add(off) = v };
}

#[inline]
unsafe fn read_be_u16(base: *const u8, off: usize) -> u16 {
    let b0 = unsafe { read_u8(base, off) } as u16;
    let b1 = unsafe { read_u8(base, off + 1) } as u16;
    (b0 << 8) | b1
}

#[inline]
unsafe fn read_be_u32(base: *const u8, off: usize) -> u32 {
    let b0 = unsafe { read_u8(base, off) } as u32;
    let b1 = unsafe { read_u8(base, off + 1) } as u32;
    let b2 = unsafe { read_u8(base, off + 2) } as u32;
    let b3 = unsafe { read_u8(base, off + 3) } as u32;
    (b0 << 24) | (b1 << 16) | (b2 << 8) | b3
}

#[inline]
unsafe fn read_le_u32(base: *const u8, off: usize) -> u32 {
    let b0 = unsafe { read_u8(base, off) } as u32;
    let b1 = unsafe { read_u8(base, off + 1) } as u32;
    let b2 = unsafe { read_u8(base, off + 2) } as u32;
    let b3 = unsafe { read_u8(base, off + 3) } as u32;
    b0 | (b1 << 8) | (b2 << 16) | (b3 << 24)
}

#[inline]
unsafe fn write_le_u32(base: *mut u8, off: usize, v: u32) {
    unsafe {
        write_u8(base, off, (v & 0xFF) as u8);
        write_u8(base, off + 1, ((v >> 8) & 0xFF) as u8);
        write_u8(base, off + 2, ((v >> 16) & 0xFF) as u8);
        write_u8(base, off + 3, ((v >> 24) & 0xFF) as u8);
    }
}

#[inline]
unsafe fn write_le_u64(base: *mut u8, off: usize, v: u64) {
    unsafe {
        write_le_u32(base, off, (v & 0xFFFF_FFFF) as u32);
        write_le_u32(base, off + 4, (v >> 32) as u32);
    }
}

/// Validates a Java modified-UTF-8 byte span without allocating.
unsafe fn validate_mutf8(wire: *const u8, start: usize, byte_len: usize) -> i32 {
    let mut pos = start;
    let Some(end) = start.checked_add(byte_len) else {
        return CS_ERR_CORRUPT;
    };
    while pos < end {
        let b0 = unsafe { read_u8(wire, pos) };
        if (b0 & 0x80) == 0 {
            if b0 == 0 {
                return CS_ERR_CORRUPT;
            }
            pos += 1;
        } else if (b0 & 0xE0) == 0xC0 {
            if end - pos < 2 {
                return CS_ERR_CORRUPT;
            }
            let b1 = unsafe { read_u8(wire, pos + 1) };
            if (b1 & 0xC0) != 0x80 {
                return CS_ERR_CORRUPT;
            }
            pos += 2;
        } else if (b0 & 0xF0) == 0xE0 {
            if end - pos < 3 {
                return CS_ERR_CORRUPT;
            }
            let b1 = unsafe { read_u8(wire, pos + 1) };
            let b2 = unsafe { read_u8(wire, pos + 2) };
            if ((b1 & 0xC0) != 0x80) || ((b2 & 0xC0) != 0x80) {
                return CS_ERR_CORRUPT;
            }
            pos += 3;
        } else {
            return CS_ERR_CORRUPT;
        }
    }
    CS_OK
}

/// Validates wire-NBT payload framing and counts total tags (dry run / fast validator).
unsafe fn validate_payload(
    wire: *const u8,
    wire_len: usize,
    pos: &mut usize,
    tag: u8,
    depth: u32,
    tags: &mut u32,
) -> i32 {
    if depth > CS_NBT_MAX_DEPTH {
        return CS_ERR_CORRUPT;
    }
    *tags = tags.wrapping_add(1);
    let remaining = wire_len.saturating_sub(*pos);
    if tag == TAG_BYTE {
        if remaining < 1 {
            return CS_ERR_CORRUPT;
        }
        *pos += 1;
    } else if tag == TAG_SHORT {
        if remaining < 2 {
            return CS_ERR_CORRUPT;
        }
        *pos += 2;
    } else if tag == TAG_INT || tag == TAG_FLOAT {
        if remaining < 4 {
            return CS_ERR_CORRUPT;
        }
        *pos += 4;
    } else if tag == TAG_LONG || tag == TAG_DOUBLE {
        if remaining < 8 {
            return CS_ERR_CORRUPT;
        }
        *pos += 8;
    } else if tag == TAG_BYTE_ARRAY {
        if remaining < 4 {
            return CS_ERR_CORRUPT;
        }
        let n = unsafe { read_be_u32(wire, *pos) } as usize;
        *pos += 4;
        if n > wire_len - *pos {
            return CS_ERR_CORRUPT;
        }
        *pos += n;
    } else if tag == TAG_STRING {
        if remaining < 2 {
            return CS_ERR_CORRUPT;
        }
        let n = unsafe { read_be_u16(wire, *pos) } as usize;
        *pos += 2;
        if n > wire_len - *pos {
            return CS_ERR_CORRUPT;
        }
        let vrc = unsafe { validate_mutf8(wire, *pos, n) };
        if vrc != CS_OK {
            return vrc;
        }
        *pos += n;
    } else if tag == TAG_INT_ARRAY {
        if remaining < 4 {
            return CS_ERR_CORRUPT;
        }
        let n = unsafe { read_be_u32(wire, *pos) } as usize;
        *pos += 4;
        if (n as u64) > ((wire_len - *pos) as u64) / 4 {
            return CS_ERR_CORRUPT;
        }
        *pos += n * 4;
    } else if tag == TAG_LONG_ARRAY {
        if remaining < 4 {
            return CS_ERR_CORRUPT;
        }
        let n = unsafe { read_be_u32(wire, *pos) } as usize;
        *pos += 4;
        if (n as u64) > ((wire_len - *pos) as u64) / 8 {
            return CS_ERR_CORRUPT;
        }
        *pos += n * 8;
    } else if tag == TAG_LIST {
        if remaining < 5 {
            return CS_ERR_CORRUPT;
        }
        let elem = unsafe { read_u8(wire, *pos) };
        let n = unsafe { read_be_u32(wire, *pos + 1) };
        *pos += 5;
        let mut i: u32 = 0;
        while i < n {
            let rc = unsafe {
                validate_payload(
                    wire,
                    wire_len,
                    pos,
                    elem,
                    depth.saturating_add(1),
                    tags,
                )
            };
            if rc != CS_OK {
                return rc;
            }
            i = i.wrapping_add(1);
        }
    } else if tag == TAG_COMPOUND {
        loop {
            if wire_len - *pos < 1 {
                return CS_ERR_CORRUPT;
            }
            let child = unsafe { read_u8(wire, *pos) };
            *pos += 1;
            if child == TAG_END {
                break;
            }
            if wire_len - *pos < 2 {
                return CS_ERR_CORRUPT;
            }
            let klen = unsafe { read_be_u16(wire, *pos) } as usize;
            *pos += 2;
            if klen > wire_len - *pos {
                return CS_ERR_CORRUPT;
            }
            let krc = unsafe { validate_mutf8(wire, *pos, klen) };
            if krc != CS_OK {
                return krc;
            }
            *pos += klen;
            let rc = unsafe {
                validate_payload(
                    wire,
                    wire_len,
                    pos,
                    child,
                    depth.saturating_add(1),
                    tags,
                )
            };
            if rc != CS_OK {
                return rc;
            }
        }
    } else {
        return CS_ERR_CORRUPT;
    }
    CS_OK
}

fn nbt_decode(
    wire: *const u8,
    wire_len: usize,
    flags: u32,
    slab: *mut u8,
    slab_cap: usize,
    out_slab_len: *mut u64,
    out_root_type: *mut u32,
    out_tag_count: *mut u32,
) -> i32 {
    if wire.is_null() || wire_len < 3 {
        return CS_ERR_INVALID_ARG;
    }
    let root = unsafe { read_u8(wire, 0) };
    if root != TAG_COMPOUND {
        return CS_ERR_CORRUPT;
    }
    let name_len = unsafe { read_be_u16(wire, 1) } as usize;
    if name_len > wire_len - 3 {
        return CS_ERR_CORRUPT;
    }
    let nrc = unsafe { validate_mutf8(wire, 3, name_len) };
    if nrc != CS_OK {
        return nrc;
    }
    let mut pos = 3 + name_len;
    let mut tags: u32 = 0;
    let rc = unsafe { validate_payload(wire, wire_len, &mut pos, root, 0, &mut tags) };
    if rc != CS_OK {
        return rc;
    }
    if pos != wire_len {
        return CS_ERR_CORRUPT;
    }

    let Some(need) = SLAB_HEADER_BYTES.checked_add(wire_len) else {
        return CS_ERR_TOO_LARGE;
    };
    if !out_slab_len.is_null() {
        unsafe { out_slab_len.write(need as u64) };
    }
    if !out_root_type.is_null() {
        unsafe { out_root_type.write(root as u32) };
    }
    if !out_tag_count.is_null() {
        unsafe { out_tag_count.write(tags) };
    }
    if slab.is_null() || slab_cap < need {
        return CS_ERR_TOO_LARGE;
    }

    unsafe {
        write_le_u32(slab, 0, CS_NBT_MAGIC);
        write_le_u32(slab, 4, CS_NBT_ABI_VERSION);
        write_le_u32(slab, 8, root as u32);
        write_le_u32(slab, 12, tags);
        write_le_u32(slab, 16, wire_len as u32);
        write_le_u32(slab, 20, flags);
        write_le_u64(slab, 24, 0u64);

        let mut i = 0usize;
        while i < wire_len {
            write_u8(slab, SLAB_HEADER_BYTES + i, read_u8(wire, i));
            i += 1;
        }
    }
    CS_OK
}

fn nbt_encode(
    slab: *const u8,
    slab_len: usize,
    wire: *mut u8,
    wire_cap: usize,
    out_wire_len: *mut u64,
) -> i32 {
    if slab.is_null() || slab_len < SLAB_HEADER_BYTES {
        return CS_ERR_INVALID_ARG;
    }
    if unsafe { read_le_u32(slab, 0) } != CS_NBT_MAGIC {
        return CS_ERR_CORRUPT;
    }
    if unsafe { read_le_u32(slab, 4) } != CS_NBT_ABI_VERSION {
        return CS_ERR_CORRUPT;
    }
    let need = unsafe { read_le_u32(slab, 16) } as usize;
    if need > slab_len - SLAB_HEADER_BYTES {
        return CS_ERR_CORRUPT;
    }
    if !out_wire_len.is_null() {
        unsafe { out_wire_len.write(need as u64) };
    }
    if wire.is_null() || wire_cap < need {
        return CS_ERR_TOO_LARGE;
    }
    unsafe {
        let mut i = 0usize;
        while i < need {
            write_u8(wire, i, read_u8(slab, SLAB_HEADER_BYTES + i));
            i += 1;
        }
    }
    CS_OK
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_nbt_abi_version() -> u32 {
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
    nbt_decode(
        wire,
        wire_len,
        flags,
        slab,
        slab_cap,
        out_slab_len,
        out_root_type,
        out_tag_count,
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_nbt_encode(
    slab: *const u8,
    slab_len: usize,
    wire: *mut u8,
    wire_cap: usize,
    out_wire_len: *mut u64,
) -> i32 {
    nbt_encode(slab, slab_len, wire, wire_cap, out_wire_len)
}
