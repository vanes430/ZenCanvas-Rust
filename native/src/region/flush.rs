#[allow(unused_imports)]
use crate::{CS_OK, CS_ERR_CORRUPT, CS_ERR_INTERNAL,
    CS_ERR_INVALID_ARG, CS_ERR_IO, CS_ERR_NOT_FOUND, CS_ERR_TOO_LARGE};
use super::*;

pub(crate) struct MasterSink<'a> {
    pub(crate) file: &'a File,
    pub(crate) start: u64,
    pub(crate) pos: u64,
}

impl MasterSink<'_> {
    pub(crate) fn write(&mut self, chunk: &[u8]) -> bool {
        if chunk.is_empty() {
            return true;
        }
        if pwrite_slice(self.file, chunk, self.pos).is_err() {
            return false;
        }
        self.pos += chunk.len() as u64;
        true
    }

    pub(crate) fn len(&self) -> u64 {
        self.pos - self.start
    }
}

pub(crate) fn encode_bucket(
    r: &mut LinearRegion,
    enc: &mut Encoder,
    read_buf: &mut [u8],
    bucket: usize,
    sink: &mut MasterSink<'_>,
) -> i32 {
    if !enc.reset() {
        return CS_ERR_IO;
    }
    // Let Zstd size its internal tables for this bucket instead of the full window.
    if !enc.set_pledged_src_size(r.bucket_raw_len(bucket)) {
        return CS_ERR_IO;
    }
    let mut raw_len: u64 = 0;
    for s in 0..LINEAR_SLOTS_PER_BUCKET {
        let idx = bucket * LINEAR_SLOTS_PER_BUCKET + s;
        let ln = r.slot_len[idx];
        let mut hdr = [0u8; 8];
        put_le32(&mut hdr, 0, ln);
        if ln != 0 {
            hdr[4] = r.slot_ver[idx];
        }
        if !enc.feed_into(&hdr, |chunk| sink.write(chunk)) {
            return CS_ERR_IO;
        }
        raw_len += 8;
        if ln != 0 {
            let ln64 = ln as u64;
            raw_len += ln64;
            let off = r.slot_off[idx];
            if r.in_swap[idx] != 0 {
                let Some(swap_file) = r.swap_file.as_ref() else {
                    return CS_ERR_IO;
                };
                let mut pos = off;
                let mut remaining = ln64;
                while remaining > 0 {
                    let chunk_len = remaining.min(read_buf.len() as u64) as usize;
                    let got = match pread_slice(swap_file, &mut read_buf[..chunk_len], pos) {
                        Ok(g) => g,
                        Err(_) => return CS_ERR_IO,
                    };
                    if got != chunk_len as u64 {
                        return CS_ERR_IO;
                    }
                    if !enc.feed_into(&read_buf[..chunk_len], |chunk| sink.write(chunk)) {
                        return CS_ERR_IO;
                    }
                    pos += chunk_len as u64;
                    remaining -= chunk_len as u64;
                }
            } else {
                let data = &r.bucket_data[bucket];
                if off > data.len() as u64 || ln64 > data.len() as u64 - off {
                    return CS_ERR_CORRUPT;
                }
                let start = off as usize;
                let end = start + ln as usize;
                if !enc.feed_into(&data[start..end], |chunk| sink.write(chunk)) {
                    return CS_ERR_IO;
                }
            }
        }
    }
    if !enc.finish_into(|chunk| sink.write(chunk)) {
        return CS_ERR_IO;
    }
    if raw_len > u32::MAX as u64 {
        return CS_ERR_IO;
    }
    CS_OK
}

pub(crate) fn rollback_flush(
    r: &mut LinearRegion,
    saved_offsets: [u64; LINEAR_BUCKETS],
    saved_comp_lens: [u32; LINEAR_BUCKETS],
    saved_raw_lens: [u32; LINEAR_BUCKETS],
    start_file_size: u64,
    touched_master: bool,
) {
    r.offsets = saved_offsets;
    r.comp_lens = saved_comp_lens;
    r.raw_lens = saved_raw_lens;
    r.file_size = start_file_size;
    if touched_master {
        if let Some(file) = r.file.as_ref() {
            // If the new header was already (partially) written to offset 0, restore the
            // saved header first; otherwise it could point past the truncated EOF.
            // Best-effort: the .swp journal is left intact and replays dirty buckets.
            let mut hdr = [0u8; 512];
            put_le32(&mut hdr, 0, LINEAR_MAGIC);
            put_le32(&mut hdr, 4, LINEAR_VERSION);
            for b in 0..LINEAR_BUCKETS {
                let base = 16 + b * 16;
                put_le64(&mut hdr, base, saved_offsets[b]);
                put_le32(&mut hdr, base + 8, saved_comp_lens[b]);
                put_le32(&mut hdr, base + 12, saved_raw_lens[b]);
            }
            let _ = pwrite_slice(file, &hdr, 0);
            let _ = fsync_file(file);
            if ftruncate_file(file, start_file_size) {
                let _ = fsync_file(file);
            }
        }
    }
    for b in 0..LINEAR_BUCKETS {
        if r.dirty[b] != 0 {
            r.unload_bucket(b);
        }
    }
}

