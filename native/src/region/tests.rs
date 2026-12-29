
    use super::*;
    use std::ffi::CString;

    #[test]
    fn region_put_get_flush_reopen_clear_lifecycle() {
        assert_eq!(cs_region_abi_version(), 2);
        let dir = std::env::temp_dir().join(format!("cs_region_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("r.0.0.b_linear");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}.swp", path.display()));

        let c_path = CString::new(path.to_str().unwrap()).unwrap();
        let c_dir = CString::new(dir.to_str().unwrap()).unwrap();

        assert_eq!(cs_region_file_exists(c_path.as_ptr()), 0);
        let h = cs_region_open_linear(c_path.as_ptr(), c_dir.as_ptr(), 0, 3);
        assert_ne!(h, 0);
        assert_eq!(cs_region_file_exists(c_path.as_ptr()), 1);
        assert_eq!(cs_region_has(h, 2, 3), 0);

        // 5-byte prefix (4-byte len + 1-byte version=3) + payload
        let payload = b"hello b_linear chunk payload!";
        let mut record = vec![0u8; 5 + payload.len()];
        record[4] = 3;
        record[5..].copy_from_slice(payload);

        assert_eq!(cs_region_put(h, 2, 3, record.as_ptr(), record.len()), CS_OK);
        assert_eq!(cs_region_has(h, 2, 3), 1);
        assert_eq!(cs_region_exists(h, 2, 3), 1);

        // Size query from swap journal
        let mut out_len = 0usize;
        let mut out_ver = 0u8;
        let mut out_ext = -1i32;
        assert_eq!(
            cs_region_get(h, 2, 3, std::ptr::null_mut(), 0, &mut out_len, &mut out_ver, &mut out_ext),
            CS_ERR_TOO_LARGE
        );
        assert_eq!(out_len, payload.len());
        assert_eq!(out_ver, 3);
        assert_eq!(out_ext, 0);

        // Read from swap journal into an uninitialized buffer
        let mut uninit: Vec<u8> = Vec::with_capacity(out_len);
        assert_eq!(
            cs_region_get(h, 2, 3, uninit.as_mut_ptr(), uninit.capacity(), &mut out_len, &mut out_ver, &mut out_ext),
            CS_OK
        );
        // SAFETY: get wrote `out_len` bytes.
        unsafe { uninit.set_len(out_len) };
        assert_eq!(&uninit, payload);

        // Flush to Zstd-compressed bucket, then read back from master file into an uninitialized buffer
        assert_eq!(cs_region_flush(h), CS_OK);
        let mut uninit: Vec<u8> = Vec::with_capacity(out_len);
        assert_eq!(
            cs_region_get(h, 2, 3, uninit.as_mut_ptr(), uninit.capacity(), &mut out_len, &mut out_ver, &mut out_ext),
            CS_OK
        );
        // SAFETY: get wrote `out_len` bytes.
        unsafe { uninit.set_len(out_len) };
        assert_eq!(&uninit, payload);
        let mut buf = vec![0u8; out_len];

        // Close and verify stale handle fails
        assert_eq!(cs_region_close(h), CS_OK);
        assert_eq!(cs_region_close(h), CS_ERR_INVALID_ARG);
        assert_eq!(cs_region_has(h, 2, 3), 0);

        // Reopen and verify persistence + clear
        let h2 = cs_region_open_linear(c_path.as_ptr(), c_dir.as_ptr(), 0, 3);
        assert_ne!(h2, 0);
        assert_eq!(cs_region_has(h2, 2, 3), 1);
        buf.fill(0);
        assert_eq!(
            cs_region_get(h2, 2, 3, buf.as_mut_ptr(), buf.len(), &mut out_len, &mut out_ver, &mut out_ext),
            CS_OK
        );
        assert_eq!(&buf, payload);

        assert_eq!(cs_region_clear(h2, 2, 3), CS_OK);
        assert_eq!(cs_region_has(h2, 2, 3), 0);
        assert_eq!(cs_region_close(h2), CS_OK);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inconsistent_bucket_lengths_report_corrupt() {
        let dir = std::env::temp_dir().join(format!("cs_region_corrupt_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("r.0.0.b_linear");
        let _ = std::fs::remove_file(format!("{}.swp", path.display()));

        // Bucket 0 header: offset=0, comp_len=0, raw_len=4096 (only 0/0 denotes an empty bucket)
        let mut hdr = [0u8; LINEAR_HEADER_BYTES as usize];
        put_le32(&mut hdr, 0, LINEAR_MAGIC);
        put_le32(&mut hdr, 4, LINEAR_VERSION);
        put_le32(&mut hdr, 16 + 12, 4096);
        std::fs::write(&path, hdr).unwrap();

        let c_path = CString::new(path.to_str().unwrap()).unwrap();
        let c_dir = CString::new(dir.to_str().unwrap()).unwrap();
        let h = cs_region_open_linear(c_path.as_ptr(), c_dir.as_ptr(), 0, 3);
        assert_ne!(h, 0);

        let mut out_len = 0usize;
        let mut buf = [0u8; 16];
        assert_eq!(
            cs_region_get(h, 0, 0, buf.as_mut_ptr(), buf.len(), &mut out_len, std::ptr::null_mut(), std::ptr::null_mut()),
            CS_ERR_CORRUPT
        );
        assert_eq!(cs_region_clear(h, 0, 0), CS_ERR_CORRUPT);
        assert_eq!(cs_region_has(h, 0, 0), 0);

        // An untouched, consistently empty bucket is still reported as absent.
        assert_eq!(
            cs_region_get(h, 0, 31, buf.as_mut_ptr(), buf.len(), &mut out_len, std::ptr::null_mut(), std::ptr::null_mut()),
            CS_ERR_NOT_FOUND
        );
        assert_eq!(cs_region_clear(h, 0, 31), CS_OK);

        let _ = cs_region_close(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn region_config_parse_clamped() {
        assert_eq!(parse_clamped_i64(None, 1, -5, 9), 1);
        assert_eq!(parse_clamped_i64(Some("3".into()), 1, -5, 9), 3);
        assert_eq!(parse_clamped_i64(Some("99".into()), 1, -5, 9), 9);
        assert_eq!(parse_clamped_i64(Some("-99".into()), 1, -5, 9), -5);
        assert_eq!(parse_clamped_i64(Some("garbage".into()), 18, 15, 20), 18);
        assert_eq!(parse_clamped_i64(Some(" 17 ".into()), 18, 15, 20), 17);
        assert_eq!(parse_clamped_i64(Some("99999999".into()), 2_097_152, 0, 16_777_216), 16_777_216);
        assert_eq!(parse_clamped_i64(Some("-1".into()), 2_097_152, 0, 16_777_216), 0);
        // Defaults (no env override in test process): balanced profile.
        assert_eq!(zstd_level(), -1);
        assert_eq!(zstd_window_log(), 17);
        assert_eq!(region_cache_bytes(), 1_048_576);
        assert_eq!(swp_flush_bytes(), 4_194_304);
    }

    #[test]
    fn rollback_flush_restores_saved_header_before_truncate() {
        let dir = std::env::temp_dir().join(format!("cs_region_rollback_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("r.0.0.b_linear");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}.swp", path.display()));
        let c_path = CString::new(path.to_str().unwrap()).unwrap();
        let c_dir = CString::new(dir.to_str().unwrap()).unwrap();
        let h = cs_region_open_linear(c_path.as_ptr(), c_dir.as_ptr(), 0, 3);
        assert_ne!(h, 0);
        let payload = b"rollback-header-payload";
        let mut record = vec![0u8; 5 + payload.len()];
        record[4] = 3;
        record[5..].copy_from_slice(payload);
        assert_eq!(cs_region_put(h, 0, 0, record.as_ptr(), record.len()), CS_OK);
        assert_eq!(cs_region_flush(h), CS_OK);
        assert_eq!(cs_region_close(h), CS_OK);

        let mut r = open_linear_impl(path.to_str().unwrap().to_string(), dir.to_str().unwrap().to_string(), false, 3).unwrap();
        let saved_offsets = r.offsets;
        let saved_comp = r.comp_lens;
        let saved_raw = r.raw_lens;
        let saved_size = r.file_size;
        assert!(saved_size > LINEAR_HEADER_BYTES);
        // Simulate a failed flush: garbage header written at 0 and junk appended at EOF.
        {
            let file = r.file.as_ref().unwrap();
            pwrite_slice(file, &[0xEEu8; 512], 0).unwrap();
            pwrite_slice(file, b"appended-junk", saved_size).unwrap();
            r.file_size = saved_size + 13;
            r.offsets[0] = 999_999;
        }
        rollback_flush(&mut r, saved_offsets, saved_comp, saved_raw, saved_size, true);
        assert_eq!(r.file_size, saved_size);
        assert_eq!(r.offsets, saved_offsets);
        // On-disk header must again encode the saved (pre-flush) bucket table.
        let mut hdr = [0u8; 512];
        let file = r.file.as_ref().unwrap();
        assert_eq!(pread_slice(file, &mut hdr, 0).unwrap(), 512);
        assert_eq!(le32(&hdr, 0), LINEAR_MAGIC);
        assert_eq!(le64(&hdr, 16), saved_offsets[0]);
        assert_eq!(le32(&hdr, 16 + 8), saved_comp[0]);
        assert_eq!(le32(&hdr, 16 + 12), saved_raw[0]);
        assert_eq!(file_size(file), Some(saved_size));
        drop(r);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn put_auto_flushes_past_swp_threshold() {
        let dir = std::env::temp_dir().join(format!("cs_region_autoflush_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("r.0.0.b_linear");
        let swap = format!("{}.swp", path.display());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&swap);
        let c_path = CString::new(path.to_str().unwrap()).unwrap();
        let c_dir = CString::new(dir.to_str().unwrap()).unwrap();
        let h = cs_region_open_linear(c_path.as_ptr(), c_dir.as_ptr(), 0, 3);
        assert_ne!(h, 0);

        let make_record = |byte: u8, payload_len: usize| {
            let mut rec = vec![byte; payload_len + 5];
            rec[4] = 3;
            rec
        };
        let r1 = make_record(0xA1, 3 * 1024 * 1024);
        assert_eq!(cs_region_put(h, 0, 0, r1.as_ptr(), r1.len()), CS_OK);
        assert!(std::fs::metadata(&swap).unwrap().len() > 0);
        let r2 = make_record(0xB2, 3 * 1024 * 1024);
        assert_eq!(cs_region_put(h, 1, 0, r2.as_ptr(), r2.len()), CS_OK);
        // Second put crosses the 4 MiB default threshold: journal must have been flushed.
        assert_eq!(std::fs::metadata(&swap).unwrap().len(), 0);
        let mut out_len = 0usize;
        let mut out_ver = 0u8;
        let mut out_ext = 0i32;
        assert_eq!(
            cs_region_get(h, 1, 0, std::ptr::null_mut(), 0, &mut out_len, &mut out_ver, &mut out_ext),
            CS_ERR_TOO_LARGE
        );
        let mut buf = vec![0u8; out_len];
        assert_eq!(
            cs_region_get(h, 1, 0, buf.as_mut_ptr(), buf.len(), &mut out_len, &mut out_ver, &mut out_ext),
            CS_OK
        );
        assert!(buf.iter().all(|&b| b == 0xB2));
        assert_eq!(cs_region_close(h), CS_OK);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fsync_parent_dir_succeeds_for_temp_file() {
        let dir = std::env::temp_dir().join(format!("cs_region_dirsync_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("r.9.9.b_linear");
        std::fs::write(&path, b"x").unwrap();
        assert!(fsync_parent_dir(path.to_str().unwrap()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn test_record(payload: &[u8]) -> Vec<u8> {
        let mut rec = vec![0u8; 5 + payload.len()];
        rec[4] = 3;
        rec[5..].copy_from_slice(payload);
        rec
    }

    fn pseudo_random(len: usize, mut state: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            // xorshift64*: deterministic, effectively incompressible filler.
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let v = state.wrapping_mul(0x2545F4914F6CDD1D);
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.truncate(len);
        out
    }

    fn open_test_region(path: &std::path::Path, dir: &std::path::Path) -> u64 {
        let c_path = CString::new(path.to_str().unwrap()).unwrap();
        let c_dir = CString::new(dir.to_str().unwrap()).unwrap();
        let h = cs_region_open_linear(c_path.as_ptr(), c_dir.as_ptr(), 0, 3);
        assert_ne!(h, 0);
        h
    }

    fn read_payload(h: u64, x: i32, z: i32) -> Option<Vec<u8>> {
        let mut out_len = 0usize;
        let mut out_ver = 0u8;
        let mut out_ext = 0i32;
        let rc = cs_region_get(h, x, z, std::ptr::null_mut(), 0, &mut out_len, &mut out_ver, &mut out_ext);
        if rc != CS_ERR_TOO_LARGE {
            return None;
        }
        let mut buf = vec![0u8; out_len];
        let rc = cs_region_get(h, x, z, buf.as_mut_ptr(), buf.len(), &mut out_len, &mut out_ver, &mut out_ext);
        if rc != CS_OK {
            return None;
        }
        Some(buf)
    }

    #[test]
    fn crash_recovery_from_partial_swp_snapshot() {
        // Flush A+B, journal A', snapshot master+.swp as a crashed copy, reopen the
        // copy and verify updated A and untouched B both survive without a prior flush.
        let dir = std::env::temp_dir().join(format!("cs_region_crash_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("r.1.0.b_linear");
        let swap = format!("{}.swp", path.display());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&swap);
        let h = open_test_region(&path, &dir);
        let a1 = pseudo_random(1024, 11);
        let b = pseudo_random(1024, 12);
        let a2 = pseudo_random(1536, 13);
        assert_eq!(cs_region_put(h, 0, 0, test_record(&a1).as_ptr(), test_record(&a1).len()), CS_OK);
        assert_eq!(cs_region_put(h, 1, 0, test_record(&b).as_ptr(), test_record(&b).len()), CS_OK);
        assert_eq!(cs_region_flush(h), CS_OK);
        assert_eq!(std::fs::metadata(&swap).unwrap().len(), 0);
        let rec2 = test_record(&a2);
        assert_eq!(cs_region_put(h, 0, 0, rec2.as_ptr(), rec2.len()), CS_OK);

        let crash_path = dir.join("r.2.0.b_linear");
        let crash_swap = format!("{}.swp", crash_path.display());
        std::fs::copy(&path, &crash_path).unwrap();
        std::fs::copy(&swap, &crash_swap).unwrap();
        assert_eq!(cs_region_close(h), CS_OK);

        let h2 = open_test_region(&crash_path, &dir);
        // Close without reading first: recovery flush must preserve journal slots.
        assert_eq!(cs_region_close(h2), CS_OK);
        let h3 = open_test_region(&crash_path, &dir);
        assert_eq!(read_payload(h3, 0, 0).as_deref(), Some(a2.as_slice()));
        assert_eq!(read_payload(h3, 1, 0).as_deref(), Some(b.as_slice()));
        assert_eq!(cs_region_close(h3), CS_OK);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tombstone_and_all_in_swap_recovery() {
        let dir = std::env::temp_dir().join(format!("cs_region_tombstone_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("r.3.0.b_linear");
        let swap = format!("{}.swp", path.display());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&swap);
        let h = open_test_region(&path, &dir);
        let payload = pseudo_random(512, 21);
        let rec = test_record(&payload);
        assert_eq!(cs_region_put(h, 5, 5, rec.as_ptr(), rec.len()), CS_OK);
        assert_eq!(cs_region_flush(h), CS_OK);
        assert_eq!(cs_region_clear(h, 5, 5), CS_OK);
        assert_eq!(cs_region_has(h, 5, 5), 0);
        assert_eq!(cs_region_close(h), CS_OK);

        // Tombstone in the journal survives reopen.
        let h2 = open_test_region(&path, &dir);
        assert_eq!(cs_region_has(h2, 5, 5), 0);
        assert_eq!(read_payload(h2, 5, 5), None);
        assert_eq!(cs_region_close(h2), CS_OK);

        // All 64 slots of bucket 0 journaled, master blob corrupted, recovery still works
        // because a fully-superseded bucket never needs its master bytes.
        let h3 = open_test_region(&path, &dir);
        let mut expected: Vec<Vec<u8>> = Vec::new();
        for idx in 0..64 {
            let p = pseudo_random(256 + idx, 1000 + idx as u64);
            let rec = test_record(&p);
            assert_eq!(cs_region_put(h3, idx as i32 & 31, (idx >> 5) as i32, rec.as_ptr(), rec.len()), CS_OK);
            expected.push(p);
        }
        assert_eq!(cs_region_flush(h3), CS_OK);
        for idx in 0..64 {
            let p = pseudo_random(300 + idx, 2000 + idx as u64);
            let rec = test_record(&p);
            assert_eq!(cs_region_put(h3, idx as i32 & 31, (idx >> 5) as i32, rec.as_ptr(), rec.len()), CS_OK);
            expected[idx] = p;
        }
        let crash_path = dir.join("r.4.0.b_linear");
        let crash_swap = format!("{}.swp", crash_path.display());
        let mut master = std::fs::read(&path).unwrap();
        for b in master.iter_mut().skip(LINEAR_HEADER_BYTES as usize) {
            *b = 0xFF;
        }
        std::fs::write(&crash_path, &master).unwrap();
        std::fs::copy(&swap, &crash_swap).unwrap();
        assert_eq!(cs_region_close(h3), CS_OK);

        let h4 = open_test_region(&crash_path, &dir);
        for idx in 0..64 {
            let got = read_payload(h4, idx as i32 & 31, (idx >> 5) as i32);
            assert_eq!(got.as_deref(), Some(expected[idx].as_slice()), "slot {idx}");
        }
        assert_eq!(cs_region_close(h4), CS_OK);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_compaction_shrinks_region_after_repeated_flush() {
        // Repeatedly overwrite one 2 MiB chunk: each flush appends a fresh bucket blob,
        // growing dead space until flush-time compaction (live*2 + 4 MiB) kicks in.
        let dir = std::env::temp_dir().join(format!("cs_region_autocompact_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("r.5.0.b_linear");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}.swp", path.display()));
        let h = open_test_region(&path, &dir);
        let mut peak: u64 = 0;
        let mut last: Vec<u8> = Vec::new();
        let mut compacted = false;
        for i in 0..40u64 {
            let payload = pseudo_random(2 * 1024 * 1024, 7000 + i);
            let rec = test_record(&payload);
            assert_eq!(cs_region_put(h, 0, 0, rec.as_ptr(), rec.len()), CS_OK);
            assert_eq!(cs_region_flush(h), CS_OK);
            last = payload;
            let size = std::fs::metadata(&path).unwrap().len();
            if size < peak {
                compacted = true;
                break;
            }
            peak = peak.max(size);
        }
        let final_size = std::fs::metadata(&path).unwrap().len();
        assert!(peak > 8 * 1024 * 1024, "expected dead-space growth, peak={peak}");
        assert!(
            compacted && final_size < peak,
            "auto-compaction should shrink file: final={final_size} peak={peak} compacted={compacted}"
        );
        assert_eq!(read_payload(h, 0, 0).as_deref(), Some(last.as_slice()));
        assert_eq!(cs_region_close(h), CS_OK);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_put_get_distinct_slots() {
        let dir = std::env::temp_dir().join(format!("cs_region_concurrent_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("r.6.0.b_linear");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}.swp", path.display()));
        let h = open_test_region(&path, &dir);
        std::thread::scope(|scope| {
            for t in 0..4i32 {
                let h = h;
                scope.spawn(move || {
                    for i in 0..16i32 {
                        let payload = pseudo_random(512, 9000 + (t * 100 + i) as u64);
                        let rec = test_record(&payload);
                        assert_eq!(cs_region_put(h, t, i, rec.as_ptr(), rec.len()), CS_OK);
                        let got = read_payload(h, t, i);
                        assert_eq!(got.as_deref(), Some(payload.as_slice()));
                    }
                });
            }
        });
        assert_eq!(cs_region_flush(h), CS_OK);
        for t in 0..4i32 {
            for i in 0..16i32 {
                let payload = pseudo_random(512, 9000 + (t * 100 + i) as u64);
                assert_eq!(read_payload(h, t, i).as_deref(), Some(payload.as_slice()));
            }
        }
        assert_eq!(cs_region_close(h), CS_OK);
        let _ = std::fs::remove_dir_all(&dir);
    }
