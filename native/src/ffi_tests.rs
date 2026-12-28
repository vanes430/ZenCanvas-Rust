//! Hostile-input tests at the `extern "C"` boundary: null/huge lengths, stale
//! handles, double-close, and trap-state isolation between calls.

use crate::noise::*;
use crate::nbt::*;
use crate::region::*;
use crate::{canvas_last_trap_code, canvas_last_trap_msg_copy, CS_ERR_INVALID_ARG, CS_OK};
use std::ffi::CString;

#[test]
fn null_and_zero_hostile_inputs() {
    // Region: null out_len is rejected before anything is dereferenced.
    assert_eq!(
        cs_region_get(0, 0, 0, std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()),
        CS_ERR_INVALID_ARG
    );
    assert_eq!(cs_region_close(0), CS_ERR_INVALID_ARG);
    assert_eq!(cs_region_flush(0), CS_ERR_INVALID_ARG);
    assert_eq!(cs_region_put(0, 0, 0, std::ptr::null(), 0), CS_ERR_INVALID_ARG);
    assert_eq!(cs_region_file_exists(std::ptr::null()), 0);

    // Noise: null/zero handles and blobs.
    assert_eq!(cs_noise_bank_create(std::ptr::null(), 0), 0);
    assert_eq!(cs_noise_bank_create(std::ptr::null(), 16), 0);
    assert_eq!(cs_wg_program_create(std::ptr::null(), 0), 0);
    assert_eq!(cs_wg_program_scratch_bytes(0), 0);
    cs_noise_bank_destroy(0);
    cs_wg_program_destroy(0);
    assert_eq!(
        cs_wg_slice_eval(0, 0, std::ptr::null(), 0, 0, 0, 0, 0, 0, 0, 0, std::ptr::null_mut(), 0, std::ptr::null_mut(), 0),
        CS_ERR_INVALID_ARG
    );

    // NBT: null wire / zero length.
    assert_eq!(
        cs_nbt_decode(std::ptr::null(), 0, 0, std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()),
        CS_ERR_INVALID_ARG
    );
    assert_eq!(
        cs_nbt_encode(std::ptr::null(), 0, std::ptr::null_mut(), 0, std::ptr::null_mut()),
        CS_ERR_INVALID_ARG
    );

    // Trap-message copy: null sink / zero capacity writes nothing.
    assert_eq!(canvas_last_trap_msg_copy(std::ptr::null_mut(), 0), 0);
    assert_eq!(canvas_last_trap_msg_copy(std::ptr::null_mut(), 64), 0);
}

#[test]
fn huge_lengths_rejected_without_touching_buffers() {
    let byte = [7u8; 8];
    // Lengths above isize::MAX must be rejected before any dereference.
    assert_eq!(cs_noise_bank_create(byte.as_ptr(), usize::MAX), 0);
    assert_eq!(cs_wg_program_create(byte.as_ptr(), usize::MAX), 0);
    assert_eq!(
        cs_nbt_decode(byte.as_ptr(), usize::MAX, 0, std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()),
        CS_ERR_INVALID_ARG
    );
    assert_eq!(
        cs_nbt_encode(byte.as_ptr(), usize::MAX, std::ptr::null_mut(), 0, std::ptr::null_mut()),
        CS_ERR_INVALID_ARG
    );
    // Region put with a huge length (handle 0 fails lookup first; still no deref).
    assert_eq!(cs_region_put(123, 0, 0, byte.as_ptr(), usize::MAX), CS_ERR_INVALID_ARG);
}

#[test]
fn stale_handle_and_double_close() {
    let dir = std::env::temp_dir().join(format!("cs_ffi_stale_test_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("r.0.0.b_linear");
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(format!("{}.swp", path.display()));
    let c_path = CString::new(path.to_str().unwrap()).unwrap();
    let c_dir = CString::new(dir.to_str().unwrap()).unwrap();
    let h = cs_region_open_linear(c_path.as_ptr(), c_dir.as_ptr(), 0, 3);
    assert_ne!(h, 0);
    assert_eq!(cs_region_close(h), CS_OK);
    // Double-close and any use of the stale handle fail cleanly.
    assert_eq!(cs_region_close(h), CS_ERR_INVALID_ARG);
    assert_eq!(cs_region_flush(h), CS_ERR_INVALID_ARG);
    let rec = [0u8, 0, 0, 1, 3, 42];
    assert_eq!(cs_region_put(h, 0, 0, rec.as_ptr(), rec.len()), CS_ERR_INVALID_ARG);
    let mut out_len = 0usize;
    assert_eq!(
        cs_region_get(h, 0, 0, std::ptr::null_mut(), 0, &mut out_len, std::ptr::null_mut(), std::ptr::null_mut()),
        CS_ERR_INVALID_ARG
    );
    assert_eq!(cs_region_clear(h, 0, 0), CS_ERR_INVALID_ARG);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn trap_state_isolated_between_calls() {
    crate::note_trap(7, "synthetic trap");
    assert_eq!(canvas_last_trap_code(), 7);
    let mut buf = [0u8; 64];
    let n = canvas_last_trap_msg_copy(buf.as_mut_ptr(), buf.len());
    assert_eq!(&buf[..n], b"synthetic trap");
    // The next guarded export clears the trap record on entry.
    assert_eq!(cs_region_abi_version(), 2);
    assert_eq!(canvas_last_trap_code(), 0);
    let n = canvas_last_trap_msg_copy(buf.as_mut_ptr(), buf.len());
    assert_eq!(n, 0);
}

#[test]
fn slice_eval_rejects_null_output_with_valid_handles() {
    // Minimal bank (all counts zero) + one-node CONST program.
    let mut bank_blob = Vec::new();
    bank_blob.extend_from_slice(&0x424E_5343u32.to_le_bytes());
    bank_blob.extend_from_slice(&1u32.to_le_bytes());
    for _ in 0..4 {
        bank_blob.extend_from_slice(&0u32.to_le_bytes());
    }
    let bank = cs_noise_bank_create(bank_blob.as_ptr(), bank_blob.len());
    assert_ne!(bank, 0);
    let mut prog_blob = Vec::new();
    prog_blob.extend_from_slice(&0x4757_5343u32.to_le_bytes());
    prog_blob.extend_from_slice(&1u32.to_le_bytes());
    prog_blob.extend_from_slice(&1u32.to_le_bytes());
    prog_blob.extend_from_slice(&0u32.to_le_bytes());
    prog_blob.push(1); // OP_CONST
    prog_blob.extend_from_slice(&3.5f64.to_le_bytes());
    let prog = cs_wg_program_create(prog_blob.as_ptr(), prog_blob.len());
    assert_ne!(prog, 0);
    let scratch_len = cs_wg_program_scratch_bytes(prog);
    let mut scratch = vec![0u8; scratch_len];
    assert_eq!(
        cs_wg_slice_eval(bank, prog, std::ptr::null(), 0, 0, 0, 0, 0, 0, 0, 0, std::ptr::null_mut(), 1, scratch.as_mut_ptr(), scratch_len),
        CS_ERR_INVALID_ARG
    );
    cs_wg_program_destroy(prog);
    cs_noise_bank_destroy(bank);
}
