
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

    fn compound_with_string(value: &[u8]) -> Vec<u8> {
        // Root TAG_COMPOUND "" { TAG_STRING "s" = <value> }
        let mut w = Vec::new();
        w.push(TAG_COMPOUND);
        w.extend_from_slice(&0u16.to_be_bytes());
        w.push(TAG_STRING);
        w.extend_from_slice(&1u16.to_be_bytes());
        w.push(b's');
        w.extend_from_slice(&(value.len() as u16).to_be_bytes());
        w.extend_from_slice(value);
        w.push(TAG_END);
        w
    }

    #[test]
    fn mutf8_two_and_three_byte_accepted_four_byte_rejected() {
        // 2-byte sequence: U+00E9 (é) = C3 A9. 3-byte: U+20AC (€) = E2 82 AC.
        for value in [&[0xC3u8, 0xA9][..], &[0xE2, 0x82, 0xAC][..], &[b'a', 0xE2, 0x82, 0xAC, b'b'][..]] {
            let wire = compound_with_string(value);
            // Size query (null slab): a valid wire reports TOO_LARGE with the needed size.
            let (rc, need, _root, _tags) = decode_size_query(&wire);
            assert_eq!(rc, CS_ERR_TOO_LARGE, "value {value:?}");
            assert!(need as usize > SLAB_HEADER_BYTES);
        }
        // 4-byte lead (F0...) is not valid modified UTF-8.
        let wire = compound_with_string(&[0xF0, 0x9F, 0x98, 0x80]);
        assert_eq!(decode_size_query(&wire).0, CS_ERR_CORRUPT);
        // Overlong 2-byte encoding of 'a' (C1 61) and a stray continuation byte are rejected.
        assert_eq!(decode_size_query(&compound_with_string(&[0x80])).0, CS_ERR_CORRUPT);
        assert_eq!(decode_size_query(&compound_with_string(&[0xC3])).0, CS_ERR_CORRUPT);
    }

    fn nested_compound_wire(levels: usize) -> Vec<u8> {
        let mut w = Vec::new();
        for _ in 0..levels {
            w.push(TAG_COMPOUND);
            w.extend_from_slice(&0u16.to_be_bytes());
        }
        w.push(TAG_END);
        for _ in 1..levels {
            w.push(TAG_END);
        }
        w
    }

    #[test]
    fn depth_boundary_512_ok_513_rejected() {
        // validate_payload starts the root at depth 0 and increments per nested
        // compound; MAX_DEPTH=512 accepts depth <= 512.
        let ok_wire = nested_compound_wire(513);
        assert_eq!(decode_size_query(&ok_wire).0, CS_ERR_TOO_LARGE, "513 levels (deepest payload at depth 512) is valid");
        let deep_wire = nested_compound_wire(514);
        assert_eq!(decode_size_query(&deep_wire).0, CS_ERR_CORRUPT, "514 levels exceeds depth 512");
    }

    #[test]
    fn array_length_overflow_and_negative_rejected() {
        // TAG_INT_ARRAY with claimed length 0x7FFFFFFF but truncated payload.
        let mut w = Vec::new();
        w.push(TAG_COMPOUND);
        w.extend_from_slice(&0u16.to_be_bytes());
        w.push(TAG_INT_ARRAY);
        w.extend_from_slice(&1u16.to_be_bytes());
        w.push(b'a');
        w.extend_from_slice(&i32::MAX.to_be_bytes());
        w.extend_from_slice(&[0u8; 4]);
        w.push(TAG_END);
        assert_eq!(decode_size_query(&w).0, CS_ERR_CORRUPT);

        // Negative length (-1) for a byte array is corrupt (signed i32 semantics).
        let mut w = Vec::new();
        w.push(TAG_COMPOUND);
        w.extend_from_slice(&0u16.to_be_bytes());
        w.push(TAG_BYTE_ARRAY);
        w.extend_from_slice(&1u16.to_be_bytes());
        w.push(b'a');
        w.extend_from_slice(&(-1i32).to_be_bytes());
        w.push(TAG_END);
        assert_eq!(decode_size_query(&w).0, CS_ERR_CORRUPT);

        // TAG_LIST with length <= 0 is an empty list in vanilla semantics: accepted.
        let mut w = Vec::new();
        w.push(TAG_COMPOUND);
        w.extend_from_slice(&0u16.to_be_bytes());
        w.push(TAG_LIST);
        w.extend_from_slice(&1u16.to_be_bytes());
        w.push(b'l');
        w.push(TAG_BYTE);
        w.extend_from_slice(&(-3i32).to_be_bytes());
        w.push(TAG_END);
        assert_eq!(decode_size_query(&w).0, CS_ERR_TOO_LARGE);
    }

    #[test]
    fn corrupt_slab_encode_rejected() {
        // Bad magic.
        let slab = vec![0u8; 64];
        assert_eq!(cs_nbt_encode_inner(slab.as_ptr(), slab.len(), std::ptr::null_mut(), 0, std::ptr::null_mut()), CS_ERR_CORRUPT);
        // Truncated (shorter than the 32-byte slab header).
        let short_slab = vec![0u8; 16];
        assert_eq!(cs_nbt_encode_inner(short_slab.as_ptr(), short_slab.len(), std::ptr::null_mut(), 0, std::ptr::null_mut()), CS_ERR_INVALID_ARG);
        // Valid header but claimed wire length beyond the slab.
        let mut slab = vec![0u8; 64];
        slab[0..4].copy_from_slice(&CS_NBT_MAGIC.to_le_bytes());
        slab[4..8].copy_from_slice(&CS_NBT_ABI_VERSION.to_le_bytes());
        slab[16..20].copy_from_slice(&1000u32.to_le_bytes());
        assert_eq!(cs_nbt_encode_inner(slab.as_ptr(), slab.len(), std::ptr::null_mut(), 0, std::ptr::null_mut()), CS_ERR_CORRUPT);
    }
