#[allow(unused_imports)]
use crate::{CS_OK, CS_ERR_CORRUPT, CS_ERR_INTERNAL,
    CS_ERR_INVALID_ARG, CS_ERR_IO, CS_ERR_NOT_FOUND, CS_ERR_TOO_LARGE};
use super::*;

/* --------------------------------- Region ---------------------------------- */

pub(crate) struct LinearRegion {
    pub(crate) file: Option<File>,
    pub(crate) sync: bool,
    pub(crate) path: String,
    pub(crate) offsets: [u64; LINEAR_BUCKETS],
    pub(crate) comp_lens: [u32; LINEAR_BUCKETS],
    pub(crate) raw_lens: [u32; LINEAR_BUCKETS],
    pub(crate) loaded: [u8; LINEAR_BUCKETS],
    pub(crate) dirty: [u8; LINEAR_BUCKETS],
    pub(crate) slot_len: [u32; LINEAR_SLOT_COUNT],
    pub(crate) slot_ver: [u8; LINEAR_SLOT_COUNT],
    pub(crate) slot_off: [u64; LINEAR_SLOT_COUNT],
    pub(crate) in_swap: [u8; LINEAR_SLOT_COUNT],
    pub(crate) bucket_data: [Vec<u8>; LINEAR_BUCKETS],
    pub(crate) last_used: [u64; LINEAR_BUCKETS],
    pub(crate) use_tick: u64,
    pub(crate) file_size: u64,
    pub(crate) swap_file: Option<File>,
    pub(crate) swap_path: String,
    pub(crate) swap_size: u64,
    pub(crate) closed: bool,
}

impl LinearRegion {
    /// Replace a bucket's cached bytes, keeping the global cache counter accurate.
    pub(crate) fn set_bucket_data(&mut self, bi: usize, data: Vec<u8>) {
        let old_len = self.bucket_data[bi].len() as i64;
        let new_len = data.len() as i64;
        self.bucket_data[bi] = data;
        add_global_cached(new_len - old_len);
    }

    pub(crate) fn cached_bytes(&self) -> usize {
        self.bucket_data.iter().map(Vec::len).sum()
    }

    pub(crate) fn touch(&mut self, bi: usize) {
        self.use_tick += 1;
        self.last_used[bi] = self.use_tick;
    }

    /// Evict the least-recently-used clean bucket; false when nothing is evictable.
    pub(crate) fn evict_oldest_clean(&mut self) -> bool {
        let mut victim: Option<usize> = None;
        let mut victim_tick = u64::MAX;
        for bi in 0..LINEAR_BUCKETS {
            if self.dirty[bi] == 0 && self.loaded[bi] != 0 && !self.bucket_data[bi].is_empty() {
                if self.last_used[bi] < victim_tick {
                    victim_tick = self.last_used[bi];
                    victim = Some(bi);
                }
            }
        }
        match victim {
            Some(bi) => {
                self.unload_bucket(bi);
                true
            }
            None => false,
        }
    }

    /// Evict clean buckets oldest-first until this region is back under its cap.
    pub(crate) fn evict_to_cap(&mut self) {
        let cap = region_cache_bytes();
        while self.cached_bytes() > cap {
            if !self.evict_oldest_clean() {
                break;
            }
        }
    }

