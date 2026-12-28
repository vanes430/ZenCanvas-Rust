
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
    #[cfg(feature = "experimental-worldgen")]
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
    #[cfg(feature = "experimental-worldgen")]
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
    #[cfg(feature = "experimental-worldgen")]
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

    // ----- blob-building helpers for tape/bank tests -----

    fn improved_entry_blob() -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&0.5f64.to_le_bytes());
        b.extend_from_slice(&(-1.25f64).to_le_bytes());
        b.extend_from_slice(&2.0f64.to_le_bytes());
        for i in 0..256u32 {
            b.push((i.wrapping_mul(37).wrapping_add(11) & 0xFF) as u8);
        }
        b
    }

    fn perlin_blob(octaves: u32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&0.75f64.to_le_bytes());
        b.extend_from_slice(&0.5f64.to_le_bytes());
        b.extend_from_slice(&octaves.to_le_bytes());
        for _ in 0..octaves {
            b.extend_from_slice(&1.0f64.to_le_bytes()); // amplitude
            b.push(1); // hasNoise
            b.extend_from_slice(&improved_entry_blob());
        }
        b
    }

    fn bank_with_normal_and_blended() -> (Vec<u8>, Vec<u8>) {
        // Normal entry: valueFactor + 2 perlins (1 octave each).
        let mut normal = Vec::new();
        normal.extend_from_slice(&0.75f64.to_le_bytes());
        normal.extend_from_slice(&perlin_blob(1));
        normal.extend_from_slice(&perlin_blob(1));
        // Blended entry: 5 scales + min(16) + max(16) + main(8) perlins.
        let mut blended = Vec::new();
        for v in [0.1f64, 0.2, 0.3, 0.4, 0.5] {
            blended.extend_from_slice(&v.to_le_bytes());
        }
        blended.extend_from_slice(&perlin_blob(16));
        blended.extend_from_slice(&perlin_blob(16));
        blended.extend_from_slice(&perlin_blob(8));

        let mut bank_blob = Vec::new();
        bank_blob.extend_from_slice(&BANK_MAGIC.to_le_bytes());
        bank_blob.extend_from_slice(&BANK_VERSION.to_le_bytes());
        bank_blob.extend_from_slice(&0u32.to_le_bytes()); // improved count
        bank_blob.extend_from_slice(&0u32.to_le_bytes()); // perlin count
        bank_blob.extend_from_slice(&1u32.to_le_bytes()); // normal count
        bank_blob.extend_from_slice(&1u32.to_le_bytes()); // blended count
        bank_blob.extend_from_slice(&normal);
        bank_blob.extend_from_slice(&blended);
        (bank_blob, Vec::new())
    }

    fn program_blob(nodes: &[Vec<u8>], output: u32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&PROGRAM_MAGIC.to_le_bytes());
        b.extend_from_slice(&PROGRAM_VERSION.to_le_bytes());
        b.extend_from_slice(&(nodes.len() as u32).to_le_bytes());
        b.extend_from_slice(&output.to_le_bytes());
        for n in nodes {
            b.extend_from_slice(n);
        }
        b
    }

    fn node_const(v: f64) -> Vec<u8> {
        let mut n = vec![OP_CONST];
        n.extend_from_slice(&v.to_le_bytes());
        n
    }
    fn node_bin(op: u8, a: u32, b: u32) -> Vec<u8> {
        let mut n = vec![op];
        n.extend_from_slice(&a.to_le_bytes());
        n.extend_from_slice(&b.to_le_bytes());
        n
    }
    fn node_imm(op: u8, a: u32, imm: f64) -> Vec<u8> {
        let mut n = vec![op];
        n.extend_from_slice(&a.to_le_bytes());
        n.extend_from_slice(&imm.to_le_bytes());
        n
    }

    fn eval_single(bank: u64, prog_blob: &[u8], block_y_or_x: i32) -> (i32, f64) {
        let prog = cs_wg_program_create(prog_blob.as_ptr(), prog_blob.len());
        assert_ne!(prog, 0);
        let scratch_len = cs_wg_program_scratch_bytes(prog);
        let mut scratch: Vec<std::mem::MaybeUninit<u8>> =
            (0..scratch_len.max(1)).map(|_| std::mem::MaybeUninit::uninit()).collect();
        let mut out: [std::mem::MaybeUninit<f64>; 1] = [std::mem::MaybeUninit::uninit()];
        let rc = cs_wg_slice_eval(
            bank,
            prog,
            std::ptr::null(),
            0,
            0,
            0,
            0,
            4,
            4,
            block_y_or_x,
            0,
            out.as_mut_ptr() as *mut f64,
            1,
            scratch.as_mut_ptr() as *mut u8,
            scratch_len,
        );
        let v = if rc == CS_OK { unsafe { out[0].assume_init() } } else { f64::NAN };
        cs_wg_program_destroy(prog);
        (rc, v)
    }

    #[test]
    fn tape_arithmetic_opcodes() {
        let blob = empty_bank_blob();
        let bank = cs_noise_bank_create(blob.as_ptr(), blob.len());
        assert_ne!(bank, 0);
        // 0: CONST 6, 1: CONST 3, 2: ADD=9, 3: MUL(9,3)=27, 4: MIN=3, 5: MAX=6,
        // 6: MUL_IMM(5, 2)=12, 7: ADD_IMM(6, 1)=13, 8: CLAMP(7, 0, 10)=10
        let mut clamp = vec![OP_CLAMP];
        clamp.extend_from_slice(&7u32.to_le_bytes());
        clamp.extend_from_slice(&0.0f64.to_le_bytes());
        clamp.extend_from_slice(&10.0f64.to_le_bytes());
        let nodes = vec![
            node_const(6.0),
            node_const(3.0),
            node_bin(OP_ADD, 0, 1),
            node_bin(OP_MUL, 2, 1),
            node_bin(OP_MIN, 0, 1),
            node_bin(OP_MAX, 0, 1),
            node_imm(OP_MUL_IMM, 5, 2.0),
            node_imm(OP_ADD_IMM, 6, 1.0),
            clamp,
        ];
        assert_eq!(eval_single(bank, &program_blob(&nodes, 2), 0), (CS_OK, 9.0));
        assert_eq!(eval_single(bank, &program_blob(&nodes, 3), 0), (CS_OK, 27.0));
        assert_eq!(eval_single(bank, &program_blob(&nodes, 4), 0), (CS_OK, 3.0));
        assert_eq!(eval_single(bank, &program_blob(&nodes, 5), 0), (CS_OK, 6.0));
        assert_eq!(eval_single(bank, &program_blob(&nodes, 6), 0), (CS_OK, 12.0));
        assert_eq!(eval_single(bank, &program_blob(&nodes, 7), 0), (CS_OK, 13.0));
        assert_eq!(eval_single(bank, &program_blob(&nodes, 8), 0), (CS_OK, 10.0));
        cs_noise_bank_destroy(bank);
    }

    #[test]
    fn tape_mapped_and_range_choice_opcodes() {
        let blob = empty_bank_blob();
        let bank = cs_noise_bank_create(blob.as_ptr(), blob.len());
        assert_ne!(bank, 0);
        // MAPPED subtypes on CONST -2: ABS=2, SQUARE=4, CUBE=-8, HALF_NEGATIVE=-1,
        // QUARTER_NEGATIVE=-0.5, INVERT=-0.5, SQUEEZE=clamp(-2,-1,1)=-1 -> -0.5 - (-1/24)= -0.458333...
        let mapped = |sub: u8| {
            let mut n = vec![OP_MAPPED];
            n.extend_from_slice(&0u32.to_le_bytes());
            n.push(sub);
            n
        };
        let expected = [2.0, 4.0, -8.0, -1.0, -0.5, -0.5, -0.5 + 1.0 / 24.0];
        for (sub, want) in expected.iter().enumerate() {
            let nodes = vec![node_const(-2.0), mapped(sub as u8)];
            let (rc, v) = eval_single(bank, &program_blob(&nodes, 1), 0);
            assert_eq!(rc, CS_OK, "subtype {sub}");
            assert!((v - want).abs() < 1e-12, "subtype {sub}: got {v} want {want}");
        }
        // RANGE_CHOICE: 0: CONST in, 1: CONST 111 (in-range), 2: CONST 222 (out), 3: RANGE_CHOICE
        let mut range = vec![OP_RANGE_CHOICE];
        range.extend_from_slice(&0u32.to_le_bytes());
        range.extend_from_slice(&1u32.to_le_bytes());
        range.extend_from_slice(&2u32.to_le_bytes());
        range.extend_from_slice(&0.0f64.to_le_bytes());
        range.extend_from_slice(&10.0f64.to_le_bytes());
        for (input, want) in [(5.0, 111.0), (0.0, 111.0), (10.0, 222.0), (-1.0, 222.0)] {
            let nodes = vec![node_const(input), node_const(111.0), node_const(222.0), range.clone()];
            assert_eq!(eval_single(bank, &program_blob(&nodes, 3), 0), (CS_OK, want), "input {input}");
        }
        cs_noise_bank_destroy(bank);
    }

    #[test]
    fn tape_short_circuits_range_and_mul_zero() {
        let blob = empty_bank_blob();
        let bank = cs_noise_bank_create(blob.as_ptr(), blob.len());
        assert_ne!(bank, 0);
        // NOISE with a nonexistent normal id faults only if actually evaluated.
        let mut noise_bad = vec![OP_NOISE];
        noise_bad.extend_from_slice(&999u32.to_le_bytes());
        noise_bad.extend_from_slice(&1.0f64.to_le_bytes());
        noise_bad.extend_from_slice(&1.0f64.to_le_bytes());
        // RANGE_CHOICE(5 in [0,10)) chooses in-range CONST 7 and never evaluates NOISE 999.
        let mut range = vec![OP_RANGE_CHOICE];
        range.extend_from_slice(&0u32.to_le_bytes());
        range.extend_from_slice(&1u32.to_le_bytes());
        range.extend_from_slice(&2u32.to_le_bytes());
        range.extend_from_slice(&0.0f64.to_le_bytes());
        range.extend_from_slice(&10.0f64.to_le_bytes());
        let nodes = vec![node_const(5.0), node_const(7.0), noise_bad.clone(), range];
        assert_eq!(eval_single(bank, &program_blob(&nodes, 3), 0), (CS_OK, 7.0));
        // Out-of-range input evaluates the bad branch -> error.
        let mut range2 = vec![OP_RANGE_CHOICE];
        range2.extend_from_slice(&0u32.to_le_bytes());
        range2.extend_from_slice(&1u32.to_le_bytes());
        range2.extend_from_slice(&2u32.to_le_bytes());
        range2.extend_from_slice(&0.0f64.to_le_bytes());
        range2.extend_from_slice(&10.0f64.to_le_bytes());
        let nodes = vec![node_const(50.0), node_const(7.0), noise_bad.clone(), range2];
        assert_eq!(eval_single(bank, &program_blob(&nodes, 3), 0).0, CS_ERR_NOT_FOUND);
        // MUL(CONST 0.0, NOISE 999): a == 0.0 short-circuits to +0.0 without evaluating b.
        let nodes = vec![node_const(0.0), noise_bad, node_bin(OP_MUL, 0, 1)];
        let (rc, v) = eval_single(bank, &program_blob(&nodes, 2), 0);
        assert_eq!(rc, CS_OK);
        assert_eq!(v.to_bits(), 0.0f64.to_bits());
        cs_noise_bank_destroy(bank);
    }

    #[test]
    fn tape_nan_and_signed_zero_parity() {
        let blob = empty_bank_blob();
        let bank = cs_noise_bank_create(blob.as_ptr(), blob.len());
        assert_ne!(bank, 0);
        // MIN(NaN, 1) propagates NaN (Java Math.min semantics); MAX(NaN, 1) too.
        let nodes_min = vec![node_const(f64::NAN), node_const(1.0), node_bin(OP_MIN, 0, 1)];
        let (rc, v) = eval_single(bank, &program_blob(&nodes_min, 2), 0);
        assert_eq!(rc, CS_OK);
        assert!(v.is_nan());
        let nodes_max = vec![node_const(f64::NAN), node_const(1.0), node_bin(OP_MAX, 0, 1)];
        let (rc, v) = eval_single(bank, &program_blob(&nodes_max, 2), 0);
        assert_eq!(rc, CS_OK);
        assert!(v.is_nan());
        // -0.0 survives MUL_IMM by 1.0 bit-exactly, and MAPPED ABS(-0.0) = +0.0.
        let nodes_neg_zero = vec![node_const(-0.0), node_imm(OP_MUL_IMM, 0, 1.0)];
        let (rc, v) = eval_single(bank, &program_blob(&nodes_neg_zero, 1), 0);
        assert_eq!(rc, CS_OK);
        assert_eq!(v.to_bits(), (-0.0f64).to_bits());
        let mut mapped_abs = vec![OP_MAPPED];
        mapped_abs.extend_from_slice(&0u32.to_le_bytes());
        mapped_abs.push(0); // ABS
        let nodes_abs = vec![node_const(-0.0), mapped_abs];
        let (rc, v) = eval_single(bank, &program_blob(&nodes_abs, 1), 0);
        assert_eq!(rc, CS_OK);
        assert_eq!(v.to_bits(), 0.0f64.to_bits());
        cs_noise_bank_destroy(bank);
    }

    #[test]
    #[cfg(feature = "experimental-worldgen")]
    fn tape_noise_weird_blended_match_batches() {
        let (bank_blob, _) = bank_with_normal_and_blended();
        let bank = cs_noise_bank_create(bank_blob.as_ptr(), bank_blob.len());
        assert_ne!(bank, 0);

        // NOISE(normalId=0, xzScale=0.25, yScale=0.5) at block (4, y=8, 4)
        // must equal cs_wg_normal_batch(0, x=4*0.25, y=8*0.5, z=4*0.25).
        let mut noise_node = vec![OP_NOISE];
        noise_node.extend_from_slice(&0u32.to_le_bytes());
        noise_node.extend_from_slice(&0.25f64.to_le_bytes());
        noise_node.extend_from_slice(&0.5f64.to_le_bytes());
        let nodes = vec![noise_node];
        let (rc, v) = eval_single(bank, &program_blob(&nodes, 0), 8);
        assert_eq!(rc, CS_OK);
        let mut batch_out = [0.0f64; 1];
        let rc2 = cs_wg_normal_batch(bank, 0, [1.0].as_ptr(), [4.0].as_ptr(), [1.0].as_ptr(), batch_out.as_mut_ptr(), 1);
        assert_eq!(rc2, CS_OK);
        assert_eq!(v.to_bits(), batch_out[0].to_bits());

        // WEIRD_SCALED(input=CONST 2, normalId=0, rarityType=0):
        // rarity(2, TYPE1) = 1.0 path via tape vs manual batch evaluation is covered by
        // checking tape result bits against rarity * abs(normal(x/rarity, y/rarity, z/rarity)).
        let mut weird = vec![OP_WEIRD_SCALED];
        weird.extend_from_slice(&0u32.to_le_bytes());
        weird.extend_from_slice(&0u32.to_le_bytes());
        weird.extend_from_slice(&0u32.to_le_bytes());
        let nodes = vec![node_const(2.0), weird];
        let (rc, v) = eval_single(bank, &program_blob(&nodes, 1), 8);
        assert_eq!(rc, CS_OK);
        let r = rarity(0, 2.0);
        let mut bw = [0.0f64; 1];
        let rc2 = cs_wg_normal_batch(bank, 0, [4.0 / r].as_ptr(), [8.0 / r].as_ptr(), [4.0 / r].as_ptr(), bw.as_mut_ptr(), 1);
        assert_eq!(rc2, CS_OK);
        assert_eq!(v.to_bits(), (r * bw[0].abs()).to_bits());

        // BLENDED(blendedId=0) at (4, 8, 4) must equal cs_wg_blended_batch.
        let mut blended_node = vec![OP_BLENDED];
        blended_node.extend_from_slice(&0u32.to_le_bytes());
        let nodes = vec![blended_node];
        let (rc, v) = eval_single(bank, &program_blob(&nodes, 0), 8);
        assert_eq!(rc, CS_OK);
        let mut bb = [0.0f64; 1];
        let rc2 = cs_wg_blended_batch(bank, 0, [4.0].as_ptr(), [8.0].as_ptr(), [4.0].as_ptr(), bb.as_mut_ptr(), 1);
        assert_eq!(rc2, CS_OK);
        assert_eq!(v.to_bits(), bb[0].to_bits());
        cs_noise_bank_destroy(bank);
    }

    #[test]
    fn corrupt_bank_and_program_blobs_rejected() {
        assert_eq!(cs_noise_bank_create([0u8; 24].as_ptr(), 24), 0); // bad magic/version
        let mut short = empty_bank_blob();
        short.truncate(10);
        assert_eq!(cs_noise_bank_create(short.as_ptr(), short.len()), 0);
        let mut trailing = empty_bank_blob();
        trailing.push(0xEE);
        assert_eq!(cs_noise_bank_create(trailing.as_ptr(), trailing.len()), 0);
        assert_eq!(cs_wg_program_create([0u8; 16].as_ptr(), 16), 0);
        let blob = program_blob(&[node_const(1.0)], 0);
        let mut trailing_prog = blob.clone();
        trailing_prog.push(1);
        assert_eq!(cs_wg_program_create(trailing_prog.as_ptr(), trailing_prog.len()), 0);
        // Child index must be < own index (post-order DAG): ADD(1, 0) at node 1 is fine,
        // ADD(2, 0) at node 1 references itself/ahead -> rejected at parse.
        let bad = program_blob(&[node_const(1.0), node_bin(OP_ADD, 2, 0)], 1);
        assert_eq!(cs_wg_program_create(bad.as_ptr(), bad.len()), 0);
        let good = program_blob(&[node_const(1.0), node_bin(OP_ADD, 0, 0)], 1);
        let prog = cs_wg_program_create(good.as_ptr(), good.len());
        assert_ne!(prog, 0);
        cs_wg_program_destroy(prog);
    }

    #[test]
    fn concurrent_slice_eval_shared_handles() {
        let blob = empty_bank_blob();
        let bank = cs_noise_bank_create(blob.as_ptr(), blob.len());
        assert_ne!(bank, 0);
        let nodes = vec![
            node_const(2.5),
            {
                let mut n = vec![OP_Y_CLAMPED_GRADIENT];
                n.extend_from_slice(&0i32.to_le_bytes());
                n.extend_from_slice(&10i32.to_le_bytes());
                n.extend_from_slice(&0.0f64.to_le_bytes());
                n.extend_from_slice(&10.0f64.to_le_bytes());
                n
            },
            node_bin(OP_MUL, 0, 1),
        ];
        let prog_blob = program_blob(&nodes, 2);
        let prog = cs_wg_program_create(prog_blob.as_ptr(), prog_blob.len());
        assert_ne!(prog, 0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for y in [0i32, 5, 10] {
                        let (rc, v) = eval_single(bank, &prog_blob, y);
                        assert_eq!(rc, CS_OK);
                        assert_eq!(v, 2.5 * (y as f64));
                    }
                });
            }
        });
        cs_wg_program_destroy(prog);
        cs_noise_bank_destroy(bank);
    }
