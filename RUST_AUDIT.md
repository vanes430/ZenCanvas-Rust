# Rust Native Layer Audit (`libcanvas_stream`)

> **Scope**: `native/` (`canvas_stream` crate, Rust edition 2024), Java 25 Panama FFM bridges (`canvas-server/src/main/java/io/canvasmc/canvas/stream/`), dan build/CI pipeline (`native/build.sh`, `.github/workflows/build.yml`).
> **Status Baseline**: `cargo test --offline` lulus (33/33), `cargo check --all-targets --offline` bersih tanpa warning.
> **Status Perbaikan**: AUD-01 s/d AUD-10 di commit `85c15467`; AUD-11 s/d AUD-14 di commit `392c3637`; **AUD-15/AUD-16** (tuning Zstd/cache via env + pledged src size, safe header rollback, auto-flush `.swp`, fsync parent dir) dikerjakan di commit berikutnya — `cargo test` 13/13, `native/build.sh` release sukses, keempat smoke test Java lulus (termasuk preset env Zstd level 3/window 17/cache 1 MiB/auto-flush off dan nilai env ekstrem yang ter-clamp).; **AUD-17/AUD-18** di commit berikutnya (test dipindah ke `region/tests.rs`+`noise/tests.rs`+`nbt/tests.rs`+`ffi_tests.rs` — 33 test, compaction otomatis saat flush untuk region 24/7, tuning `CANVAS_REGION_*` tampil di startup log, smoke concurrent baru).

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

---

## Follow-up Audit (Post Commit `85c15467`)

Review terhadap diff commit `85c15467` menunjukkan `AUD-02`, `AUD-03`, `AUD-04`, `AUD-05`, `AUD-06`, `AUD-07`, dan `AUD-09` sudah tepat, namun perbaikan pada `AUD-01`, `AUD-08`, dan `AUD-10` menyisakan 3 temuan berikut:

