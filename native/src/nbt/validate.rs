#[allow(unused_imports)]
use crate::{CS_OK, CS_ERR_CORRUPT, CS_ERR_INTERNAL,
    CS_ERR_INVALID_ARG, CS_ERR_IO, CS_ERR_NOT_FOUND, CS_ERR_TOO_LARGE};
use super::*;

pub(crate) fn read_be_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([buf[off], buf[off + 1]])
}

#[inline]
pub(crate) fn read_be_i32(buf: &[u8], off: usize) -> i32 {
    i32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
/// Validates a Java modified-UTF-8 byte span without allocating.
pub(crate) fn validate_mutf8(bytes: &[u8]) -> i32 {
    let mut pos = 0usize;
    let end = bytes.len();
    while pos < end {
        let b0 = bytes[pos];
        if (b0 & 0x80) == 0 {
            if b0 == 0 {
                return CS_ERR_CORRUPT;
            }
            pos += 1;
        } else if (b0 & 0xE0) == 0xC0 {
            if end - pos < 2 {
                return CS_ERR_CORRUPT;
            }
            let b1 = bytes[pos + 1];
            if (b1 & 0xC0) != 0x80 {
                return CS_ERR_CORRUPT;
            }
            pos += 2;
        } else if (b0 & 0xF0) == 0xE0 {
            if end - pos < 3 {
                return CS_ERR_CORRUPT;
            }
            let b1 = bytes[pos + 1];
            let b2 = bytes[pos + 2];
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
/// Iterative version with an explicit fixed-size frame stack on the caller's stack:
/// hostile deeply-nested payloads cannot overflow the thread stack via recursion.
#[derive(Clone, Copy)]
pub(crate) enum FrameKind {
    Compound,
    List { elem: u8, remaining: u32 },
}

#[derive(Clone, Copy)]
pub(crate) struct Frame {
    pub(crate) kind: FrameKind,
    pub(crate) depth: u32,
}

pub(crate) fn validate_payload(
    wire: &[u8],
    pos: &mut usize,
    root: u8,
    tags: &mut u32,
) -> i32 {
    let wire_len = wire.len();
    // Root (depth 0) plus up to CS_NBT_MAX_DEPTH nested containers.
    let mut stack: [Option<Frame>; 513] = [None; 513];
    let mut sp: usize = 0;
    let mut cur_tag = root;
    let mut cur_depth: u32 = 0;
    'outer: loop {
        if cur_depth > CS_NBT_MAX_DEPTH {
            return CS_ERR_CORRUPT;
        }
        *tags = tags.wrapping_add(1);
        let remaining = wire_len.saturating_sub(*pos);
        match cur_tag {
            TAG_BYTE => {
                if remaining < 1 {
                    return CS_ERR_CORRUPT;
                }
                *pos += 1;
            }
            TAG_SHORT => {
                if remaining < 2 {
                    return CS_ERR_CORRUPT;
                }
                *pos += 2;
            }
            TAG_INT | TAG_FLOAT => {
                if remaining < 4 {
                    return CS_ERR_CORRUPT;
                }
                *pos += 4;
            }
            TAG_LONG | TAG_DOUBLE => {
                if remaining < 8 {
                    return CS_ERR_CORRUPT;
                }
                *pos += 8;
            }
            TAG_BYTE_ARRAY => {
                if remaining < 4 {
                    return CS_ERR_CORRUPT;
                }
                // Java DataInput.readInt(): signed length; negative is corrupt.
                let n = read_be_i32(wire, *pos);
                *pos += 4;
                if n < 0 || n as usize > wire_len - *pos {
                    return CS_ERR_CORRUPT;
                }
                *pos += n as usize;
            }
            TAG_STRING => {
                if remaining < 2 {
                    return CS_ERR_CORRUPT;
                }
                let n = read_be_u16(wire, *pos) as usize;
                *pos += 2;
                if n > wire_len - *pos {
                    return CS_ERR_CORRUPT;
                }
                let vrc = validate_mutf8(&wire[*pos..*pos + n]);
                if vrc != CS_OK {
                    return vrc;
                }
                *pos += n;
            }
            TAG_INT_ARRAY => {
                if remaining < 4 {
                    return CS_ERR_CORRUPT;
                }
                let n = read_be_i32(wire, *pos);
                *pos += 4;
                if n < 0 || (n as u64) > ((wire_len - *pos) as u64) / 4 {
                    return CS_ERR_CORRUPT;
                }
                *pos += n as usize * 4;
            }
            TAG_LONG_ARRAY => {
                if remaining < 4 {
                    return CS_ERR_CORRUPT;
                }
                let n = read_be_i32(wire, *pos);
                *pos += 4;
                if n < 0 || (n as u64) > ((wire_len - *pos) as u64) / 8 {
                    return CS_ERR_CORRUPT;
                }
                *pos += n as usize * 8;
            }
            TAG_LIST => {
                if remaining < 5 {
                    return CS_ERR_CORRUPT;
                }
                let elem = wire[*pos];
                // Java signed length; vanilla treats `<= 0` as an empty list.
                let n = read_be_i32(wire, *pos + 1);
                *pos += 5;
                if sp >= stack.len() {
                    return CS_ERR_CORRUPT;
                }
                stack[sp] = Some(Frame {
                    kind: FrameKind::List {
                        elem,
                        remaining: if n <= 0 { 0 } else { n as u32 },
                    },
                    depth: cur_depth,
                });
                sp += 1;
            }
            TAG_COMPOUND => {
                if sp >= stack.len() {
                    return CS_ERR_CORRUPT;
                }
                stack[sp] = Some(Frame {
                    kind: FrameKind::Compound,
                    depth: cur_depth,
                });
                sp += 1;
            }
            _ => return CS_ERR_CORRUPT,
        }
        // Advance to the next tag from the innermost open container.
        loop {
            if sp == 0 {
                return CS_OK;
            }
            let frame = stack[sp - 1].expect("frame slot occupied");
            match frame.kind {
                FrameKind::Compound => {
                    if wire_len - *pos < 1 {
                        return CS_ERR_CORRUPT;
                    }
                    let child = wire[*pos];
                    *pos += 1;
                    if child == TAG_END {
                        stack[sp - 1] = None;
                        sp -= 1;
                        continue;
                    }
                    if wire_len - *pos < 2 {
                        return CS_ERR_CORRUPT;
                    }
                    let klen = read_be_u16(wire, *pos) as usize;
                    *pos += 2;
                    if klen > wire_len - *pos {
                        return CS_ERR_CORRUPT;
                    }
                    let krc = validate_mutf8(&wire[*pos..*pos + klen]);
                    if krc != CS_OK {
                        return krc;
                    }
                    *pos += klen;
                    cur_tag = child;
                    cur_depth = frame.depth.saturating_add(1);
                    continue 'outer;
                }
                FrameKind::List { elem, remaining } => {
                    if remaining == 0 {
                        stack[sp - 1] = None;
                        sp -= 1;
                        continue;
                    }
                    stack[sp - 1] = Some(Frame {
                        kind: FrameKind::List {
                            elem,
                            remaining: remaining - 1,
                        },
                        depth: frame.depth,
                    });
                    cur_tag = elem;
                    cur_depth = frame.depth.saturating_add(1);
                    continue 'outer;
                }
            }
        }
    }
}

pub(crate) struct DecodedMeta {
    pub(crate) need: usize,
    pub(crate) root: u8,
    pub(crate) tags: u32,
}

pub(crate) fn validate_wire(wire: &[u8]) -> Result<DecodedMeta, i32> {
    let wire_len = wire.len();
    // The slab header stores the wire length as u32; anything larger cannot round-trip.
    if wire_len > u32::MAX as usize {
        return Err(CS_ERR_TOO_LARGE);
    }
    if wire_len < 3 {
        return Err(CS_ERR_INVALID_ARG);
    }
    let root = wire[0];
    if root != TAG_COMPOUND {
        return Err(CS_ERR_CORRUPT);
    }
    let name_len = read_be_u16(wire, 1) as usize;
    if name_len > wire_len - 3 {
        return Err(CS_ERR_CORRUPT);
    }
    let nrc = validate_mutf8(&wire[3..3 + name_len]);
    if nrc != CS_OK {
        return Err(nrc);
    }
    let mut pos = 3 + name_len;
    let mut tags: u32 = 0;
    let rc = validate_payload(wire, &mut pos, root, &mut tags);
    if rc != CS_OK {
        return Err(rc);
    }
    if pos != wire_len {
        return Err(CS_ERR_CORRUPT);
    }
    let Some(need) = SLAB_HEADER_BYTES.checked_add(wire_len) else {
        return Err(CS_ERR_TOO_LARGE);
    };
    Ok(DecodedMeta { need, root, tags })
}

