# Rust Native Layer Audit (`libcanvas_stream`)

> **Scope**: `native/` (`canvas_stream` crate, Rust edition 2024), Java 25 Panama FFM bridges (`canvas-server/src/main/java/io/canvasmc/canvas/stream/`), dan build/CI pipeline (`native/build.sh`, `.github/workflows/build.yml`).
> **Status Baseline**: `cargo test --offline` lulus (9/9), `cargo check --all-targets --offline` bersih tanpa warning.
> **Status Perbaikan**: AUD-01 s/d AUD-10 selesai dikerjakan dan terverifikasi (`cargo test` 9/9, `native/build.sh` release sukses, keempat smoke test Java lulus melawan ABI baru — termasuk descriptor `cs_wg_aquifer_refresh_dist` dengan parameter `packed_pos_len`).

> **Keputusan AUD-10 (dead code)**: permukaan `nbt`/`DivineWorldgenNative`/`CanvasStreamAbi` tetap dipertahankan di ABI (belum disambungkan ke runtime server, hanya startup log + smoke). Setelah AUD-01/AUD-04 diperbaiki, keduanya aman dipakai; penyambungan ke runtime atau pemangkasan dari binary rilis dievaluasi saat ada pemakai nyata.

---

## Ringkasan Eksekutif

Implementasi Rust di `ZenCanvas-Rust` secara fondasi sudah solid (`#![deny(unsafe_op_in_unsafe_fn)]`, penanganan uninitialized output buffer yang benar di batas FFI, `try_reserve_exact` pada input untrusted, bit-exact Java parity pada noise, dan streaming Zstd di B_LINEAR).

Namun terdapat beberapa temuan **keamanan memori (UB/abort)**, **reliabilitas data**, **bottleneck performa hot-path**, **portabilitas**, serta **dead code / surface ABI yang tidak terpakai** yang perlu diperbaiki secara bertahap.

### Ringkasan Temuan