pub(crate) fn flush_locked(r: &mut LinearRegion) -> i32 {
    flush_locked_with(r, true)
}

pub(crate) fn flush_locked_with(r: &mut LinearRegion, allow_compact: bool) -> i32 {
    let start = std::time::Instant::now();
    let rc = flush_locked_inner(r, allow_compact);
    record_flush_duration(start.elapsed());
    rc
}

fn flush_locked_inner(r: &mut LinearRegion, allow_compact: bool) -> i32 {
    let any_dirty = r.dirty.iter().any(|&d| d != 0);
    if !any_dirty {
        if r.bucket_data.iter().any(|data| !data.is_empty()) {
            r.clear_clean_cache();
        }
        return CS_OK;
    }

    // Drop clean cached buckets up front so flush peak RAM only covers dirty buckets.
    r.clear_clean_cache();
    let Some(z) = get_zstd() else {
        return CS_ERR_IO;
    };
    let saved_offsets = r.offsets;
    let saved_comp_lens = r.comp_lens;
    let saved_raw_lens = r.raw_lens;
    let start_file_size = r.file_size;
    let mut touched_master = false;
    let mut read_buf = [0u8; 65536];

    // Encode one dirty bucket at a time and stream compressed output straight to the
    // master file. This keeps peak RAM bounded to one bucket instead of accumulating
    // every dirty bucket's uncompressed slots up front.
    let encode_res = with_tls_encoder(z, |enc| {
        // Borrow the master file by taking it out of the region state for the
        // duration of the encode (no dup syscall per flush); `ensure_loaded_with`
        // and the sink both use it, and it is restored before returning.
        let Some(write_file) = r.file.take() else {
            return CS_ERR_IO;
        };
        let rc = (|| {
        for b in 0..LINEAR_BUCKETS {
            if r.dirty[b] == 0 {
                continue;
            }
            let lrc = r.ensure_loaded_with(b as u32, Some(&write_file));
            if lrc != CS_OK {
                return lrc;
            }
            let raw_len = r.bucket_raw_len(b);
            if raw_len > LINEAR_MAX_RAW_BUCKET {
                return CS_ERR_TOO_LARGE;
            }
            let off = r.file_size;
            let mut sink = MasterSink {
                file: &write_file,
                start: off,
                pos: off,
            };
            touched_master = true;
            let erc = encode_bucket(r, enc, &mut read_buf, b, &mut sink);
            if erc != CS_OK {
                return erc;
            }
            let comp_len = sink.len();
            if comp_len == 0 || comp_len > u32::MAX as u64 {
                return CS_ERR_IO;
            }
            r.offsets[b] = off;
            r.comp_lens[b] = comp_len as u32;
            r.raw_lens[b] = raw_len as u32;
            r.file_size = off + comp_len;
            // Free this bucket's uncompressed cache before moving to the next one.
            r.unload_bucket(b);
        }
        CS_OK
        })();
        r.file = Some(write_file);
        rc
    });
    let encode_rc = encode_res.unwrap_or(CS_ERR_IO);
    if encode_rc != CS_OK {
        rollback_flush(r, saved_offsets, saved_comp_lens, saved_raw_lens, start_file_size, touched_master);
        return encode_rc;
    }

    let mut hdr = [0u8; 512];
    put_le32(&mut hdr, 0, LINEAR_MAGIC);
    put_le32(&mut hdr, 4, LINEAR_VERSION);
    for b in 0..LINEAR_BUCKETS {
        let base = 16 + b * 16;
        put_le64(&mut hdr, base, r.offsets[b]);
        put_le32(&mut hdr, base + 8, r.comp_lens[b]);
        put_le32(&mut hdr, base + 12, r.raw_lens[b]);
    }
    let Some(file) = r.file.as_ref() else {
        rollback_flush(r, saved_offsets, saved_comp_lens, saved_raw_lens, start_file_size, touched_master);
        return CS_ERR_IO;
    };
    if pwrite_slice(file, &hdr, 0).is_err() || !fsync_file(file) {
        // Header may be partially written and is not durable: roll the in-memory
        // offsets/file_size back to the pre-flush state and truncate any appended
        // blobs. The journal (.swp) is intentionally left intact so the dirty
        // buckets replay on the next open.
        rollback_flush(r, saved_offsets, saved_comp_lens, saved_raw_lens, start_file_size, touched_master);
        return CS_ERR_IO;
    }
    // The master header is durable before the journal is cleared. Persist the journal
    // truncation too, otherwise a crash could resurrect stale records that would be
    // replayed after newer journal writes. If truncation fails, keep swap_size so new
    // puts append after the old records (which are idempotent against the new master).
    let mut journal_ok = true;
    if let Some(swap_file) = r.swap_file.as_ref() {
        if r.swap_size > 0 {
            if ftruncate_file(swap_file, 0) {
                r.swap_size = 0;
                if !fsync_file(swap_file) {
                    journal_ok = false;
                }
            } else {
                journal_ok = false;
            }
        }
    }

    for b in 0..LINEAR_BUCKETS {
        r.dirty[b] = 0;
        r.loaded[b] = 0;
        r.set_bucket_data(b, Vec::new());
        for s in 0..LINEAR_SLOTS_PER_BUCKET {
            let idx = b * LINEAR_SLOTS_PER_BUCKET + s;
            r.in_swap[idx] = 0;
            r.slot_off[idx] = 0;
            r.slot_len[idx] = 0;
            r.slot_ver[idx] = 0;
        }
    }
    if !journal_ok {
        return CS_ERR_IO;
    }
    // Long-lived (24/7) regions otherwise accumulate dead space from repeated flushes
    // until restart. Compact opportunistically when dead space exceeds ~100% + 4 MiB;
    // the loose threshold keeps this rare. The flush itself is already durable at this
    // point, so a compaction/reopen failure only affects this handle, not committed data.
    let mut live: u64 = LINEAR_HEADER_BYTES;
    for &cl in &r.comp_lens {
        live += cl as u64;
    }
    if allow_compact && r.file.is_some() && r.file_size > live * 2 + 4_194_304 {
        let _ = compact_locked(r);
        match open_region_file(&r.path, r.sync) {
            Some(file) => r.file = Some(file),
            None => return CS_ERR_IO,
        }
    }
    CS_OK
}

