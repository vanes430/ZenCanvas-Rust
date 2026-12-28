//! MC 26.1.2 double-precision noise & density-slice tape evaluator and DivineMC
//! worldgen math, implemented in std-only Rust with bit-exact Java parity.
//!
//! Banks and programs are immutable and stored behind opaque u64 handles in global
//! registries. Evaluation uses caller-provided scratch and performs no allocation.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
#[allow(unused_imports)]
use crate::{CS_OK, CS_ERR_CORRUPT, CS_ERR_INTERNAL,
    CS_ERR_INVALID_ARG, CS_ERR_IO, CS_ERR_NOT_FOUND, CS_ERR_TOO_LARGE};

mod divine;
mod math;
mod model;
mod tape;

#[allow(unused_imports)]
pub(crate) use self::{divine::*, math::*, model::*, tape::*};

// ------------------------------------------------------------------ handle registries

fn banks() -> &'static RwLock<HashMap<u64, Arc<Bank>>> {
    static BANKS: OnceLock<RwLock<HashMap<u64, Arc<Bank>>>> = OnceLock::new();
    BANKS.get_or_init(|| RwLock::new(HashMap::new()))
}

fn programs() -> &'static RwLock<HashMap<u64, Arc<Program>>> {
    static PROGRAMS: OnceLock<RwLock<HashMap<u64, Arc<Program>>>> = OnceLock::new();
    PROGRAMS.get_or_init(|| RwLock::new(HashMap::new()))
}

fn next_handle() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn store_bank(bank: Bank) -> u64 {
    let handle = next_handle();
    let mut map = banks().write().unwrap_or_else(|e| e.into_inner());
    map.insert(handle, Arc::new(bank));
    handle
}

fn lookup_bank(handle: u64) -> Option<Arc<Bank>> {
    if handle == 0 {
        return None;
    }
    let map = banks().read().unwrap_or_else(|e| e.into_inner());
    map.get(&handle).cloned()
}

fn destroy_bank(handle: u64) {
    if handle == 0 {
        return;
    }
    let removed = {
        let mut map = banks().write().unwrap_or_else(|e| e.into_inner());
        map.remove(&handle)
    };
    drop(removed);
}

fn store_program(program: Program) -> u64 {
    let handle = next_handle();
    let mut map = programs().write().unwrap_or_else(|e| e.into_inner());
    map.insert(handle, Arc::new(program));
    handle
}

fn lookup_program(handle: u64) -> Option<Arc<Program>> {
    if handle == 0 {
        return None;
    }
    let map = programs().read().unwrap_or_else(|e| e.into_inner());
    map.get(&handle).cloned()
}

fn destroy_program(handle: u64) {
    if handle == 0 {
        return;
    }
    let removed = {
        let mut map = programs().write().unwrap_or_else(|e| e.into_inner());
        map.remove(&handle)
    };
    drop(removed);
}

// ------------------------------------------------------------------ C ABI: noise/tape

#[unsafe(no_mangle)]
pub extern "C" fn cs_noise_abi_version() -> u32 {
    crate::ffi_guard(0, || cs_noise_abi_version_inner())
}