| ID | Severity | Area | Ringkasan |
|---|---|---|---|
| [AUD-01](#aud-01) | **High** | `noise.rs` / FFI | Out-of-bounds read (UB/segfault) di `cs_wg_aquifer_refresh_dist` tanpa bounds check panjang buffer |
| [AUD-02](#aud-02) | **High** | `noise.rs`, `nbt.rs` | Tidak ada `catch_unwind` pada `extern "C"` (panic -> JVM abort) |
| [AUD-03](#aud-03) | **Medium** | `region.rs` | Rollback `saved_*` tidak dijalankan jika header write / `fsync` gagal di `flush_locked` |
| [AUD-04](#aud-04) | **Medium** | `nbt.rs` | Truncation `wire.len() as u32`, pembacaan length NBT unsigned vs signed `i32`, rekursi 512 frame |
| [AUD-05](#aud-05) | **Medium** | `region.rs` | Hardcoded `O_DSYNC_VALUE`, Linux-only `dlopen("libzstd.so.1")`, dan fail-late saat `libzstd` tidak ada |
| [AUD-06](#aud-06) | **Medium** | `lib.rs` (Perf) | Heap allocation `CString::new("")` di setiap panggilan `cs_region_*` via `clear_trap()` |
| [AUD-07](#aud-07) | **Medium** | `noise.rs`, `region.rs` (Perf) | Global `Mutex<HashMap>` contention di hot path multi-thread |
| [AUD-08](#aud-08) | **Low** | `noise.rs` (Perf) | Zeroing penuh scratch (`regs` + `stamp` + `stack`) padahal hanya `stamp` yang perlu di-zero |
| [AUD-09](#aud-09) | **Low** | `region.rs` (Perf) | Zero-fill buffer sebelum `pread_slice` di `read_chunk_locked` & `File::try_clone()` setiap flush |
| [AUD-10](#aud-10) | **Low** | Arsitektur / CI | Dead code (~30–40% native surface tidak dipanggil server), `build.sh` tanpa fallback `cargo`, CI tanpa `cargo test` |

---

## Detail Temuan & Panduan Perbaikan

### <a id="aud-01"></a>AUD-01 — Out-of-Bounds Read di `cs_wg_aquifer_refresh_dist` (`High`)

- **Lokasi**:
  - `native/src/noise.rs:1716-1800`
  - `canvas-server/src/main/java/io/canvasmc/canvas/stream/DivineWorldgenNative.java:155-184`
  - `canvas-server/src/main/java/io/canvasmc/canvas/stream/CanvasStreamAbi.java:875-908`
- **Masalah**:
  `cs_wg_aquifer_refresh_dist` menerima `packed_pos: *const u16` tanpa parameter panjang buffer (`packed_pos_len`). Indeks `pos_idx0` dan `pos_idx1` dihitung dengan wrapping arithmetic (`ly.wrapping_mul(size_z)... as u32`) dan langsung dibaca lewat `unsafe { load_u16_le(packed_pos, pos_idx0 as u64) }`. Jika koordinat `(x, y, z)` di luar rentang grid (`ly < 0` atau melewati batas), `pos_idx0` akan wrap ke angka miliaran dan memicu out-of-bounds read (UB / SIGSEGV).
- **Rencana Perbaikan**:
  1. Tambahkan parameter `packed_pos_len: usize` pada `cs_wg_aquifer_refresh_dist` (atau pastikan validasi bounds menggunakan `size_x`, `size_z`, dan `packed_pos_len`).
  2. Cek `lx >= 0 && ly >= 0 && lz >= 0` serta `(pos_idx1 as usize) < packed_pos_len` sebelum mengakses slice `packed_pos`; kembalikan `CS_ERR_INVALID_ARG` (`-1`) jika di luar batas.
  3. Update descriptor FFM di `DivineWorldgenNative.java`, `CanvasStreamAbi.java`, dan `native/smoke/DivineWorldgenSmoke.java`.

---

### <a id="aud-02"></a>AUD-02 — Tidak Ada `catch_unwind` di `noise.rs` dan `nbt.rs` (`High`)

- **Lokasi**:
  - `native/Cargo.toml:18` (`panic = "unwind"`)
  - `native/src/noise.rs:1333-1941`
  - `native/src/nbt.rs:272-357`
- **Masalah**:
  Semua export di `region.rs` sudah dibungkus `ffi_guard` (`std::panic::catch_unwind`), tetapi seluruh `pub extern "C" fn` di `noise.rs` dan `nbt.rs` tidak dibungkus `catch_unwind`. Pada Rust edition 2024, panic yang melintasi batas `extern "C"` langsung meng-abort seluruh proses JVM.
- **Rencana Perbaikan**:
  1. Pindahkan helper `ffi_guard` dari `region.rs` ke `lib.rs` (atau buat versi ringan khusus hot-path tanpa overhead trap allocation bila tidak panic).
  2. Bungkus seluruh `pub extern "C" fn` di `noise.rs` dan `nbt.rs` dengan `catch_unwind` dan kembalikan error code (`CS_ERR_INTERNAL` / `0`) jika tertangkap.
  3. Pastikan tidak ada indexing tanpa bounds check di hot path (`eval_tape`, `biome_node_dist`, `load_u32_native`).

---

### <a id="aud-03"></a>AUD-03 — Rollback Tidak Lengkap di `flush_locked` saat Header Write / `fsync` Gagal (`Medium`)

- **Lokasi**: `native/src/region.rs:915-947`
- **Masalah**:
  Jika `encode_bucket` gagal, `r.offsets`, `r.comp_lens`, `r.raw_lens`, dan `r.file_size` dikembalikan ke `saved_*` dan file master di-truncate. Namun jika penulisan header `pwrite_slice(file, &hdr, 0)` atau `fsync_file(file)` gagal di baris 945–947, fungsi langsung `return CS_ERR_IO` tanpa rollback state in-memory `LinearRegion`. Jika handle tetap dipakai, state in-memory tidak sinkron dengan header di disk.
- **Rencana Perbaikan**:
  1. Ekstrak blok rollback (`r.offsets = saved_offsets; ...; ftruncate_file(...)`) menjadi closure/helper dan jalankan juga saat `pwrite_slice(file, &hdr, 0)` gagal.
  2. Untuk kegagalan `fsync_file(file)` (header mungkin sudah tertulis sebagian/penuh ke page cache), tandai region tidak bersih / tetap pertahankan `.swp` dan jangan reset `r.dirty` (saat ini sudah return sebelum reset `dirty`, tetapi `offsets`/`file_size` sudah termutasi).
  3. Tambahkan unit test simulasi kegagalan flush.

---

### <a id="aud-04"></a>AUD-04 — Bug Truncation, Signed Length, & Rekursi pada Codec NBT (`Medium`)

- **Lokasi**: `native/src/nbt.rs:103-256`
- **Masalah**:
  1. **Truncation 32-bit** (`nbt.rs:248`): `write_le_u32(&mut header, 16, wire.len() as u32)` tidak mengecek `wire.len() > u32::MAX as usize`.
  2. **Signed vs unsigned length** (`nbt.rs:150-196`): Di format wire NBT Java (`DataInput.readInt()`), panjang `TAG_LIST`, `TAG_BYTE_ARRAY`, `TAG_INT_ARRAY`, `TAG_LONG_ARRAY` adalah signed `i32` (nilai `<= 0` pada `TAG_LIST` dianggap list kosong oleh Minecraft). Membaca sebagai `u32` membuat panjang negatif terbaca ~4 miliar dan gagal `CS_ERR_CORRUPT`.
  3. **Rekursi hingga 512 frame** (`nbt.rs:103`): Berisiko stack overflow pada thread dengan stack kecil, terutama saat dipanggil dengan `Linker.Option.critical(true)`.
- **Rencana Perbaikan**:
  1. Cek `wire.len() > u32::MAX as usize` di `validate_wire` dan kembalikan `CS_ERR_TOO_LARGE`.
  2. Baca panjang array/list sebagai `i32` (`read_be_i32`): tolak panjang negatif untuk array (`CS_ERR_CORRUPT`), dan samakan perilaku `TAG_LIST` dengan Minecraft vanilla (`n <= 0` -> 0 elemen).
  3. Ubah `validate_payload` dari rekursif menjadi iterative menggunakan fixed stack buffer `[Frame; 512]` di stack (tanpa alokasi heap).

---

### <a id="aud-05"></a>AUD-05 — Portabilitas & Deteksi Awal `libzstd` di `region.rs` (`Medium`)

- **Lokasi**:
  - `native/src/region.rs:20` (`std::os::unix::fs`)
  - `native/src/region.rs:47-50` (`O_DSYNC_VALUE`)
  - `native/src/region.rs:212-221` (`load_zstd`)
- **Masalah**:
  1. `O_DSYNC_VALUE` di-hardcode `4096` / `0x400000` alih-alih memakai `libc::O_DSYNC`.
  2. `load_zstd()` hanya mencari `libzstd.so.1` dan `libzstd.so` (gagal di macOS yang memakai `libzstd.1.dylib` / `libzstd.dylib`).
  3. `std::os::unix::fs` tidak compile di Windows, padahal `build.sh` dan `NativeStreamLibrary.java` mendeklarasikan dukungan Windows/macOS.
  4. Jika `libzstd` tidak terpasang, error baru muncul belakangan (`CS_ERR_IO`) saat flush/decompress bucket, bukan fail-fast saat startup/open.
- **Rencana Perbaikan**:
  1. Ganti `O_DSYNC_VALUE` dengan `libc::O_DSYNC`.
  2. Gunakan `#[cfg(target_os = "macos")]` untuk `["libzstd.1.dylib", "libzstd.dylib"]` dan `#[cfg(target_os = "linux")]` untuk `["libzstd.so.1", "libzstd.so"]`.
  3. Panggil `get_zstd()` saat `cs_region_open_linear` (atau saat `cs_region_abi_version` / init check) agar missing `libzstd` langsung gagal dengan pesan trap yang jelas saat startup.
  4. Dokumentasikan secara eksplisit jika target resmi hanya Unix (Linux/macOS), atau tambahkan abstraksi Windows jika memang dibutuhkan.

---

### <a id="aud-06"></a>AUD-06 — Alokasi Heap `CString` di Setiap Panggilan `cs_region_*` (`Medium`, Perf)

- **Lokasi**: `native/src/lib.rs:27-30`
- **Masalah**:
  `ffi_guard` memanggil `clear_trap()` di setiap entry `cs_region_*`, dan `clear_trap()` selalu mengeksekusi `*m.borrow_mut() = CString::new("").unwrap()`. Ini memicu heap allocation + free pada setiap `get`, `put`, `has`, `exists`, dan `clear`.
- **Rencana Perbaikan**:
  1. Short-circuit di `clear_trap()`:
     ```rust
     pub(crate) fn clear_trap() {
         let had_trap = LAST_TRAP_CODE.with(|c| {
             let prev = *c.borrow();
             if prev != 0 {
                 *c.borrow_mut() = 0;
                 true
             } else {
                 false
             }
         });
         if had_trap {
             LAST_TRAP_MSG.with(|m| *m.borrow_mut() = CString::default());
         }
     }
     ```
  2. Atau simpan `Vec<u8>` (NUL-terminated) di thread-local dan gunakan `.clear(); .push(0);` agar tidak pernah realokasi.

---

### <a id="aud-07"></a>AUD-07 — Global `Mutex<HashMap>` Contention di Hot Path (`Medium`, Perf)

- **Lokasi**:
  - `native/src/noise.rs:101-165` (`banks()`, `programs()`)
  - `native/src/region.rs:1216-1237` (`table()`)
- **Masalah**:
  Setiap `cs_wg_slice_eval` mengunci dua global `Mutex` (`banks()` dan `programs()`) secara berurutan. Setiap operasi region juga mengunci global `Mutex` `table()`. Di server Folia/Canvas multi-region dengan banyak chunk worker thread, ini menimbulkan lock contention antar CPU core.
- **Rencana Perbaikan**:
  1. Ganti `Mutex<HashMap<...>>` menjadi `RwLock<HashMap<...>>` untuk `banks()`, `programs()`, dan `table()`, gunakan `.read()` pada semua `lookup_*` dan `.write()` hanya pada `store_*` / `destroy_*` / `insert_region` / `remove`.
  2. (Opsional lanjutan) Untuk `noise.rs`, karena `Bank` dan `Program` immutable dan lifecycle-nya sudah dijaga `ReentrantReadWriteLock` di Java, pertimbangkan sharded `RwLock` (misal 16–64 shard berdasarkan handle) jika profiling masih menunjukkan kontensi cache-line pada `RwLock` counter.

---

### <a id="aud-08"></a>AUD-08 — Zeroing Scratch Berlebihan di `cs_wg_slice_eval` (`Low`, Perf)

- **Lokasi**: `native/src/noise.rs:1451-1459`
- **Masalah**:
  Setiap panggilan `cs_wg_slice_eval` melakukan `std::ptr::write_bytes(aligned_ptr, 0, count * 16)`, men-zero `regs` (`count * 8`), `stamp` (`count * 4`), dan `stack` (`count * 4`). Padahal `regs` dan `stack` tidak pernah dibaca sebelum ditulis (dijaga oleh `stamp[iu] == generation` dengan `generation >= 1`).
- **Rencana Perbaikan**:
  1. Hanya zero bagian `stamp` (`count * 4` byte — hemat 75% memory bandwidth).
  2. Gunakan `MaybeUninit<f64>` / `MaybeUninit<u32>` atau inisialisasi aman untuk `regs` dan `stack` (atau pastikan Java `Arena.allocate` tidak perlu di-zero ulang dengan skema generation counter).

---

### <a id="aud-09"></a>AUD-09 — Zero-Fill Redundan & `File::try_clone()` di `region.rs` (`Low`, Perf)

- **Lokasi**:
  - `native/src/region.rs:1170-1174` (`read_chunk_locked`)
  - `native/src/region.rs:881` (`flush_locked`)
- **Masalah**:
  1. `read_chunk_locked` men-zero seluruh buffer output sebelum menimpanya dengan `pread_slice` saat membaca dari `.swp`.
  2. `flush_locked` memanggil `f.try_clone()` (syscall `dup` + `close`) pada setiap flush hanya agar borrow checker mengizinkan `MasterSink` meminjam `&File` sambil meminjam `&mut LinearRegion`.
- **Rencana Perbaikan**:
  1. Gunakan `libc::pread` langsung ke `out as *mut c_void` (looping untuk `EINTR` dan partial read) agar tidak perlu `write_bytes(0)` sebelum membaca dari `.swp`.
  2. Pisahkan `file: Option<File>` atau pass `&File` ke helper internal `encode_bucket` dengan memisahkan struct state bucket (`RegionState`) dari `file` sehingga `try_clone()` tidak diperlukan lagi.

---

### <a id="aud-10"></a>AUD-10 — Dead Code, Ketidaksinkronan Docs, & Celah Build/CI (`Low`)

- **Lokasi**:
  - `native/src/nbt.rs` + `NbtStreamNative.java`
  - `native/src/noise.rs:1580-1940` + `DivineWorldgenNative.java` + `CanvasStreamAbi.java`
  - `native/src/region.rs:413-416`, `1463-1477`, `1494-1522`
  - `native/build.sh`, `.github/workflows/build.yml`
- **Masalah**:
  1. **Dead code runtime (~30–40% native ABI)**: `nbt.rs`, `NbtStreamNative`, `DivineWorldgenNative`, `cs_wg_*_batch`, dan `CanvasStreamAbi` tidak pernah dipanggil di runtime server (hanya startup log dan `native/smoke/`). Selain itu Javadoc `NbtStreamNative.java:13-17` mengklaim *"zero-allocation ... thread-local scratch"* padahal implementasinya memakai `Arena.ofConfined()` per call.
  2. **Sisa desain lama di `region.rs`**: `cs_region_has` dan `cs_region_exists` identik; field `_sync`, `_version_id`, `_folder` tidak terpakai; komentar `cs_region_recover` di `RegionStreamNative.java:242-246` merujuk desain lama (*TAKEN/IDLE/BUSY box*).
  3. **Build & CI**: `native/build.sh` tidak memiliki fallback ke `cargo build --release` jika `forge` tidak terpasang; `.github/workflows/build.yml` tidak menjalankan `cargo test` maupun `cargo clippy`.
- **Rencana Perbaikan**:
  1. Tambahkan fallback `cargo build --release` di `native/build.sh` bila `forge` tidak ditemukan (atau sediakan flag `USE_CARGO=1`).
  2. Tambahkan step `cargo test --manifest-path native/Cargo.toml` (dan `cargo clippy -- -D warnings` jika tersedia) di `.github/workflows/build.yml`.
  3. Bersihkan field/komentar usang di `region.rs` dan `RegionStreamNative.java`, serta perbaiki Javadoc `NbtStreamNative.java`.
  4. Tentukan roadmap untuk `nbt.rs` dan `DivineWorldgenNative`: sambungkan ke server runtime (setelah AUD-01 & AUD-04 diperbaiki) atau pangkas dari binary rilis jika belum dipakai.

---

## Checklist Eksekusi Perbaikan

- [x] **Phase 1 — Safety & Correctness**
  - [x] Fix `AUD-01`: Tambah `packed_pos_len` & bounds check di `cs_wg_aquifer_refresh_dist` (+ update Java FFM & smoke test).
  - [x] Fix `AUD-02`: Bungkus seluruh export `noise.rs` dan `nbt.rs` dengan `catch_unwind`.
  - [x] Fix `AUD-03`: Lengkapi rollback `saved_*` di `flush_locked` saat header write gagal.
  - [x] Fix `AUD-04`: Validasi `wire.len() <= u32::MAX`, signed `i32` length di NBT, ubah `validate_payload` jadi iterative.
  - [x] Fix `AUD-05`: Pakai `libc::O_DSYNC`, dukungan nama `libzstd` macOS, fail-fast saat `libzstd` hilang.
- [x] **Phase 2 — Hot-Path Performance**
  - [x] Fix `AUD-06`: Hilangkan alokasi `CString::new("")` di `clear_trap()`.
  - [x] Fix `AUD-07`: Ganti `Mutex<HashMap>` -> `RwLock<HashMap>` di `noise.rs` dan `region.rs`.
  - [x] Fix `AUD-08`: Zero hanya `stamp` di `cs_wg_slice_eval`.
  - [x] Fix `AUD-09`: Hindari zero-fill sebelum `pread` di `read_chunk_locked` & hapus `File::try_clone()` di `flush_locked`.
- [x] **Phase 3 — Cleanup & CI**
  - [x] Fix `AUD-10`: Tambah `cargo test` di `.github/workflows/build.yml`, fallback `cargo` di `native/build.sh`, sinkronkan docs & cleanup dead fields.
- [x] **Verifikasi Akhir**
  - [x] `cd native && cargo test --offline` lulus semua (termasuk test baru untuk AUD-01, AUD-03, AUD-04).
  - [x] `bash native/build.sh /tmp/canvas-native` sukses build release.
  - [x] Seluruh smoke test Java (`RegionStreamSmoke`, `NoiseParitySmoke`, `NbtStreamSmoke`, `DivineWorldgenSmoke`) lulus.