| ID | Severity | Area | Ringkasan |
|---|---|---|---|
| [AUD-11](#aud-11) | **Critical** | `noise.rs` / Java FFM (`AUD-01`) | ABI mismatch pada `packed_pos_len`: Rust menerima `usize` (64-bit), Java mengirim `ValueLayout.JAVA_INT` (32-bit) |
| [AUD-12](#aud-12) | **Critical** | `noise.rs` (`AUD-08`) | Rust UB: membentuk `&mut [f64]` dan `&mut [u32]` atas memori `scratch` yang uninitialized di `cs_wg_slice_eval` |
| [AUD-13](#aud-13) | **Low** | `.github/workflows/build.yml` (`AUD-10`) | Step `Rust unit tests` & `Rust clippy` dijalankan sebelum step `Install Rust & Forge` |
| [AUD-14](#aud-14) | **Refactor** | `native/src/*` | Pecah file monolitik (`noise.rs` 2.292 LOC, `region.rs` 1.759 LOC, `nbt.rs` 670 LOC) ke struktur multi-file yang ringkas |
| [AUD-15](#aud-15) | **Tuning / Perf** | `region/zstd.rs`, `region/mod.rs`, `region/flush.rs` | Tuning & konfigurasi Zstd (`level`, `windowLog`, `pledgedSrcSize`) + batas cache memori per region (`LINEAR_MAX_CACHE_BYTES`) agar ringan CPU & RAM tapi tetap kecil |
| [AUD-16](#aud-16) | **Medium / Reliability & Perf** | `region/flush.rs`, `region/linear.rs`, `region/io.rs` | Hardening `flush_locked` (restore header lama sebelum `ftruncate` saat `fsync` gagal), auto-flush `.swp` threshold, `clear_clean_cache()` + `drop(comp)` untuk cegah RAM spike, dan `fsync` parent dir setelah `rename` |
| [AUD-17](#aud-17) | **Testing / Coverage** | `native/src/*/tests.rs`, `native/smoke/` | Ekspansi & modularisasi test suite Rust (concurrency stress, crash recovery `.swp`, MUTF-8/NBT edge cases, noise tape opcodes, hostile FFI) + 1 opsional Java concurrent FFM smoke |
| [AUD-18](#aud-18) | **Reliability / Ops** | `region/flush.rs`, `NativeStreamLibrary.java`, `RegionStreamSmoke.java` | Compaction otomatis di `flush_locked` untuk region 24/7 (spawn), tampilkan konfigurasi aktif `CANVAS_REGION_*` di startup log, dan perketat assertion `masterBefore` di `RegionStreamSmoke` |

### <a id="aud-11"></a>AUD-11 — ABI Type Mismatch `packed_pos_len` (`usize` vs `JAVA_INT`) (`Critical`)

- **Lokasi**:
  - `native/src/noise.rs:1845` (`packed_pos_len: usize`)
  - `canvas-server/src/main/java/io/canvasmc/canvas/stream/DivineWorldgenNative.java:71`, `176` (`ValueLayout.JAVA_INT`)
  - `canvas-server/src/main/java/io/canvasmc/canvas/stream/CanvasStreamAbi.java:214`, `881`, `904` (`ValueLayout.JAVA_INT`)
- **Masalah**:
  Pada Linux/macOS 64-bit, `usize` berukuran 64-bit (`ValueLayout.JAVA_LONG`), sedangkan Java FFM mendeklarasikan argumen ke-11 ini sebagai `ValueLayout.JAVA_INT` (32-bit). Karena argumen ke-11 dikirim lewat stack pada x86_64 SysV ABI, Java hanya menulis 32-bit ke stack slot sementara Rust membaca 64-bit — 32 bit atas berisi sampah stack, yang dapat membuat bounds check `pos_idx1 >= packed_pos_len` bocor/invalid.
- **Rencana Perbaikan**:
  - **Opsi A (disarankan)**: Ubah parameter `packed_pos_len` di `native/src/noise.rs` (`cs_wg_aquifer_refresh_dist` dan `cs_wg_aquifer_refresh_dist_inner`) menjadi `u32` agar konsisten dengan `ValueLayout.JAVA_INT` dan parameter count lainnya (`nodes_c: u32`), serta sesuaikan test `aquifer_refresh_dist_bounds_checked` memakai `packed.len() as u32`.
  - **Opsi B**: Ubah descriptor di `DivineWorldgenNative.java` dan `CanvasStreamAbi.java` menjadi `ValueLayout.JAVA_LONG` dan oper `(long) packedPos.length`.

### <a id="aud-12"></a>AUD-12 — Undefined Behavior: `&mut [f64]` / `&mut [u32]` atas Memori Uninitialized di `cs_wg_slice_eval` (`Critical`)

- **Lokasi**: `native/src/noise.rs:1388-1394` (`cs_wg_slice_eval_inner`) dan `eval_tape`
- **Masalah**:
  Setelah `AUD-08` hanya men-zero bagian `stamp`, `regs` dan `stack` langsung dibuat via `std::slice::from_raw_parts_mut(aligned_ptr as *mut f64, count)` dan `std::slice::from_raw_parts_mut(aligned_ptr.add(count * 12) as *mut u32, count)` dari buffer `scratch` yang bisa uninitialized (unit test `slice_eval_with_unaligned_scratch_and_flat_cache` sendiri mengirim `Vec::with_capacity` uninit). Menurut validity invariant Rust, membentuk `&mut [f64]` atau `&mut [u32]` atas memori uninitialized adalah **immediate Undefined Behavior**, meskipun tidak pernah dibaca sebelum ditulis.
- **Rencana Perbaikan**:
  1. Ubah `regs` menjadi `&mut [std::mem::MaybeUninit<f64>]` dan `stack` menjadi `&mut [std::mem::MaybeUninit<u32>]` di `cs_wg_slice_eval_inner` dan `eval_tape`.
  2. Di `eval_tape`, tulis ke `regs[iu].write(val)` / `stack[sp].write(node)` dan baca dengan `unsafe { regs[au].assume_init() }` / `unsafe { stack[sp - 1].assume_init() }` (sound karena hanya dibaca saat `stamp[au] == generation` dan `sp > 0`).
  3. Pertahankan zeroing hanya untuk `stamp` (`count * 4` byte) sehingga tetap hemat 75% memory bandwidth sekaligus 100% bebas UB.

### <a id="aud-13"></a>AUD-13 — Urutan Step CI `cargo test` Sebelum `Install Rust & Forge` (`Low`)

- **Lokasi**: `.github/workflows/build.yml:35-41`
- **Masalah**:
  Step `Rust unit tests` dan `Rust clippy (advisory)` diletakkan sebelum step `Install Rust & Forge` (yang menginstal `clang`, `lld`, `libzstd1`, dan toolchain). Jika runner belum memiliki `libzstd1` atau versi `rustc` yang sesuai sebelum step instalasi, test bisa gagal atau memakai toolchain berbeda dari build rilis.
- **Rencana Perbaikan**:
  Pindahkan step `Rust unit tests` dan `Rust clippy (advisory)` tepat setelah step `Install Rust & Forge`.

### <a id="aud-14"></a>AUD-14 — Refactor ke Struktur Multi-File yang Ringkas (`Refactor`)

- **Lokasi**: `native/src/noise.rs` (2.292 LOC), `native/src/region.rs` (1.759 LOC), `native/src/nbt.rs` (670 LOC), `native/src/lib.rs` (96 LOC)
- **Masalah**:
  Seluruh logic saat ini menumpuk di 3 file besar (total ~4.817 LOC), sehingga sulit dibaca, direview, dan dirawat. Konstanta error code (`CS_OK`, `CS_ERR_*`) juga diduplikasi di setiap file.
- **Rencana Struktur Target** (target ~200–450 LOC per file, tanpa mengubah satu pun simbol C ABI):
  ```text
  native/src/
  ├── lib.rs              # Crate root, konstanta CS_OK/CS_ERR_*, ffi_guard, canvas_last_trap_*
  ├── region/
  │   ├── mod.rs          # Export C ABI (cs_region_*), RwLock handle table, unit tests
  │   ├── io.rs           # Helper file Unix (open, pread/pread_into_ptr, pwrite, fsync, ftruncate, O_DSYNC)
  │   ├── zstd.rs         # Dynamic dlopen libzstd, Encoder, DStream, TLS pooling, zstd_decompress
  │   ├── linear.rs       # Struct LinearRegion, ensure_loaded, replay_swap, put/clear/read/has
  │   └── flush.rs        # MasterSink, encode_bucket, rollback_flush, flush_locked, compact_locked, close_linear
  ├── noise/
  │   ├── mod.rs          # Export C ABI (cs_noise_*, cs_wg_*), RwLock registries (banks/programs), unit tests
  │   ├── model.rs        # Struct Bank/Program/Node/Noise + binary Reader & parser (parse_bank, parse_program)
  │   ├── math.rs         # Java bit-exact math (java_min/max/d2i/d2l, wrap) + Improved/Perlin/Normal/Blended eval
  │   ├── tape.rs         # EvalCtx, eval_tape (dengan MaybeUninit), evaluator node density
  │   └── divine.rs       # DivineMC worldgen math (biome_access, aquifer_refresh_dist, biome_search_tree)
  └── nbt/
      ├── mod.rs          # Export C ABI (cs_nbt_*), slab header read/write, unit tests
      └── validate.rs     # validate_mutf8, iterative validate_payload, validate_wire
  ```
- **Aturan Refactor**:
  1. Sentralisasi konstanta `CS_OK` & `CS_ERR_*` di `lib.rs` (hapus duplikasi di `region`/`noise`/`nbt`).
  2. Pertahankan seluruh simbol `#[unsafe(no_mangle)] pub extern "C" fn` identik 100% agar tidak ada breaking change pada FFM bridge Java.
  3. Pertahankan semua unit test (bisa diletakkan di masing-masing submodul atau di `mod.rs`) dan pastikan `cargo test --offline` serta 4 smoke test Java lulus penuh.

### <a id="aud-15"></a>AUD-15 — Tuning & Konfigurasi Zstd + Cache Memori B_LINEAR (`Tuning / Perf`)

- **Lokasi**:
  - `native/src/region/zstd.rs:111-113` (`compressionLevel=1`, `windowLog=18`, `checksumFlag=1`)
  - `native/src/region/mod.rs:38` (`LINEAR_MAX_CACHE_BYTES = 4_194_304`)
  - `native/src/region/flush.rs` (`encode_bucket`, compaction threshold `live + live / 4 + 1_048_576`)
- **Masalah**:
  1. `LINEAR_MAX_CACHE_BYTES = 4 MiB` berlaku **per region file yang terbuka**. Pada server multiplayer / Folia dengan 200–500 region terbuka bersamaan, total off-heap RSS untuk cache bucket uncompressed bisa mencapai **800 MiB – 2 GiB**.
  2. Parameter Zstd (`level=1`, `windowLog=18`) dan batas cache belum configurable, sehingga operator tidak bisa memilih profil sesuai kebutuhan CPU/RAM/disk.
  3. `encode_bucket` belum memanggil `ZSTD_CCtx_setPledgedSrcSize(cctx, raw_len)`, sehingga Zstd tidak menyesuaikan ukuran tabel hash internal untuk bucket kecil (tetap menyentuh memori sebesar window penuh).
- **Rencana Perbaikan**:
  1. **Turunkan default cache per region**: Ubah default `LINEAR_MAX_CACHE_BYTES` dari `4 MiB` menjadi **`1 MiB` – `2 MiB`** (misal `2_097_152` atau `1_048_576`) untuk memangkas off-heap RSS secara signifikan dengan dampak CPU minimal (dekompresi Zstd ~1+ GB/s).
  2. **Pledged source size**: Resolve simbol `ZSTD_CCtx_setPledgedSrcSize` (opsional, fallback aman bila tidak ada) dan panggil dengan `raw_len` sebelum encode setiap bucket di `flush.rs`.
  3. **Ekspos konfigurasi lewat env var (di-cache via `OnceLock`, dengan batas clamp aman)**:
     - `CANVAS_REGION_ZSTD_LEVEL` (default `1`, clamp `-5..=9`; `-1` untuk fast mode paling ringan CPU, `1` balanced, `3` compact disk).
     - `CANVAS_REGION_ZSTD_WINDOW_LOG` (default `18` [256 KiB], clamp `15..=20`; `17` [128 KiB] untuk RAM thread Zstd lebih hemat ~50%).
     - `CANVAS_REGION_CACHE_BYTES` (default `2_097_152` [2 MiB] atau `1_048_576` [1 MiB], clamp `0..=16_777_216`).
     - Pertahankan `ZSTD_c_checksumFlag = 1` selalu aktif (overhead <1%, penting untuk integritas data).
  4. **Referensi Preset**:

     | Preset | `CANVAS_REGION_ZSTD_LEVEL` | `CANVAS_REGION_ZSTD_WINDOW_LOG` | `CANVAS_REGION_CACHE_BYTES` | Karakteristik |
     |---|---:|---:|---:|---|
     | **Ultra-Light (CPU + RAM)** | `-1` | `17` (128 KiB) | `1048576` (1 MiB) | CPU & RAM paling ringan, file ~5–10% lebih besar dari lv 1 |
     | **Balanced (Default)** | `1` | `18` (256 KiB) | `1048576`–`2097152` (1–2 MiB) | Seimbang: RSS jauh lebih hemat dari 4 MiB, CPU ringan, file kecil |
     | **Compact Disk** | `3` | `18` (256 KiB) | `1048576` (1 MiB) | File terkecil (~5–10% lebih kecil dari lv 1), CPU flush ~1.5–2x |

### <a id="aud-16"></a>AUD-16 — Hardening Flush Region & Pencegahan RAM/I/O Spike (`Medium / Reliability & Perf`)

- **Lokasi**:
  - `native/src/region/flush.rs:126-205` (`flush_locked`, `rollback_flush`)
  - `native/src/region/flush.rs:305-315` (`compact_locked`)
  - `native/src/region/linear.rs:106-133` (`ensure_loaded_with`), `put_locked`
- **Masalah**:
  1. **Rollback header saat `fsync` gagal (`flush.rs:194-202`)**: Jika `pwrite_slice(file, &hdr, 0)` sukses menulis header baru ke page cache lalu `fsync_file(file)` gagal, `rollback_flush` langsung memanggil `ftruncate_file(file, start_file_size)` tanpa menulis ulang header lama (`saved_*`) ke offset 0. Header on-disk bisa menunjuk ke offset yang sudah terpotong (`file_size`).
  2. **Akumulasi `.swp` & spike serentak**: `put_locked` terus append ke `.swp` hingga Java memanggil `flush()`/`close()`. Jika region aktif lama, `.swp` bisa membengkak puluhan MB dan 16 bucket sekaligus dirty, menyebabkan spike CPU, RAM, dan durasi lock mutex saat save-all/shutdown.
  3. **Peak RAM belum minimal saat flush/decompress**:
     - `flush_locked` hanya memanggil `r.clear_clean_cache()` saat `!any_dirty`; bucket *clean* yang masih di cache tetap bertahan di RAM sepanjang loop flush.
     - Di `ensure_loaded_with`, buffer `comp: Vec<u8>` masih hidup sampai akhir fungsi padahal tidak dipakai lagi setelah `zstd_decompress(...)`.
  4. **Durabilitas `rename` pada compaction (`flush.rs:305-315`)**: `compact_locked` belum melakukan `fsync` pada parent directory setelah `rename_path(&tmp_path, &r.path)`.
- **Rencana Perbaikan**:
  1. **Safe header rollback**: Jika `pwrite_slice(file, &hdr, 0)` sempat dipanggil lalu gagal / `fsync_file(file)` gagal, tulis ulang header lama (`saved_offsets`, `saved_comp_lens`, `saved_raw_lens`) ke offset 0 dan `fsync` (best-effort) **sebelum** `ftruncate_file(file, start_file_size)`.
  2. **Auto-flush threshold pada `.swp`**: Di `put_locked`, setelah append selesai, cek `r.swap_size >= swp_flush_bytes()` (default `4_194_304` [4 MiB] atau `8_388_608` [8 MiB], configurable via `CANVAS_REGION_SWP_FLUSH_BYTES`, `0` untuk menonaktifkan). Jika terlewati, langsung jalankan `flush_locked(r)` agar flush tersebar merata (1–3 bucket per flush, durasi lock pendek).
  3. **Minimalkan peak RAM saat flush/load**:
     - Panggil `r.clear_clean_cache()` di awal `flush_locked` juga saat `any_dirty == true` (sebelum loop encode).
     - Panggil `drop(comp);` tepat setelah `zstd_decompress(...)` di `ensure_loaded_with`.
  4. **Durabilitas compaction**: Tambahkan helper `fsync_parent_dir(path: &str)` di `region/io.rs` dan panggil setelah `rename_path(&tmp_path, &r.path)` sukses di `compact_locked`.

### <a id="aud-17"></a>AUD-17 — Ekspansi & Modularisasi Test Suite (`Testing / Coverage`)

- **Lokasi**: `native/src/region/`, `native/src/noise/`, `native/src/nbt/`, `native/src/lib.rs`, `native/smoke/`
- **Masalah**:
  Test Rust saat ini masih menyatu di dalam `mod.rs` dengan skenario dasar (13 test), sedangkan beberapa jalur kritis pada server Folia/Canvas multi-thread dan kondisi crash belum ter-cover secara menyeluruh.
- **Rencana Struktur & Skenario Test**:
  Pindahkan dan perluas test ke file terpisah (`#[cfg(test)] mod tests;`) tanpa mengubah `crate-type = ["cdylib"]`:
  ```text
  native/src/
  ├── region/tests.rs   # lifecycle, .swp partial-write crash recovery, tombstone, all_in_swap, compaction, auto-flush, multi-thread stress
  ├── noise/tests.rs    # semua 15 opcode tape, RANGE_CHOICE & MUL(0.0) short-circuit, NaN/-0.0 parity, corrupt blobs, multi-thread slice_eval
  ├── nbt/tests.rs      # MUTF-8 2/3-byte & penolakan 4-byte, depth tepat 512 vs 513, overflow TAG_INT/LONG_ARRAY, corrupt slab
  └── ffi_tests.rs      # hostile FFI: null ptr, len=0/MAX, stale handle, double-close, isolasi trap antar panggilan
  ```
  - *(Opsional Java FFM)*: Tambah 1 smoke test `native/smoke/ConcurrentStreamSmoke.java` untuk menguji multi-thread FFM + `Cleaner` + `ThreadLocal` scratch dari sisi JVM.

### <a id="aud-18"></a>AUD-18 — Compaction Region 24/7, Observability Startup, & Polish Smoke (`Reliability / Ops`)

- **Lokasi**:
  - `native/src/region/flush.rs` (`flush_locked`, `compact_locked`)
  - `canvas-server/src/main/java/io/canvasmc/canvas/stream/NativeStreamLibrary.java` (`logStartupDiagnostics`)
  - `native/smoke/RegionStreamSmoke.java:238`
- **Masalah**:
  1. **Dead space pada region hidup 24/7**: `compact_locked` saat ini hanya dipanggil di `close_linear`. Pada region yang tetap terbuka berminggu-minggu (misal spawn `r.0.0.b_linear`), auto-flush berulang akan terus menumbuhkan dead space di disk sampai server restart.
  2. **Observability konfigurasi**: Startup log belum mencetak nilai aktif `CANVAS_REGION_ZSTD_LEVEL`, `CANVAS_REGION_ZSTD_WINDOW_LOG`, `CANVAS_REGION_CACHE_BYTES`, dan `CANVAS_REGION_SWP_FLUSH_BYTES`.
  3. **Assertion `RegionStreamSmoke.java:238`**: Saat ini baru mengecek `Files.size(oversizePath) < 512L`, belum memastikan `== masterBefore` agar regresi pertumbuhan master file saat `close()` gagal tertangkap.
- **Rencana Perbaikan**:
  1. Di akhir `flush_locked` (setelah header durable dan `.swp` ter-truncate bersih), jika `r.file_size > live * 2 + 4_194_304` (dead space >100% + 4 MiB — ambang longgar agar jarang jalan), jalankan `compact_locked(r)` lalu reopen `r.file` (simpan flag `sync` di `LinearRegion` untuk reopen; jika reopen gagal, kembalikan `CS_ERR_IO` dengan aman).
  2. Tampilkan nilai aktif konfigurasi `CANVAS_REGION_*` pada `NativeStreamLibrary.logStartupDiagnostics` (atau lewat helper/env summary) agar mudah diverifikasi saat boot.
  3. Perketat assertion di `RegionStreamSmoke.java:238` menggunakan `masterBefore` yang di-scope ke luar blok `try`.

### Checklist Follow-up

- [x] Fix `AUD-11`: Samakan tipe ABI `packed_pos_len` (`u32` di Rust atau `JAVA_LONG` di Java FFM).
- [x] Fix `AUD-12`: Gunakan `&mut [MaybeUninit<f64>]` dan `&mut [MaybeUninit<u32>]` untuk `regs` & `stack` di `cs_wg_slice_eval` / `eval_tape`.
- [x] Fix `AUD-13`: Pindahkan step `Rust unit tests` & `Rust clippy` di `.github/workflows/build.yml` setelah `Install Rust & Forge`.
- [x] Fix `AUD-14`: Pecah `region.rs`, `noise.rs`, dan `nbt.rs` ke struktur multi-file di atas + sentralisasi `CS_OK`/`CS_ERR_*` di `lib.rs`.
- [x] Fix `AUD-15`: Turunkan default `LINEAR_MAX_CACHE_BYTES`, tambah `ZSTD_CCtx_setPledgedSrcSize`, dan ekspos env var `CANVAS_REGION_ZSTD_LEVEL`, `CANVAS_REGION_ZSTD_WINDOW_LOG`, `CANVAS_REGION_CACHE_BYTES` (dengan clamp aman + unit test).
- [x] Fix `AUD-16`: Pulihkan header lama sebelum `ftruncate` saat rollback flush, tambah auto-flush `.swp` threshold (`CANVAS_REGION_SWP_FLUSH_BYTES`), panggil `clear_clean_cache()` di awal flush + `drop(comp)` setelah decompress, dan `fsync` parent dir setelah `rename` di `compact_locked` (+ unit test).
- [x] Fix `AUD-17`: Pindahkan & perluas test Rust ke `region/tests.rs`, `noise/tests.rs`, `nbt/tests.rs`, `ffi_tests.rs` (concurrency, crash recovery, MUTF-8/NBT, noise tape opcodes, hostile FFI) + opsional `ConcurrentStreamSmoke.java`.
- [x] Fix `AUD-18`: Compaction otomatis di `flush_locked` untuk region 24/7 (`> live * 2 + 4 MiB`), tampilkan konfigurasi aktif `CANVAS_REGION_*` di startup log, dan perketat assertion `masterBefore` di `RegionStreamSmoke.java`.
- [x] Verifikasi ulang: `cargo test --offline`, `native/build.sh`, dan smoke test Java.

---

## Keputusan & Jawaban Audit untuk Pekerja (Q1–Q35)

> **Status implementasi**: Keputusan kode (Q5 ABI v2, Q8 torn-tail truncate, Q10 `.tmp` cleanup, Q15 `pwritev`, Q17 `allow_compact`, Q21 cap raw 64 MiB, Q22/Q28 cache 1 MiB + LRU + global 256 MiB, Q30 config `nativeStream` di canvas-server.yml + env override, Q32 `cs_region_stats`, Q34 feature-gating `region/noise/nbt/experimental-worldgen`) sudah dikerjakan; keputusan perilaku/no-op (Q12–14, Q16, Q18, Q20, Q23–25, Q27) dikonfirmasi sesuai kode berjalan; kualifikasi manual (Q6 fuzz 15m/target, Q7 power-loss, Q31 kill-loop 100×/soak 2–4 jam) tetap checklist rilis, bukan gate CI.
>
> Semua angka di bawah adalah **keputusan baseline target** untuk server produksi Folia/Canvas (multi-region, Linux x64/arm64, SSD/NVMe) dengan prioritas: **stabil > RAM terkendali > CPU ringan > ukuran disk kecil**.

### A. Target & Batasan Global

1. **Region terbuka tipikal & worst-case**:
   - **Tipikal**: `100–256` region terbuka (mengikuti `RegionFileCache` cap vanilla/Paper ~256 per dimensi).
   - **Worst-case** (multi-dimensi + banyak player tersebar): **`512–1.024` region**.
   - **Keputusan**: Cap per-region (`1 MiB`) masih aman untuk ≤256 region, tetapi untuk worst-case 1.024 region harus ada **budget RAM global** (target: **total native bucket cache ≤ `256 MiB`**; idealnya `128 MiB` untuk server ≤8 GiB RAM, `256 MiB` untuk server ≥16 GiB RAM).
2. **Budget RAM proses total & porsi native cache**:
   - **Target server**: total proses `8–16 GiB` (mis. `-Xmx6G`–`12G` + `2–4 GiB` headroom OS/off-heap/native).
   - **Porsi native layer**: total off-heap `libcanvas_stream` (bucket cache + TLS Zstd + noise banks/tapes) **≤ `256–384 MiB`**, dengan porsi bucket cache **≤ `192–256 MiB`**.
3. **Latency budget save chunk & auto-flush**:
   - **Target p99 `cs_region_put` (normal)**: **≤ `0.5 ms`** (tanpa `O_DSYNC`), **≤ `5 ms`** (dengan `O_DSYNC` di NVMe).
   - **Target p99 flush**: **≤ `25 ms`** per region.
   - **Keputusan auto-flush `4 MiB`**: Boleh tetap inline di `put_locked` **karena** di Paper/Folia `RegionFile.write()` sudah berjalan di **region I/O worker thread** (bukan tick thread utama). Syaratnya: threshold default tetap `4 MiB` (hanya flush 1–3 bucket, ~3–15 ms) dan **tidak** menjalankan compaction di dalam auto-flush (lihat Q17).
4. **Hardware target baseline**:
   - **CPU**: `4–16` vCPU/core (x86_64 AVX2 / arm64 NEON).
   - **Storage**: **NVMe / SATA SSD** (asumsi server Minecraft modern). Untuk HDD (edge case), operator wajib `sync-chunk-writes=false` di `server.properties`.

### B. Stabilitas & Correctness

5. **ABI versioning (`cs_noise_abi_version`)**:
   - **Keputusan**: **YA, bump `cs_noise_abi_version` ke `2`**. Wajib cek `cs_noise_abi_version == 2` di `NoiseNative` **dan** `DivineWorldgenNative` agar override `-Dcanvas.stream.library` lama ditolak secara eksplisit saat startup (bukan crash di runtime).
6. **Fuzzing parser blob (bank / program / NBT wire)**:
   - **Keputusan**: **Unit test cukup untuk CI harian**, tetapi **wajib jalankan `cargo-fuzz` minimal `15 menit` per target (`parse_bank`, `parse_program`, `validate_wire`, `ensure_loaded`) sebelum tag rilis mayor** (tidak perlu jadi gate setiap commit).
7. **Simulasi power-loss (`dm-flakey`)**:
   - **Keputusan**: **Tidak wajib di CI** (butuh root/kernel module), cukup jadi **manual release-qualification test 1× sebelum rilis mayor**. Yang wajib di CI adalah fault-injection unit test (simulasi `pwrite`/`fsync` error & `.swp` terpotong).
8. **`.swp` dengan torn tail record di `replay_swap`**:
   - **Temuan nyata**: Jika `replay_swap` berhenti di `pos < size` dan tidak men-truncate `.swp`, lalu `put_locked` menulis record baru yang *lebih pendek* dari sisa torn record lalu crash sebelum flush, `replay_swap` berikutnya akan membaca sisa byte lama di belakang record baru (risiko false magic `SWP1` / korup).
   - **Keputusan**: **Wajib panggil `ftruncate_file(swap_file, pos)` di akhir `replay_swap` bila `pos < size`** (diikuti `fsync_file(swap_file)` best-effort).
9. **Read-back verification setelah header rollback**:
   - **Keputusan**: **Tidak perlu read-back**. `pwrite` header lama + `fsync` sebelum `ftruncate` sudah cukup (jika disk sedang gagal I/O, read-back pun bisa ikut gagal atau membaca page cache). Yang terpenting `.swp` tetap utuh dan `r.offsets` kembali ke `saved_*`.
10. **File `.tmp` sisa compaction yang gagal**:
    - **Keputusan**: **Bersihkan saat `open_linear_impl`** dengan `unlink_quiet(&format!("{}.tmp", path))` sebelum membuka/replay. Murah (1 syscall) dan mencegah `.tmp` yatim menumpuk.
11. **Dukungan Windows**:
    - **Keputusan**: **Resmi Unix-only (Linux/macOS)**. Hapus branch `windows` / `.dll` yang menyesatkan di `NativeStreamLibrary.java` dan kembalikan pesan error eksplisit `"unsupported OS: windows (Unix-only)"`. Jangan setengah-setengah mendukung Windows.
12. **`libzstd` dynamic vs static**:
    - **Keputusan**: **Tetap dynamic `dlopen` dari sistem** untuk sekarang (menjaga binary `.so` super kecil ~150 KiB, tanpa build C toolchain tambahan, fail-fast saat open sudah rapi). Pertimbangkan static link `zstd-sys` **hanya** jika banyak laporan user distro minimal tanpa `libzstd1`.

### C. CPU & Latensi Hot Path

13. **Granularitas lock per region (`Mutex<LinearRegion>`)**:
    - **Keputusan**: **Pertahankan 1 `Mutex<LinearRegion>` per file**. Di Paper/Folia, akses ke satu `RegionFile` sudah diserialisasi oleh I/O thread/lock per-region di sisi Java; memecah lock per-bucket menambah kompleksitas tinggi (koordinasi `file_size`, `swap_size`, `header`) dengan gain kecil.
14. **Contention `RwLock<HashMap>` global**:
    - **Keputusan**: **Jangan dioptimasi lebih lanjut tanpa data profiling (`perf` / JFR)**. `RwLock` sudah menghilangkan bottleneck eksklusif `Mutex`. Ukur dulu di load test ≥8 thread sebelum mempertimbangkan sharded table.
15. **`2× pwrite` di `put_locked`**:
    - **Keputusan**: **Cukup gabungkan header + payload dalam 1× `pwritev` (vectored I/O)** untuk memotong 50% syscall tanpa copy memori dan tanpa menambah kompleksitas write-buffer in-memory (yang merusak crash-safety `.swp`).
16. **Kebijakan `O_DSYNC` (`sync` flag)**:
    - **Keputusan**: **Ikuti `server.properties` (`sync-chunk-writes`) seperti vanilla** — diteruskan lewat parameter `sync` pada `RegionFile`. Default server produksi direkomendasikan `sync-chunk-writes=false` (mengandalkan `fsync` saat `flush()`), sementara `true` tersedia untuk operator yang memilih durability per-chunk.
17. **Waktu eksekusi auto-compaction**:
    - **Keputusan**: **Jangan jalankan compaction di dalam auto-flush `put_locked`!** Pisahkan flag `allow_compact: bool`:
      - Auto-flush di `put_locked` → `allow_compact = false` (harus cepat, zero write-amp tambahan).
      - Explicit `cs_region_flush` (save-all) atau `cs_region_close` → `allow_compact = true`.
18. **Threshold auto-flush `4 MiB` total `.swp`**:
    - **Keputusan**: **Tetap berbasis total `r.swap_size >= 4 MiB`**. Karena `.swp` hanya punya satu pointer append dan harus di-truncate menyeluruh setelah semua dirty bucket ter-commit, flush parsial per bucket tidak bisa men-truncate `.swp`. Ambang `4 MiB` sudah sederhana dan efektif.
19. **Java `NoiseNative.evalSlice` copy `flatCaches`**:
    - **Keputusan**: **Sudah optimal** (identity-cache `WeakReference<double[][]>` hanya menyalin sekali per chunk, bukan per slice). **Ya**, audit berikutnya sebaiknya juga menyentuh sisi Java (terutama cap ukuran `NoiseNative.Scratch` agar tidak menahan peak selamanya).
20. **Bit-exact parity pada noise**:
    - **Keputusan**: **Mutlak bit-exact selamanya**. Minecraft worldgen sangat sensitif terhadap perbedaan 1 ULP (bisa mengubah batas biome/gua/struktur antar seed). Jangan tambahkan jalur non-parity.

### D. RAM

21. **Cap raw bucket `256 MiB`**:
    - **Keputusan**: **Turunkan default cap ke `64 MiB`** (64 chunk × rata-rata 100 KiB = ~6.4 MiB; bahkan 64 chunk NBT sangat padat jarang lewat 32–48 MiB). Pertahankan tetap bisa dioverride jika perlu, tapi `64 MiB` jauh lebih aman melawan file korup / OOM spike daripada `256 MiB`.
22. **Eviction cache (`clear-all` vs LRU)**:
    - **Keputusan**: **Ganti ke LRU ringan (per-region atau global)** jika memakai budget RAM global (Q1). Untuk tahap cepat, simpan `last_used: [u64; 16]` (16 bucket saja — O(16) scan tanpa heap allocation!) dan evict bucket *clean* tertua satu per satu sampai `cached_bytes <= cap`, bukan wipe seluruh bucket clean sekaligus.
23. **TLS `Encoder` / `DStream` per thread**:
    - **Keputusan**: **Tetap TLS**. I/O worker pool Paper/Folia jumlahnya kecil & tetap (`2–8` thread), jadi total RAM TLS hanya `~4–12 MiB` total proses. Pooling lintas thread justru menambah lock contention.
24. **Bucket yang baru di-flush (`bucket_data`)**:
    - **Keputusan**: **Langsung buang (`unload_bucket`) seperti sekarang**. Chunk yang baru saja di-flush biasanya sedang unload/save, bukan hot-read; membuangnya menjaga RSS tetap rendah.
25. **Cap handle di registry `Bank` / `Program`**:
    - **Keputusan**: **Tidak perlu hard cap** (lifecycle sudah dijaga `Cleaner` + `ReentrantReadWriteLock` di Java, dan jumlah `RandomState` per server sangat kecil: 1 per dimensi). Cukup log warning di Java jika `Bank.create` gagal.
26. **Monitoring RSS native**:
    - **Keputusan**: **Cukup startup log + 1 export ringan `cs_region_stats`** (lihat Q32) daripada parsing `/proc/self/status` dari dalam Rust. RSS proses bisa dibaca langsung dari OS / JFR / Spark.

### E. Tuning yang Belum Punya Angka

27. **Preset Zstd default resmi**:
    - **Keputusan**: **Balanced (`level = 1`, `windowLog = 18`) tetap default resmi**. Ultra-Light (`level = -1`, `windowLog = 17`) disediakan sebagai preset opsional via env/config. Wajib jalankan microbench di hardware target (ukur ms/flush + rasio kompresi pada 1 region nyata) saat rilis untuk memvalidasi angka.
28. **`CANVAS_REGION_CACHE_BYTES` default**:
    - **Keputusan**: **Turunkan default per-region ke `1 MiB` (`1_048_576`)** + tambahkan **eviction LRU per-bucket** (Q22) dan **cap global `256 MiB`** (via `AtomicUsize` counter total cached bytes lintas semua `LinearRegion`). Dengan begitu 500–1.000 region tetap terkunci ≤ `256 MiB`!
29. **Threshold compaction `live * 2 + 4 MiB`**:
    - **Keputusan**: **Setuju pertahankan `live * 2 + 4 MiB` untuk `cs_region_flush` (explicit)** dan **`live + live / 4 + 1 MiB` untuk `cs_region_close`**, dengan syarat Q17 (tidak jalan saat auto-flush `put_locked`). Angka ini mencegah write-amp berlebihan sambil membatasi bloat file 24/7 maksimal ~2× ukuran live.
30. **Env var vs `canvas-server.yml`**:
    - **Keputusan**: **Env var tetap didukung sebagai override**, dan untuk rilis produksi **ekspos juga di `canvas-server.yml`** (diteruskan saat init / sebelum open pertama) serta tampilkan di `/canvas` diagnostics agar discoverable oleh operator server.

### F. Testing & Observability untuk Rilis

31. **Kriteria terukur "stabil untuk rilis"**:
    - `cargo test --offline` **100% pass** (termasuk multi-thread stress & crash recovery).
    - Semua smoke test Java **100% pass** pada binary release.
    - **Kill-loop test**: `100` iterasi random write + `SIGKILL` + reopen + verifikasi integritas data = **0 korupsi**.
    - **Soak test**: `2–4 jam` server aktif (worldgen + chunk save/unload berulang) dengan RSS native stabil (tidak naik terus / no leak).
    - **Fuzzing** (`parse_bank`, `parse_program`, `validate_wire`, `ensure_loaded`): `15 menit` per target = **0 crash/panic**.
    - **Sign-off**: Maintainer repo (`vanes430`) setelah semua angka di atas hijau.
32. **Metrics runtime**:
    - **Keputusan**: Tambahkan **1 fungsi ringan `cs_region_stats`** (atomic counters tanpa lock: total flush, total compaction, total cache eviction, total bytes cached global, max flush duration µs) untuk diekspos ke `/canvas` diagnostics atau Spark/JMX. Tidak perlu histogram berat di dalam Rust.
33. **Benchmark regresi di CI**:
    - **Keputusan**: **Advisory saja** (`continue-on-error: true`). Runner GitHub Actions (`ubuntu-latest`) punya jitter CPU tinggi sehingga gate ketat akan sering false-fail.
34. **Surface mati (`cs_wg_*_batch`, `nbt`, `CanvasStreamAbi`)**:
    - **Keputusan**: **Pertahankan di repo tapi pisahkan dengan Cargo feature** (mis. `default = ["region", "noise"]`, feature opsional `"nbt"` dan `"experimental-worldgen"` untuk smoke/parity test). Dengan begitu binary rilis produksi tetap ramping, attack surface minimal, tapi kode parity tetap terjaga dan dites di CI dengan `--all-features`.
35. **Top 3 Perbaikan Berikutnya (Dampak Terbesar ke Stabilitas / CPU / RAM)**:
    1. **Stabilitas (Critical)**: **Bump `cs_noise_abi_version` ke `2`** (Q5) + **`ftruncate` torn tail di `replay_swap`** (Q8) + **hapus `.tmp` yatim saat open** (Q10) + **pisahkan `allow_compact` agar auto-flush tidak memicu compaction** (Q17).
    2. **RAM (High)**: **Global cache budget `≤ 256 MiB` (`AtomicUsize`) + default per-region `1 MiB` + LRU eviction per-bucket** (Q1, Q22, Q28) + turunkan `LINEAR_MAX_RAW_BUCKET` ke `64 MiB` (Q21).
    3. **CPU / I/O (Medium)**: **Gabungkan `2× pwrite` di `put_locked` menjadi `1× pwritev`** (Q15) + **Cargo feature-gating surface belum terpakai** (Q34) + **`cs_region_stats` atomic counters** (Q32).
