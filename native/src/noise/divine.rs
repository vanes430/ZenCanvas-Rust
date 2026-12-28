#[allow(unused_imports)]
use crate::{CS_OK, CS_ERR_CORRUPT, CS_ERR_INTERNAL,
    CS_ERR_INVALID_ARG, CS_ERR_IO, CS_ERR_NOT_FOUND, CS_ERR_TOO_LARGE};

// ------------------------------------------------------------------ DivineMC worldgen math

#[inline]
pub(crate) fn lcg_next(seed: i64, salt: i64) -> i64 {
    let mul: i64 = 6364136223846793005;
    let inc: i64 = 1442695040888963407;
    let s: i64 = seed.wrapping_mul(seed.wrapping_mul(mul).wrapping_add(inc));
    s.wrapping_add(salt)
}

#[inline]
pub(crate) fn fiddle(r: i64) -> f64 {
    let bits: i64 = (r >> 24) & 1023;
    let d: f64 = bits as f64 / 1024.0;
    (d - 0.5) * 0.9
}

#[inline]
pub(crate) fn floor_div_12(v: i32) -> i32 {
    let q: i32 = v / 12;
    let rem: i32 = v % 12;
    if rem < 0 { q.wrapping_sub(1) } else { q }
}

/// # Safety
/// Caller must ensure `ptr` points to a readable buffer containing at least `index + 1`
/// little-endian `u16` elements (2 bytes each).
#[inline]
unsafe fn load_u16_le(ptr: *const u16, index: u64) -> u16 {
    // SAFETY: Guaranteed by caller's precondition.
    unsafe {
        let p = (ptr as *const u8).add((index as usize) * 2);
        u16::from_le_bytes([*p, *p.add(1)])
    }
}