    pub(crate) fn unload_bucket(&mut self, bi: usize) {
        if !self.bucket_data[bi].is_empty() {
            STATS_EVICTION_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        self.loaded[bi] = 0;
        self.set_bucket_data(bi, Vec::new());
        for s in 0..LINEAR_SLOTS_PER_BUCKET {
            let idx = bi * LINEAR_SLOTS_PER_BUCKET + s;
            if self.in_swap[idx] == 0 {
                self.slot_off[idx] = 0;
                self.slot_len[idx] = 0;
                self.slot_ver[idx] = 0;
            }
        }
    }

    pub(crate) fn clear_clean_cache(&mut self) {
        for cb in 0..LINEAR_BUCKETS {
            if self.dirty[cb] == 0 {
                self.unload_bucket(cb);
            }
        }
    }

    pub(crate) fn bucket_raw_len(&self, bucket: usize) -> u64 {
        let mut raw_len = (LINEAR_SLOTS_PER_BUCKET * 8) as u64;
        for s in 0..LINEAR_SLOTS_PER_BUCKET {
            raw_len += self.slot_len[bucket * LINEAR_SLOTS_PER_BUCKET + s] as u64;
        }
        raw_len
    }

    pub(crate) fn ensure_loaded(&mut self, bucket: u32) -> i32 {
        self.ensure_loaded_with(bucket, None)
    }

    pub(crate) fn ensure_loaded_with(&mut self, bucket: u32, file_override: Option<&File>) -> i32 {
        let bi = bucket as usize;
        if bi >= LINEAR_BUCKETS {
            return CS_ERR_INVALID_ARG;
        }
        if self.loaded[bi] != 0 {
            self.touch(bi);
            return CS_OK;
        }

        // A bucket fully superseded by the journal (writes or tombstones) does not need
        // its master blob, so complete-journal recovery survives an unreadable master.
        let mut all_in_swap = true;
        for s in 0..LINEAR_SLOTS_PER_BUCKET {
            if self.in_swap[bi * LINEAR_SLOTS_PER_BUCKET + s] == 0 {
                all_in_swap = false;
                break;
            }
        }
        if all_in_swap {
            self.set_bucket_data(bi, Vec::new());
            self.loaded[bi] = 1;
            self.touch(bi);
            return CS_OK;
        }

        if self.cached_bytes() > region_cache_bytes() {
            self.evict_to_cap();
        }

        let comp_len = self.comp_lens[bi] as u64;
        let raw_len = self.raw_lens[bi] as u64;
        let off = self.offsets[bi];
        if comp_len == 0 && raw_len == 0 {
            self.set_bucket_data(bi, Vec::new());
            self.loaded[bi] = 1;
            self.touch(bi);
            return CS_OK;
        }
        if comp_len == 0 || raw_len == 0 {
            return CS_ERR_CORRUPT;
        }
        if off < LINEAR_HEADER_BYTES || off > self.file_size || comp_len > self.file_size - off {
            return CS_ERR_CORRUPT;
        }
        if raw_len > LINEAR_MAX_RAW_BUCKET {
            return CS_ERR_CORRUPT;
        }

        let mut comp = Vec::new();
        if comp.try_reserve_exact(comp_len as usize).is_err() {
            return CS_ERR_CORRUPT;
        }
        comp.resize(comp_len as usize, 0);
        let file = match file_override {
            Some(f) => f,
            None => match self.file.as_ref() {
                Some(f) => f,
                None => return CS_ERR_IO,
            },
        };
        let got = match pread_slice(file, &mut comp, off) {
            Ok(g) => g,
            Err(_) => return CS_ERR_IO,
        };
        if got != comp_len {
            return CS_ERR_CORRUPT;
        }

        let z = match get_zstd() {
            Some(z) => z,
            None => return CS_ERR_IO,
        };
        let raw = match zstd_decompress(z, &comp, raw_len as usize) {
            Some(r) if r.len() as u64 == raw_len => r,
            _ => return CS_ERR_CORRUPT,
        };
        drop(comp);

        // First pass validates the bucket structure without mutating region state.
        let mut slens = [0u32; LINEAR_SLOTS_PER_BUCKET];
        let mut svers = [0u8; LINEAR_SLOTS_PER_BUCKET];
        let mut soffs = [0usize; LINEAR_SLOTS_PER_BUCKET];
        let mut pos: usize = 0;
        for s in 0..LINEAR_SLOTS_PER_BUCKET {
            if raw.len() - pos < 8 {
                return CS_ERR_CORRUPT;
            }
            let ln = le32(&raw, pos);
            let ver = raw[pos + 4];
            pos += 8;
            if ln as usize > raw.len() - pos {
                return CS_ERR_CORRUPT;
            }
            slens[s] = ln;
            if ln != 0 {
                svers[s] = ver;
                soffs[s] = pos;
            }
            pos += ln as usize;
        }
        if pos != raw.len() {
            return CS_ERR_CORRUPT;
        }

        for slot in 0..LINEAR_SLOTS_PER_BUCKET {
            let ln = slens[slot];
            let idx = bi * LINEAR_SLOTS_PER_BUCKET + slot;
            if self.in_swap[idx] == 0 {
                self.slot_len[idx] = 0;
                self.slot_ver[idx] = 0;
                self.slot_off[idx] = 0;
                if ln != 0 {
                    let src_off = soffs[slot];
                    let Some(src_end) = src_off.checked_add(ln as usize) else {
                        return CS_ERR_CORRUPT;
                    };
                    if src_end > raw.len() {
                        return CS_ERR_CORRUPT;
                    }
                    // Keep the decompressed bucket in place and point slots into it,
                    // avoiding a second full copy of the bucket payloads.
                    self.slot_off[idx] = src_off as u64;
                    self.slot_len[idx] = ln;
                    self.slot_ver[idx] = svers[slot];
                }
            }
        }
        self.set_bucket_data(bi, raw);
        self.loaded[bi] = 1;
        self.touch(bi);
        // Backstop: keep the cross-region total under the global cap (best-effort).
        if global_cached_bytes() > GLOBAL_CACHE_CAP_BYTES {
            evict_global_cache();
        }
        CS_OK
    }
}

impl Drop for LinearRegion {
    fn drop(&mut self) {
        let total: usize = self.bucket_data.iter().map(Vec::len).sum();
        if total > 0 {
            add_global_cached(-(total as i64));
        }
    }
}

pub(crate) fn replay_swap(r: &mut LinearRegion) -> bool {
    let Some(swap_file) = r.swap_file.as_ref() else {
        return false;
    };
    let Some(size) = file_size(swap_file) else {
        return false;
    };
    if size == 0 {
        r.swap_size = 0;
        return true;
    }
    let mut pos: u64 = 0;
    while pos + LINEAR_SWAP_HDR <= size {
        let mut hdr = [0u8; LINEAR_SWAP_HDR as usize];
        let got = match pread_slice(swap_file, &mut hdr, pos) {
            Ok(g) => g,
            Err(_) => return false,
        };
        if got != LINEAR_SWAP_HDR {
            break;
        }
        if le32(&hdr, 0) != LINEAR_SWAP_MAGIC {
            break;
        }
        let idx32 = le32(&hdr, 4);
        let ln = le32(&hdr, 8);
        let ver = hdr[12];
        if idx32 >= LINEAR_SLOT_COUNT as u32 {
            break;
        }
        let Some(end) = pos
            .checked_add(LINEAR_SWAP_HDR)
            .and_then(|v| v.checked_add(ln as u64))
        else {
            break;
        };
        if end > size {
            break;
        }
        let idx = idx32 as usize;
        let payload_off = pos + LINEAR_SWAP_HDR;
        if ln == 0 {
            r.slot_len[idx] = 0;
            r.slot_ver[idx] = 0;
            r.slot_off[idx] = 0;
            r.in_swap[idx] = 2;
        } else {
            r.slot_off[idx] = payload_off;
            r.slot_len[idx] = ln;
            r.slot_ver[idx] = ver;
            r.in_swap[idx] = 1;
        }
        r.dirty[idx >> 6] = 1;
        pos = end;
    }
    if pos < size {
        // Torn tail: a partial last record must not survive for a later append to
        // collide with. Truncate it away (best-effort fsync follows).
        if let Some(swap_file) = r.swap_file.as_ref() {
            if ftruncate_file(swap_file, pos) {
                let _ = fsync_file(swap_file);
            }
        }
    }
    r.swap_size = pos;
    true
}

pub(crate) fn open_linear_impl(
    path: String,
    _folder: String,
    sync: bool,
    _version_id: i32,
) -> Option<LinearRegion> {
    unlink_quiet(&format!("{}.tmp", path));
    let file = open_region_file(&path, sync)?;
    let current_size = file_size(&file)?;
    let mut offsets = [0u64; LINEAR_BUCKETS];
    let mut comp_lens = [0u32; LINEAR_BUCKETS];
    let mut raw_lens = [0u32; LINEAR_BUCKETS];
    let mut total_size = current_size;

    if current_size == 0 {
        let mut hdr = [0u8; 512];
        put_le32(&mut hdr, 0, LINEAR_MAGIC);
        put_le32(&mut hdr, 4, LINEAR_VERSION);
        if pwrite_slice(&file, &hdr, 0).is_err() {
            return None;
        }
        total_size = LINEAR_HEADER_BYTES;
    } else {
        if current_size < LINEAR_HEADER_BYTES {
            return None;
        }
        let mut hdr = [0u8; 512];
        let got = pread_slice(&file, &mut hdr, 0).unwrap_or(0);
        if got != LINEAR_HEADER_BYTES {
            return None;
        }
        if le32(&hdr, 0) != LINEAR_MAGIC || le32(&hdr, 4) != LINEAR_VERSION {
            return None;
        }
        for b in 0..LINEAR_BUCKETS {
            let base = 16 + b * 16;
            offsets[b] = le64(&hdr, base);
            comp_lens[b] = le32(&hdr, base + 8);
            raw_lens[b] = le32(&hdr, base + 12);
        }
    }

    let swap_path = format!("{}.swp", path);
    let swap_file = open_region_file(&swap_path, sync)?;
    let mut state = LinearRegion {
        file: Some(file),
        sync,
        path,
        offsets,
        comp_lens,
        raw_lens,
        loaded: [0u8; LINEAR_BUCKETS],
        dirty: [0u8; LINEAR_BUCKETS],
        slot_len: [0u32; LINEAR_SLOT_COUNT],
        slot_ver: [0u8; LINEAR_SLOT_COUNT],
        slot_off: [0u64; LINEAR_SLOT_COUNT],
        in_swap: [0u8; LINEAR_SLOT_COUNT],
        bucket_data: std::array::from_fn(|_| Vec::new()),
        last_used: [0; LINEAR_BUCKETS],
        use_tick: 0,
        file_size: total_size,
        swap_file: Some(swap_file),
        swap_path,
        swap_size: 0,
        closed: false,
    };
    if !replay_swap(&mut state) {
        return None;
    }
    Some(state)
}

pub(crate) fn put_locked(r: &mut LinearRegion, x: i32, z: i32, data: &[u8]) -> i32 {
    let len = data.len() as u64;
    let payload_len = len - 5;
    if payload_len > u32::MAX as u64 {
        return CS_ERR_INVALID_ARG;
    }
    let idx32 = region_index(x, z);
    let idx = idx32 as usize;
    let bucket = idx32 >> 6;
    // Stage directly into the .swp journal without decompressing the master bucket;
    // flush_locked loads untouched slots lazily when committing dirty buckets.
    let Some(swap_file) = r.swap_file.as_ref() else {
        return CS_ERR_IO;
    };
    let ver = data[4];
    let off = r.swap_size;
    let mut hdr = [0u8; LINEAR_SWAP_HDR as usize];
    put_le32(&mut hdr, 0, LINEAR_SWAP_MAGIC);
    put_le32(&mut hdr, 4, idx32);
    put_le32(&mut hdr, 8, payload_len as u32);
    hdr[12] = ver;
    if payload_len > 0 {
        if pwritev_parts(swap_file, &[&hdr, &data[5..]], off).is_err() {
            return CS_ERR_IO;
        }
    } else if pwrite_slice(swap_file, &hdr, off).is_err() {
        return CS_ERR_IO;
    }
    r.swap_size = off + LINEAR_SWAP_HDR + payload_len;
    r.slot_off[idx] = off + LINEAR_SWAP_HDR;
    r.slot_len[idx] = payload_len as u32;
    r.slot_ver[idx] = ver;
    r.in_swap[idx] = if payload_len == 0 { 2 } else { 1 };
    r.dirty[bucket as usize] = 1;
    // Spread flush cost over time instead of one save-all spike: once the journal
    // grows past the threshold, commit it now. A failed auto-flush (e.g. oversized
    // bucket) leaves the journal intact and readable, so preserve put semantics.
    let threshold = swp_flush_bytes();
    if threshold > 0 && r.swap_size >= threshold as u64 {
        // Auto-flush stays fast: never compact on this path (Q17).
        let _ = flush_locked_with(r, false);
    }
    CS_OK
}

pub(crate) fn clear_locked(r: &mut LinearRegion, x: i32, z: i32) -> i32 {
    let idx32 = region_index(x, z);
    let idx = idx32 as usize;
    let bucket = idx32 >> 6;
    let bi = bucket as usize;
    let sw = r.in_swap[idx];
    if sw == 2 {
        return CS_OK;
    }
    if sw == 0 {
        if r.loaded[bi] == 0 && r.comp_lens[bi] == 0 && r.raw_lens[bi] == 0 {
            return CS_OK;
        }
        let rc = r.ensure_loaded(bucket);
        if rc != CS_OK {
            return rc;
        }
    }
    if r.slot_len[idx] != 0 || sw == 1 {
        let Some(swap_file) = r.swap_file.as_ref() else {
            return CS_ERR_IO;
        };
        let off = r.swap_size;
        let mut hdr = [0u8; LINEAR_SWAP_HDR as usize];
        put_le32(&mut hdr, 0, LINEAR_SWAP_MAGIC);
        put_le32(&mut hdr, 4, idx32);
        put_le32(&mut hdr, 8, 0);
        if pwrite_slice(swap_file, &hdr, off).is_err() {
            return CS_ERR_IO;
        }
        r.swap_size = off + LINEAR_SWAP_HDR;
        r.slot_len[idx] = 0;
        r.slot_ver[idx] = 0;
        r.slot_off[idx] = 0;
        r.in_swap[idx] = 2;
        r.dirty[bi] = 1;
    }
    CS_OK
}

pub(crate) struct ChunkMeta {
    pub(crate) len: usize,
    pub(crate) version: u8,
}

pub(crate) fn read_chunk_locked(
    r: &mut LinearRegion,
    x: i32,
    z: i32,
    out: *mut u8,
    out_cap: usize,
    meta: &mut Option<ChunkMeta>,
) -> i32 {
    let idx32 = region_index(x, z);
    let idx = idx32 as usize;
    let bucket = idx32 >> 6;
    let bi = bucket as usize;
    let sw = r.in_swap[idx];
    if sw == 2 {
        return CS_ERR_NOT_FOUND;
    }
    if sw == 0 {
        if r.loaded[bi] == 0 && r.comp_lens[bi] == 0 && r.raw_lens[bi] == 0 {
            return CS_ERR_NOT_FOUND;
        }
        let rc = r.ensure_loaded(bucket);
        if rc != CS_OK {
            return rc;
        }
    }
    let need = r.slot_len[idx] as u64;
    if need == 0 {
        return CS_ERR_NOT_FOUND;
    }
    let off = r.slot_off[idx];
    if r.in_swap[idx] != 0 {
        if off > r.swap_size || need > r.swap_size - off {
            return CS_ERR_CORRUPT;
        }
    } else if off > r.bucket_data[bi].len() as u64
        || need > r.bucket_data[bi].len() as u64 - off
    {
        return CS_ERR_CORRUPT;
    }
    let need_usize = need as usize;
    *meta = Some(ChunkMeta {
        len: need_usize,
        version: r.slot_ver[idx],
    });
    if out.is_null() || out_cap < need_usize {
        return CS_ERR_TOO_LARGE;
    }
    if r.in_swap[idx] != 0 {
        let Some(swap_file) = r.swap_file.as_ref() else {
            return CS_ERR_IO;
        };
        // SAFETY: Caller guarantees `out` is valid for `out_cap >= need_usize` writable bytes
        // (possibly uninitialized); `pread` writes directly into it.
        return match pread_into_ptr(swap_file, out, need_usize, off) {
            Ok(got) if got == need => CS_OK,
            _ => CS_ERR_IO,
        };
    }
    let start = off as usize;
    let end = start + need_usize;
    let data = &r.bucket_data[bi];
    if end > data.len() {
        return CS_ERR_CORRUPT;
    }
    // SAFETY: Caller guarantees `out` is valid for `out_cap >= need_usize` writable bytes
    // (possibly uninitialized) and does not alias the region cache.
    unsafe { std::ptr::copy_nonoverlapping(data[start..end].as_ptr(), out, need_usize) };
    CS_OK
}

pub(crate) fn has_locked(r: &mut LinearRegion, x: i32, z: i32) -> bool {
    let idx32 = region_index(x, z);
    let idx = idx32 as usize;
    let bucket = idx32 >> 6;
    let bi = bucket as usize;
    let sw = r.in_swap[idx];
    if sw == 1 {
        return true;
    }
    if sw == 2 {
        return false;
    }
    if r.loaded[bi] == 0 && r.comp_lens[bi] == 0 && r.raw_lens[bi] == 0 {
        return false;
    }
    if r.ensure_loaded(bucket) != CS_OK {
        return false;
    }
    r.slot_len[idx] != 0
}