pub(crate) fn compact_locked(r: &mut LinearRegion) -> bool {
    let tmp_path = format!("{}.tmp", r.path);
    unlink_quiet(&tmp_path);
    let Some(tfile) = open_region_file(&tmp_path, false) else {
        return false;
    };
    let mut hdr = [0u8; 512];
    put_le32(&mut hdr, 0, LINEAR_MAGIC);
    put_le32(&mut hdr, 4, LINEAR_VERSION);
    let mut new_offsets = [0u64; LINEAR_BUCKETS];
    let mut new_off = LINEAR_HEADER_BYTES;
    let mut max_cl: u64 = 0;
    for &cl in &r.comp_lens {
        if cl as u64 > max_cl {
            max_cl = cl as u64;
        }
    }
    let mut comp: Vec<u8> = Vec::new();
    if max_cl > 0 && comp.try_reserve_exact(max_cl as usize).is_err() {
        drop(tfile);
        unlink_quiet(&tmp_path);
        return false;
    }
    let Some(src_file) = r.file.as_ref() else {
        drop(tfile);
        unlink_quiet(&tmp_path);
        return false;
    };
    for b in 0..LINEAR_BUCKETS {
        let cl = r.comp_lens[b] as u64;
        if cl > 0 {
            comp.resize(cl as usize, 0);
            let got = pread_slice(src_file, &mut comp[..cl as usize], r.offsets[b]).unwrap_or(0);
            if got != cl {
                drop(tfile);
                unlink_quiet(&tmp_path);
                return false;
            }
            if pwrite_slice(&tfile, &comp[..cl as usize], new_off).is_err() {
                drop(tfile);
                unlink_quiet(&tmp_path);
                return false;
            }
            new_offsets[b] = new_off;
            new_off += cl;
            let base = 16 + b * 16;
            put_le64(&mut hdr, base, new_offsets[b]);
            put_le32(&mut hdr, base + 8, r.comp_lens[b]);
            put_le32(&mut hdr, base + 12, r.raw_lens[b]);
        }
    }
    if pwrite_slice(&tfile, &hdr, 0).is_err() || !fsync_file(&tfile) {
        drop(tfile);
        unlink_quiet(&tmp_path);
        return false;
    }
    drop(tfile);
    r.file = None;
    if !rename_path(&tmp_path, &r.path) {
        unlink_quiet(&tmp_path);
        return false;
    }
    // Persist the rename itself so a crash cannot resurrect the pre-compaction path.
    let _ = fsync_parent_dir(&r.path);
    STATS_COMPACTION_COUNT.fetch_add(1, Ordering::Relaxed);
    r.offsets = new_offsets;
    r.file_size = new_off;
    true
}

pub(crate) fn close_linear(r: &mut LinearRegion) -> i32 {
    let rc = flush_locked(r);
    let mut live: u64 = LINEAR_HEADER_BYTES;
    for &cl in &r.comp_lens {
        live += cl as u64;
    }
    if rc == CS_OK && r.file.is_some() && r.file_size > live + live / 4 + 1_048_576 {
        let _ = compact_locked(r);
    }
    r.file = None;
    r.swap_file = None;
    if rc == CS_OK {
        unlink_quiet(&r.swap_path);
    }
    rc
}