pub(crate) fn biome_access_sample(seed: i64, x: i32, y: i32, z: i32) -> u32 {
    let vx: i32 = x.wrapping_sub(2);
    let vy: i32 = y.wrapping_sub(2);
    let vz: i32 = z.wrapping_sub(2);
    let qx: i32 = vx >> 2;
    let qy: i32 = vy >> 2;
    let qz: i32 = vz >> 2;
    let fx: f64 = (vx & 3) as f64 / 4.0;
    let fy: f64 = (vy & 3) as f64 / 4.0;
    let fz: f64 = (vz & 3) as f64 / 4.0;

    let mut best_idx: u32 = 0;
    let mut best_dist: f64 = 1.7976931348623157e308;
    let mut i: u32 = 0;
    while i < 8 {
        let bx: bool = (i & 4) != 0;
        let by: bool = (i & 2) != 0;
        let bz: bool = (i & 1) != 0;
        let sx: i64 = if bx { qx.wrapping_add(1) } else { qx } as i64;
        let sy: i64 = if by { qy.wrapping_add(1) } else { qy } as i64;
        let sz: i64 = if bz { qz.wrapping_add(1) } else { qz } as i64;
        let dx: f64 = if bx { fx - 1.0 } else { fx };
        let dy: f64 = if by { fy - 1.0 } else { fy };
        let dz: f64 = if bz { fz - 1.0 } else { fz };

        let mut r: i64 = lcg_next(seed, sx);
        r = lcg_next(r, sy);
        r = lcg_next(r, sz);
        r = lcg_next(r, sx);
        r = lcg_next(r, sy);
        r = lcg_next(r, sz);
        let f0: f64 = fiddle(r);
        r = lcg_next(r, seed);
        let f1: f64 = fiddle(r);
        r = lcg_next(r, seed);
        let f2: f64 = fiddle(r);

        let ex: f64 = dx + f0;
        let ey: f64 = dy + f1;
        let ez: f64 = dz + f2;
        let d: f64 = ez * ez + ey * ey + ex * ex;
        if d < best_dist {
            best_dist = d;
            best_idx = i;
        }
        i += 1;
    }
    best_idx
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_biome_access_sample(seed: i64, x: i32, y: i32, z: i32) -> u32 {
    crate::ffi_guard(0, || cs_wg_biome_access_sample_inner(seed, x, y, z))
}

pub(crate) fn cs_wg_biome_access_sample_inner(seed: i64, x: i32, y: i32, z: i32) -> u32 {
    biome_access_sample(seed, x, y, z)
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_biome_access_batch(
    seed: i64,
    xs: *const i32,
    ys: *const i32,
    zs: *const i32,
    out: *mut u32,
    n: u64,
) -> i32 {
    crate::ffi_guard(CS_ERR_INTERNAL, || cs_wg_biome_access_batch_inner(seed, xs, ys, zs, out, n))
}

pub(crate) fn cs_wg_biome_access_batch_inner(
    seed: i64,
    xs: *const i32,
    ys: *const i32,
    zs: *const i32,
    out: *mut u32,
    n: u64,
) -> i32 {
    if xs.is_null() || ys.is_null() || zs.is_null() || out.is_null() {
        return -1;
    }
    if n == 0 {
        return 0;
    }
    let Some(byte_len) = usize::try_from(n).ok().and_then(|v| v.checked_mul(4)) else {
        return -1;
    };
    if byte_len > isize::MAX as usize {
        return -1;
    }
    // SAFETY: Using byte slices avoids alignment assumptions on caller buffers; caller
    // guarantees each buffer has at least `n * 4` valid bytes.
    let (xb, yb, zb) = unsafe {
        (
            std::slice::from_raw_parts(xs as *const u8, byte_len),
            std::slice::from_raw_parts(ys as *const u8, byte_len),
            std::slice::from_raw_parts(zs as *const u8, byte_len),
        )
    };
    for (i, ((xc, yc), zc)) in xb
        .chunks_exact(4)
        .zip(yb.chunks_exact(4))
        .zip(zb.chunks_exact(4))
        .enumerate()
    {
        let x = i32::from_ne_bytes([xc[0], xc[1], xc[2], xc[3]]);
        let y = i32::from_ne_bytes([yc[0], yc[1], yc[2], yc[3]]);
        let z = i32::from_ne_bytes([zc[0], zc[1], zc[2], zc[3]]);
        let res = biome_access_sample(seed, x, y, z);
        // SAFETY: Caller guarantees `out` has `n * 4` writable bytes; it may be unaligned
        // and uninitialized, so write through the raw pointer.
        unsafe { out.add(i).write_unaligned(res) };
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_aquifer_refresh_dist(
    packed_pos: *const u16,
    res: *mut u32,
    start_x: i32,
    start_y: i32,
    start_z: i32,
    size_x: i32,
    size_z: i32,
    x: i32,
    y: i32,
    z: i32,
    packed_pos_len: u32,
) -> i32 {
    crate::ffi_guard(CS_ERR_INTERNAL, || cs_wg_aquifer_refresh_dist_inner(packed_pos, res, start_x, start_y, start_z, size_x, size_z, x, y, z, packed_pos_len))
}

pub(crate) fn cs_wg_aquifer_refresh_dist_inner(
    packed_pos: *const u16,
    res: *mut u32,
    start_x: i32,
    start_y: i32,
    start_z: i32,
    size_x: i32,
    size_z: i32,
    x: i32,
    y: i32,
    z: i32,
    packed_pos_len: u32,
) -> i32 {
    if packed_pos.is_null() || res.is_null() || size_x <= 0 || size_z <= 0 || packed_pos_len == 0 {
        return -1;
    }
    let gx: i32 = x.wrapping_sub(5) >> 4;
    let gy: i32 = floor_div_12(y.wrapping_add(1)).wrapping_sub(1);
    let gz: i32 = z.wrapping_sub(5) >> 4;

    let mut ps: [u32; 12] = [0; 12];
    let mut index: u32 = 12;
    let mut off_y: i32 = 0;
    while off_y <= 2 {
        let gymul: i32 = gy
            .wrapping_mul(12)
            .wrapping_add(off_y.wrapping_mul(12));
        let mut off_z: i32 = 0;
        while off_z <= 1 {
            let gzmul: i32 = (gz.wrapping_add(off_z)) << 4;
            let idx0: u32 = index.wrapping_sub(1);
            let lx: i64 = gx as i64 - start_x as i64;
            let ly: i64 = gy as i64 + off_y as i64 - start_y as i64;
            let lz: i64 = gz as i64 + off_z as i64 - start_z as i64;
            if lx < 0 || ly < 0 || lz < 0 || lx >= size_x as i64 || lz >= size_z as i64 {
                return -1;
            }
            let pos_idx0: u64 = match (ly as u64)
                .checked_mul(size_z as u64)
                .and_then(|v| v.checked_add(lz as u64))
                .and_then(|v| v.checked_mul(size_x as u64))
                .and_then(|v| v.checked_add(lx as u64))
            {
                Some(v) => v,
                None => return -1,
            };
            let pos_idx1: u64 = match pos_idx0.checked_add(1) {
                Some(v) => v,
                None => return -1,
            };
            if pos_idx1 >= packed_pos_len as u64 {
                return -1;
            }
            // SAFETY: `pos_idx0`/`pos_idx1` are bounds-checked against `packed_pos_len` above.
            let p0: u32 = unsafe { load_u16_le(packed_pos, pos_idx0) } as u32;
            let dx0: i32 = (gx << 4)
                .wrapping_add((p0 >> 8) as i32)
                .wrapping_sub(x);
            let dy0: i32 = gymul
                .wrapping_add(((p0 >> 4) & 15) as i32)
                .wrapping_sub(y);
            let dz0: i32 = gzmul.wrapping_add((p0 & 15) as i32).wrapping_sub(z);
            let d0: u32 = dx0
                .wrapping_mul(dx0)
                .wrapping_add(dy0.wrapping_mul(dy0))
                .wrapping_add(dz0.wrapping_mul(dz0)) as u32;

            let idx1: u32 = index.wrapping_sub(2);
            // SAFETY: Same bounds check as `pos_idx0` above.
            let p1: u32 = unsafe { load_u16_le(packed_pos, pos_idx1) } as u32;
            let dx1: i32 = (gx.wrapping_add(1) << 4)
                .wrapping_add((p1 >> 8) as i32)
                .wrapping_sub(x);
            let dy1: i32 = gymul
                .wrapping_add(((p1 >> 4) & 15) as i32)
                .wrapping_sub(y);
            let dz1: i32 = gzmul.wrapping_add((p1 & 15) as i32).wrapping_sub(z);
            let d1: u32 = dx1
                .wrapping_mul(dx1)
                .wrapping_add(dy1.wrapping_mul(dy1))
                .wrapping_add(dz1.wrapping_mul(dz1)) as u32;

            let slot: usize = 12u32.wrapping_sub(index) as usize;
            ps[slot] = (d0 << 20) | (idx0 << 16) | (pos_idx0 as u32);
            ps[slot + 1] = (d1 << 20) | (idx1 << 16) | (pos_idx1 as u32);
            index = index.wrapping_sub(2);
            off_z += 1;
        }
        off_y += 1;
    }

    let mut a: u32 = ps[0];
    let mut b: u32 = 0xFFFF_FFFF;
    let mut c: u32 = 0xFFFF_FFFF;
    let mut d: u32 = 0xFFFF_FFFF;
    let mut i: usize = 1;
    while i < 12 {
        let v: u32 = ps[i];
        if v <= d {
            let n1: u32 = if a > v { a } else { v };
            a = if a < v { a } else { v };
            let n2: u32 = if b > n1 { b } else { n1 };
            b = if b < n1 { b } else { n1 };
            let n3: u32 = if c > n2 { c } else { n2 };
            c = if c < n2 { c } else { n2 };
            d = if d < n3 { d } else { n3 };
        }
        i += 1;
    }

    // SAFETY: Caller guarantees `res` points to at least 4 writable `u32` elements (16 bytes);
    // it may be unaligned and uninitialized, so write through the raw pointer.
    unsafe {
        res.write_unaligned(a);
        res.add(1).write_unaligned(b);
        res.add(2).write_unaligned(c);
        res.add(3).write_unaligned(d);
    }
    0
}

#[inline]
pub(crate) fn load_u32_native(base: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes([
        base[offset],
        base[offset + 1],
        base[offset + 2],
        base[offset + 3],
    ])
}

#[inline]
pub(crate) fn load_i16_native(base: &[u8], offset: usize) -> i16 {
    i16::from_ne_bytes([base[offset], base[offset + 1]])
}

#[inline]
pub(crate) fn biome_node_dist(
    base: &[u8],
    node_index: u32,
    p: &[i64; 7],
) -> u64 {
    let node_off = (node_index as usize) * 32;
    let mut res: u64 = 0;
    let mut i: usize = 0;
    while i < 7 {
        let maxv: i64 = load_i16_native(base, node_off + 4 + i * 2) as i64;
        let minv: i64 = load_i16_native(base, node_off + 18 + i * 2) as i64;
        let t: i64 = p[i];
        let above: i64 = t - maxv;
        let below: i64 = minv - t;
        let d: i64 = if above > 0 {
            above
        } else if below > 0 {
            below
        } else {
            0
        };
        res += (d * d) as u64;
        i += 1;
    }
    res
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_biome_search_tree_calc_args(
    nodes: *const u8,
    nodes_c: u32,
    tree_depth: u32,
    p0: i16,
    p1: i16,
    p2: i16,
    p3: i16,
    p4: i16,
    p5: i16,
    p6: i16,
) -> u32 {
    crate::ffi_guard(0, || cs_wg_biome_search_tree_calc_args_inner(nodes, nodes_c, tree_depth, p0, p1, p2, p3, p4, p5, p6))
}

pub(crate) fn cs_wg_biome_search_tree_calc_args_inner(
    nodes: *const u8,
    nodes_c: u32,
    tree_depth: u32,
    p0: i16,
    p1: i16,
    p2: i16,
    p3: i16,
    p4: i16,
    p5: i16,
    p6: i16,
) -> u32 {
    if nodes.is_null() || nodes_c <= 1 || tree_depth == 0 {
        return 0;
    }
    let Some(total_bytes) = (nodes_c as usize).checked_mul(32) else {
        return 0;
    };
    if total_bytes > isize::MAX as usize {
        return 0;
    }
    // SAFETY: Caller guarantees `nodes` points to `nodes_c` 32-byte node records.
    let nodes = unsafe { std::slice::from_raw_parts(nodes, total_bytes) };
    let max_depth: usize = if tree_depth > 64 { 64 } else { tree_depth as usize };
    let root_state: u32 = load_u32_native(nodes, 32);
    if (root_state & 0x8000_0000) == 0 {
        return root_state & 0x3FFF_FFFF;
    }

    let p: [i64; 7] = [
        p0 as i64,
        p1 as i64,
        p2 as i64,
        p3 as i64,
        p4 as i64,
        p5 as i64,
        p6 as i64,
    ];

    let mut stack_node: [u32; 64] = [0; 64];
    let mut stack_iter: [u8; 64] = [0; 64];
    let mut top: usize = 1;
    stack_node[0] = 1;
    stack_iter[0] = 0;

    let mut best_node: u32 = 1;
    let mut best_dist: u64 = 0xFFFF_FFFF_FFFF_FFFF;

    while top > 0 {
        let cur_idx: usize = top - 1;
        let cur_node: u32 = stack_node[cur_idx];
        let iter_i: usize = stack_iter[cur_idx] as usize;
        if iter_i >= 7 {
            top -= 1;
            continue;
        }
        let child_slot: u32 = cur_node.wrapping_add(1);
        if child_slot >= nodes_c {
            top -= 1;
            continue;
        }
        let child_node: u32 = load_u32_native(
            nodes,
            (child_slot as usize) * 32 + 4 + iter_i * 4,
        );
        if child_node == 0 || child_node >= nodes_c {
            top -= 1;
            continue;
        }
        stack_iter[cur_idx] = (iter_i + 1) as u8;

        let d: u64 = biome_node_dist(nodes, child_node, &p);
        if d >= best_dist {
            continue;
        }
        let child_state: u32 = load_u32_native(nodes, (child_node as usize) * 32);
        if (child_state & 0x8000_0000) != 0 {
            if top < max_depth {
                stack_node[top] = child_node;
                stack_iter[top] = 0;
                top += 1;
            }
        } else {
            best_dist = d;
            best_node = child_node;
        }
    }
    load_u32_native(nodes, (best_node as usize) * 32) & 0x3FFF_FFFF
}

