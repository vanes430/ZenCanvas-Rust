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

#[cfg(feature = "experimental-worldgen")]
mod divine;
mod math;
mod model;
mod tape;

#[allow(unused_imports)]
#[cfg(feature = "experimental-worldgen")]
pub(crate) use self::divine::*;
pub(crate) use self::{math::*, model::*, tape::*};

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
    // v2: cs_wg_aquifer_refresh_dist gained the packed_pos_len parameter (AUD-01/AUD-11).
    2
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
#[cfg(feature = "experimental-worldgen")]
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

#[cfg(feature = "experimental-worldgen")]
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
#[cfg(feature = "experimental-worldgen")]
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

#[cfg(feature = "experimental-worldgen")]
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
#[cfg(feature = "experimental-worldgen")]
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

#[cfg(feature = "experimental-worldgen")]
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
#[cfg(feature = "experimental-worldgen")]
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

#[cfg(feature = "experimental-worldgen")]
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
mod tests;