fn cs_noise_abi_version_inner() -> u32 {
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_noise_bank_create(blob: *const u8, blob_len: usize) -> u64 {
    crate::ffi_guard(0, || cs_noise_bank_create_inner(blob, blob_len))
}

fn cs_noise_bank_create_inner(blob: *const u8, blob_len: usize) -> u64 {
    if blob.is_null() || blob_len == 0 || blob_len > isize::MAX as usize {
        return 0;
    }
    let data = unsafe { std::slice::from_raw_parts(blob, blob_len) };
    match parse_bank(data) {
        Some(bank) => store_bank(bank),
        None => 0,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_noise_bank_destroy(bank: u64) {
    crate::ffi_guard((), || cs_noise_bank_destroy_inner(bank))
}

fn cs_noise_bank_destroy_inner(bank: u64) {
    destroy_bank(bank);
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_program_create(blob: *const u8, blob_len: usize) -> u64 {
    crate::ffi_guard(0, || cs_wg_program_create_inner(blob, blob_len))
}

fn cs_wg_program_create_inner(blob: *const u8, blob_len: usize) -> u64 {
    if blob.is_null() || blob_len == 0 || blob_len > isize::MAX as usize {
        return 0;
    }
    let data = unsafe { std::slice::from_raw_parts(blob, blob_len) };
    match parse_program(data) {
        Some(program) => store_program(program),
        None => 0,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_program_destroy(program: u64) {
    crate::ffi_guard((), || cs_wg_program_destroy_inner(program))
}

fn cs_wg_program_destroy_inner(program: u64) {
    destroy_program(program);
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_program_scratch_bytes(program: u64) -> usize {
    crate::ffi_guard(0, || cs_wg_program_scratch_bytes_inner(program))
}

fn cs_wg_program_scratch_bytes_inner(program: u64) -> usize {
    match lookup_program(program) {
        Some(p) => p.scratch_bytes as usize,
        None => 0,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_slice_eval(
    bank: u64,
    program: u64,
    flat_caches: *const f64,
    flat_count: u32,
    flat_size: u32,
    first_noise_x: i32,
    first_noise_z: i32,
    block_x: i32,
    block_z: i32,
    y0: i32,
    dy: i32,
    out: *mut f64,
    n: u32,
    scratch: *mut u8,
    scratch_bytes: usize,
) -> i32 {
    crate::ffi_guard(CS_ERR_INTERNAL, || cs_wg_slice_eval_inner(bank, program, flat_caches, flat_count, flat_size, first_noise_x, first_noise_z, block_x, block_z, y0, dy, out, n, scratch, scratch_bytes))
}

fn cs_wg_slice_eval_inner(
    bank: u64,
    program: u64,
    flat_caches: *const f64,
    flat_count: u32,
    flat_size: u32,
    first_noise_x: i32,
    first_noise_z: i32,
    block_x: i32,
    block_z: i32,
    y0: i32,
    dy: i32,
    out: *mut f64,
    n: u32,
    scratch: *mut u8,
    scratch_bytes: usize,
) -> i32 {
    if bank == 0 || program == 0 {
        return CS_ERR_INVALID_ARG;
    }
    let bank_arc = match lookup_bank(bank) {
        Some(b) => b,
        None => return CS_ERR_INVALID_ARG,
    };
    let prog_arc = match lookup_program(program) {
        Some(p) => p,
        None => return CS_ERR_INVALID_ARG,
    };
    if n == 0 {
        return CS_OK;
    }
    let n_usize = n as usize;
    if out.is_null() || n_usize > isize::MAX as usize / std::mem::size_of::<f64>() {
        return CS_ERR_INVALID_ARG;
    }
    let flat_slice: &[f64] = if flat_count > 0 {
        if flat_caches.is_null() || flat_size == 0 {
            return CS_ERR_INVALID_ARG;
        }
        let Some(total) = (flat_count as usize)
            .checked_mul(flat_size as usize)
            .and_then(|v| v.checked_mul(flat_size as usize))
        else {
            return CS_ERR_TOO_LARGE;
        };
        if total > isize::MAX as usize / std::mem::size_of::<f64>() {
            return CS_ERR_TOO_LARGE;
        }
        // SAFETY: Caller guarantees `flat_caches` is valid and aligned for `total` f64 elements.
        unsafe { std::slice::from_raw_parts(flat_caches, total) }
    } else {
        &[]
    };

    let need_scratch = prog_arc.scratch_bytes as usize;
    if scratch.is_null() || scratch_bytes < need_scratch {
        return CS_ERR_TOO_LARGE;
    }

    let pad = scratch.align_offset(std::mem::align_of::<f64>());
    let count = prog_arc.nodes.len();
    let Some(need) = count.checked_mul(16) else {
        return CS_ERR_TOO_LARGE;
    };
    if pad == usize::MAX || pad > scratch_bytes || scratch_bytes - pad < need {
        return CS_ERR_TOO_LARGE;
    }

    // SAFETY: `aligned_ptr` is 8-byte aligned within `scratch` with at least `count * 16` bytes
    // available, partitioned into three disjoint regions: `regs` (count * 8), `stamp` (count * 4),
    // and `stack` (count * 4). Only `stamp` is zeroed: `eval_tape` reads a `regs`/`stack` slot
    // only after writing it in the same generation (`stamp[iu] == generation`, generation >= 1),
    // and a zeroed stamp can never match a live generation, so stale scratch bytes are never read.
    let (regs, stamp, stack) = unsafe {
        let aligned_ptr = scratch.add(pad);
        std::ptr::write_bytes(aligned_ptr.add(count * 8), 0, count * 4);
        // `regs`/`stack` may hold uninitialized bytes; only `stamp` is initialized
        // (zeroed above), so borrow the former as MaybeUninit slices.
        let regs = std::slice::from_raw_parts_mut(aligned_ptr as *mut std::mem::MaybeUninit<f64>, count);
        let stamp = std::slice::from_raw_parts_mut(aligned_ptr.add(count * 8) as *mut u32, count);
        let stack = std::slice::from_raw_parts_mut(aligned_ptr.add(count * 12) as *mut std::mem::MaybeUninit<u32>, count);
        (regs, stamp, stack)
    };

    let quart_x = block_x >> 2;
    let quart_z = block_z >> 2;
    let mut ctx = EvalCtx {
        bank: &bank_arc,
        flat_caches: flat_slice,
        flat_count,
        flat_size,
        local_x: quart_x as i64 - first_noise_x as i64,
        local_z: quart_z as i64 - first_noise_z as i64,
        block_x,
        block_y: 0,
        block_z,
        generation: 0,
        err: CS_OK,
    };

    for yi in 0..n_usize {
        ctx.block_y = (y0 as u32).wrapping_add((yi as u32).wrapping_mul(dy as u32)) as i32;
        ctx.generation = (yi as u32) + 1;
        ctx.err = CS_OK;
        let v = eval_tape(&prog_arc, &mut ctx, regs, stamp, stack);
        if ctx.err != CS_OK {
            return ctx.err;
        }
        // SAFETY: `out` is valid for `n_usize` f64 writes and may be uninitialized.
        unsafe { out.add(yi).write(v) };
    }
    CS_OK
}

// ------------------------------------------------------------------ C ABI: batches

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_improved_batch(
    bank: u64,
    id: u32,
    x: *const f64,
    y: *const f64,
    z: *const f64,
    y_scale: *const f64,
    y_fudge: *const f64,
    out: *mut f64,
    n: usize,
) -> i32 {
    crate::ffi_guard(CS_ERR_INTERNAL, || cs_wg_improved_batch_inner(bank, id, x, y, z, y_scale, y_fudge, out, n))
}

fn cs_wg_improved_batch_inner(
    bank: u64,
    id: u32,
    x: *const f64,
    y: *const f64,
    z: *const f64,
    y_scale: *const f64,
    y_fudge: *const f64,
    out: *mut f64,
    n: usize,
) -> i32 {
    if bank == 0 {
        return CS_ERR_INVALID_ARG;
    }
    let bank_arc = match lookup_bank(bank) {
        Some(b) => b,
        None => return CS_ERR_INVALID_ARG,
    };
    if id as usize >= bank_arc.improved.len() {
        return CS_ERR_NOT_FOUND;
    }
    if n == 0 {
        return CS_OK;
    }
    if x.is_null()
        || y.is_null()
        || z.is_null()
        || y_scale.is_null()
        || y_fudge.is_null()
        || out.is_null()
        || n > isize::MAX as usize / std::mem::size_of::<f64>()
    {
        return CS_ERR_INVALID_ARG;
    }
    // SAFETY: Caller guarantees each input buffer is valid and aligned for `n` f64 values.
    let (xs, ys, zs, y_scales, y_fudges) = unsafe {
        (
            std::slice::from_raw_parts(x, n),
            std::slice::from_raw_parts(y, n),
            std::slice::from_raw_parts(z, n),
            std::slice::from_raw_parts(y_scale, n),
            std::slice::from_raw_parts(y_fudge, n),
        )
    };
    let imp = &bank_arc.improved[id as usize];
    for i in 0..n {
        let v = improved_noise(imp, xs[i], ys[i], zs[i], y_scales[i], y_fudges[i]);
        // SAFETY: Caller guarantees `out` is valid and aligned for `n` f64 writes; the
        // buffer may be uninitialized, so write through the raw pointer.
        unsafe { out.add(i).write(v) };
    }
    CS_OK
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_perlin_batch(
    bank: u64,
    id: u32,
    x: *const f64,
    y: *const f64,
    z: *const f64,
    out: *mut f64,
    n: usize,
) -> i32 {
    crate::ffi_guard(CS_ERR_INTERNAL, || cs_wg_perlin_batch_inner(bank, id, x, y, z, out, n))
}

fn cs_wg_perlin_batch_inner(
    bank: u64,
    id: u32,
    x: *const f64,
    y: *const f64,
    z: *const f64,
    out: *mut f64,
    n: usize,
) -> i32 {
    if bank == 0 {
        return CS_ERR_INVALID_ARG;
    }
    let bank_arc = match lookup_bank(bank) {
        Some(b) => b,
        None => return CS_ERR_INVALID_ARG,
    };
    if id as usize >= bank_arc.perlin.len() {
        return CS_ERR_NOT_FOUND;
    }
    if n == 0 {
        return CS_OK;
    }
    if x.is_null()
        || y.is_null()
        || z.is_null()
        || out.is_null()
        || n > isize::MAX as usize / std::mem::size_of::<f64>()
    {
        return CS_ERR_INVALID_ARG;
    }
    // SAFETY: Caller guarantees each input buffer is valid and aligned for `n` f64 values.
    let (xs, ys, zs) = unsafe {
        (
            std::slice::from_raw_parts(x, n),
            std::slice::from_raw_parts(y, n),
            std::slice::from_raw_parts(z, n),
        )
    };
    let p = &bank_arc.perlin[id as usize];
    for i in 0..n {
        let v = perlin_get_value(p, xs[i], ys[i], zs[i]);
        // SAFETY: Caller guarantees `out` is valid and aligned for `n` f64 writes; the
        // buffer may be uninitialized, so write through the raw pointer.
        unsafe { out.add(i).write(v) };
    }
    CS_OK
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_normal_batch(
    bank: u64,
    id: u32,
    x: *const f64,
    y: *const f64,
    z: *const f64,
    out: *mut f64,
    n: usize,
) -> i32 {
    crate::ffi_guard(CS_ERR_INTERNAL, || cs_wg_normal_batch_inner(bank, id, x, y, z, out, n))
}

fn cs_wg_normal_batch_inner(
    bank: u64,
    id: u32,
    x: *const f64,
    y: *const f64,
    z: *const f64,
    out: *mut f64,
    n: usize,
) -> i32 {
    if bank == 0 {
        return CS_ERR_INVALID_ARG;
    }
    let bank_arc = match lookup_bank(bank) {
        Some(b) => b,
        None => return CS_ERR_INVALID_ARG,
    };
    if id as usize >= bank_arc.normal.len() {
        return CS_ERR_NOT_FOUND;
    }
    if n == 0 {
        return CS_OK;
    }
    if x.is_null()
        || y.is_null()
        || z.is_null()
        || out.is_null()
        || n > isize::MAX as usize / std::mem::size_of::<f64>()
    {
        return CS_ERR_INVALID_ARG;
    }
    // SAFETY: Caller guarantees each input buffer is valid and aligned for `n` f64 values.
    let (xs, ys, zs) = unsafe {
        (
            std::slice::from_raw_parts(x, n),
            std::slice::from_raw_parts(y, n),
            std::slice::from_raw_parts(z, n),
        )
    };
    let normal = &bank_arc.normal[id as usize];
    for i in 0..n {
        let v = normal_get_value(normal, xs[i], ys[i], zs[i]);
        // SAFETY: Caller guarantees `out` is valid and aligned for `n` f64 writes; the
        // buffer may be uninitialized, so write through the raw pointer.
        unsafe { out.add(i).write(v) };
    }
    CS_OK
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_blended_batch(
    bank: u64,
    id: u32,
    block_x: *const f64,
    block_y: *const f64,
    block_z: *const f64,
    out: *mut f64,
    n: usize,
) -> i32 {
    crate::ffi_guard(CS_ERR_INTERNAL, || cs_wg_blended_batch_inner(bank, id, block_x, block_y, block_z, out, n))
}

fn cs_wg_blended_batch_inner(
    bank: u64,
    id: u32,
    block_x: *const f64,
    block_y: *const f64,
    block_z: *const f64,
    out: *mut f64,
    n: usize,
) -> i32 {
    if bank == 0 {
        return CS_ERR_INVALID_ARG;
    }
    let bank_arc = match lookup_bank(bank) {
        Some(b) => b,
        None => return CS_ERR_INVALID_ARG,
    };
    if id as usize >= bank_arc.blended.len() {
        return CS_ERR_NOT_FOUND;
    }
    if n == 0 {
        return CS_OK;
    }
    if block_x.is_null()
        || block_y.is_null()
        || block_z.is_null()
        || out.is_null()
        || n > isize::MAX as usize / std::mem::size_of::<f64>()
    {
        return CS_ERR_INVALID_ARG;
    }
    // SAFETY: Caller guarantees each input buffer is valid and aligned for `n` f64 values.
    let (xs, ys, zs) = unsafe {
        (
            std::slice::from_raw_parts(block_x, n),
            std::slice::from_raw_parts(block_y, n),
            std::slice::from_raw_parts(block_z, n),
        )
    };
    let b = &bank_arc.blended[id as usize];
    for i in 0..n {
        let v = blended_compute(b, xs[i], ys[i], zs[i]);
        // SAFETY: Caller guarantees `out` is valid and aligned for `n` f64 writes; the
        // buffer may be uninitialized, so write through the raw pointer.
        unsafe { out.add(i).write(v) };
    }
    CS_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_bank_blob() -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&BANK_MAGIC.to_le_bytes());
        b.extend_from_slice(&BANK_VERSION.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes()); // improved
        b.extend_from_slice(&0u32.to_le_bytes()); // perlin
        b.extend_from_slice(&0u32.to_le_bytes()); // normal
        b.extend_from_slice(&0u32.to_le_bytes()); // blended
        b
    }

    #[test]
    fn slice_eval_with_unaligned_scratch_and_flat_cache() {
        let bank_blob = empty_bank_blob();
        let bank = cs_noise_bank_create(bank_blob.as_ptr(), bank_blob.len());
        assert_ne!(bank, 0);

        // Program:
        // node 0: CONST 2.5
        // node 1: FLAT_CACHE idx=0
        // node 2: Y_CLAMPED_GRADIENT fromY=0, toY=10, fromVal=0.0, toVal=10.0
        // node 3: ADD(node 1, node 2)
        // node 4: MUL(node 0, node 3)
        let mut prog_blob = Vec::new();
        prog_blob.extend_from_slice(&PROGRAM_MAGIC.to_le_bytes());
        prog_blob.extend_from_slice(&PROGRAM_VERSION.to_le_bytes());
        prog_blob.extend_from_slice(&5u32.to_le_bytes()); // node_count
        prog_blob.extend_from_slice(&4u32.to_le_bytes()); // output
        // node 0
        prog_blob.push(OP_CONST);
        prog_blob.extend_from_slice(&2.5f64.to_le_bytes());
        // node 1
        prog_blob.push(OP_FLAT_CACHE);
        prog_blob.extend_from_slice(&0u32.to_le_bytes());
        // node 2
        prog_blob.push(OP_Y_CLAMPED_GRADIENT);
        prog_blob.extend_from_slice(&0i32.to_le_bytes());
        prog_blob.extend_from_slice(&10i32.to_le_bytes());
        prog_blob.extend_from_slice(&0.0f64.to_le_bytes());
        prog_blob.extend_from_slice(&10.0f64.to_le_bytes());
        // node 3
        prog_blob.push(OP_ADD);
        prog_blob.extend_from_slice(&1u32.to_le_bytes());
        prog_blob.extend_from_slice(&2u32.to_le_bytes());
        // node 4
        prog_blob.push(OP_MUL);
        prog_blob.extend_from_slice(&0u32.to_le_bytes());
        prog_blob.extend_from_slice(&3u32.to_le_bytes());

        let prog = cs_wg_program_create(prog_blob.as_ptr(), prog_blob.len());
        assert_ne!(prog, 0);

        let scratch_len = cs_wg_program_scratch_bytes(prog);
        assert!(scratch_len >= 5 * 16 + 8);
        // Deliberately pass a 1-byte-unaligned, uninitialized scratch pointer to exercise
        // alignment padding; output is uninitialized as well.
        let mut scratch_backing: Vec<u8> = Vec::with_capacity(scratch_len + 1);
        let flat_caches = [1.0f64, 3.0, 5.0, 7.0]; // 2x2 flat cache
        let mut out = [std::mem::MaybeUninit::<f64>::uninit(); 3];

        // block_x=4 -> quart_x=1, block_z=4 -> quart_z=1, first_noise=0 -> idx = 1*2 + 1 = 3 -> 7.0
        let rc = cs_wg_slice_eval(
            bank,
            prog,
            flat_caches.as_ptr(),
            1,
            2,
            0,
            0,
            4,
            4,
            0,
            5,
            out.as_mut_ptr().cast::<f64>(),
            3,
            scratch_backing.as_mut_ptr().wrapping_add(1),
            scratch_len,
        );
        assert_eq!(rc, CS_OK);
        // SAFETY: slice_eval wrote all 3 outputs.
        let out = out.map(|v| unsafe { v.assume_init() });
        // y=0 -> 2.5 * (7 + 0) = 17.5; y=5 -> 2.5 * (7 + 5) = 30.0; y=10 -> 2.5 * (7 + 10) = 42.5
        assert_eq!(out, [17.5, 30.0, 42.5]);

        cs_wg_program_destroy(prog);
        cs_noise_bank_destroy(bank);
    }

    #[test]
    fn aquifer_refresh_dist_bounds_checked() {
        let packed = [0u16; 12];
        let mut res = [0u32; 4];
        // Grid origin far from the sample cell: local coords go negative -> -1, no OOB read.
        let rc = cs_wg_aquifer_refresh_dist(
            packed.as_ptr(), res.as_mut_ptr(), 10, 0, 0, 2, 2, 0, 0, 0, packed.len() as u32,
        );
        assert_eq!(rc, -1);
        // Origin matching the first cell (gx=gy=gz=-1 for x=y=z=0): in bounds -> 0.
        let rc = cs_wg_aquifer_refresh_dist(
            packed.as_ptr(), res.as_mut_ptr(), -1, -1, -1, 2, 2, 0, 0, 0, packed.len() as u32,
        );
        assert_eq!(rc, 0);
        // Buffer too short for the far corner cell -> -1.
        let rc = cs_wg_aquifer_refresh_dist(
            packed.as_ptr(), res.as_mut_ptr(), -1, -1, -1, 2, 2, 0, 0, 0, 4,
        );
        assert_eq!(rc, -1);
    }

    #[test]
    fn biome_access_batch_matches_single() {
        let seed = 0x1234_5678_9ABC_DEF0i64;
        let xs = [0i32, -5, 17, 1024];
        let ys = [64i32, -32, 128, 0];
        let zs = [0i32, 99, -400, 77];
        let mut out = [std::mem::MaybeUninit::<u32>::uninit(); 4];
        let rc = cs_wg_biome_access_batch(
            seed,
            xs.as_ptr(),
            ys.as_ptr(),
            zs.as_ptr(),
            out.as_mut_ptr().cast::<u32>(),
            4,
        );
        assert_eq!(rc, 0);
        // SAFETY: the batch wrote all 4 outputs.
        let out = out.map(|v| unsafe { v.assume_init() });
        for i in 0..4 {
            assert_eq!(out[i], cs_wg_biome_access_sample(seed, xs[i], ys[i], zs[i]));
        }
    }

    #[test]
    fn biome_search_tree_picks_closer_leaf() {
        // 5 records of 32 bytes:
        // 0: unused
        // 1: root (branch, bit 31 set)
        // 2: root children list -> [3, 4, 0, ...]
        // 3: leaf with biome_id=10, bounds [0..10] on all 7 axes
        // 4: leaf with biome_id=20, bounds [100..110] on all 7 axes
        let mut nodes = vec![0u8; 5 * 32];
        // node 1: branch
        nodes[32..36].copy_from_slice(&0x8000_0000u32.to_ne_bytes());
        // node 2: child pointers at offset 4 and 8
        nodes[64 + 4..64 + 8].copy_from_slice(&3u32.to_ne_bytes());
        nodes[64 + 8..64 + 12].copy_from_slice(&4u32.to_ne_bytes());
        // node 3: leaf id 10, max=10, min=0
        nodes[96..100].copy_from_slice(&10u32.to_ne_bytes());
        for i in 0..7 {
            nodes[96 + 4 + i * 2..96 + 6 + i * 2].copy_from_slice(&10i16.to_ne_bytes());
            nodes[96 + 18 + i * 2..96 + 20 + i * 2].copy_from_slice(&0i16.to_ne_bytes());
        }
        // node 4: leaf id 20, max=110, min=100
        nodes[128..132].copy_from_slice(&20u32.to_ne_bytes());
        for i in 0..7 {
            nodes[128 + 4 + i * 2..128 + 6 + i * 2].copy_from_slice(&110i16.to_ne_bytes());
            nodes[128 + 18 + i * 2..128 + 20 + i * 2].copy_from_slice(&100i16.to_ne_bytes());
        }

        assert_eq!(
            cs_wg_biome_search_tree_calc_args(nodes.as_ptr(), 5, 4, 5, 5, 5, 5, 5, 5, 5),
            10
        );
        assert_eq!(
            cs_wg_biome_search_tree_calc_args(nodes.as_ptr(), 5, 4, 105, 105, 105, 105, 105, 105, 105),
            20
        );
    }
}
