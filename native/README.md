# Native stream layer (Rust + Forge)

ZenCanvas-Rust's native layer is written in **Rust** and built with
[Forge](https://github.com/0xtlt/forge) (`forge build --release`), producing one cdylib,
`libcanvas_stream` (`canvas_stream`), called from Java 25 through Panama FFM.

## 1. B_LINEAR region storage (hardcoded)

`src/region.rs` implements the only native region format:

- `r.X.Z.b_linear`: 512-byte `BLIN` v1 header, 16 buckets x 64 chunks, Zstd-compressed buckets
  (checksum enabled, `window_log=18`).
- Writes stage raw NBT payloads in `r.X.Z.b_linear.swp` (journaled records), replayed on next open
  after an unclean shutdown. `flush`/`close` compress dirty buckets and compact dead blobs; the swap
  is removed after a clean close.
- Buckets larger than 256 MiB uncompressed are rejected at flush before any master write; failed
  flushes and failed closes preserve the `.swp` journal.
- Flush tuning via env vars (clamped, cached at first use): `CANVAS_REGION_ZSTD_LEVEL` (default -1, -5..=9),
  `CANVAS_REGION_ZSTD_WINDOW_LOG` (default 17, 15..=20), `CANVAS_REGION_CACHE_BYTES` (default 1 MiB, 0..=16 MiB; global cache cap 256 MiB),
  `CANVAS_REGION_SWP_FLUSH_BYTES` (default 4 MiB, 0 disables auto-flush of the journal in `cs_region_put`).
- Java is format-blind: `RegionFile` exchanges raw NBT streams and `RegionFileStorage` uses
  `.b_linear` unconditionally. There is no Anvil engine, no zlib codec, and no format flag in the
  native library.
- ABI (region v2): `cs_region_abi_version`, `cs_region_open_linear`, `cs_region_close`,
  `cs_region_get`, `cs_region_put`, `cs_region_clear`, `cs_region_has`, `cs_region_exists`,
  `cs_region_flush`, `cs_region_recover`, `cs_region_file_exists`. Region ABI v2 requires
  `cs_region_recover`; v1 `-Dcanvas.stream.library` overrides without it are rejected with an ABI
  mismatch. Handle-table lifecycle is checked, so stale handles after close fail cleanly.

## 2. Native MC 26.1.2 noise & density-slice tape evaluator

`src/noise.rs` exports `cs_noise_*` / `cs_wg_*`: immutable noise bank, compiled density tape,
one-call slice evaluation with lazy per-Y memoization, DAG sharing, `RANGE_CHOICE` short-circuit
and zero allocation during eval, plus DivineMC-inspired worldgen math exports
(`cs_wg_biome_access_sample`, `cs_wg_biome_access_batch`, `cs_wg_aquifer_refresh_dist`,
`cs_wg_biome_search_tree_calc_args`). All noise math is bit-exact `f64` against Java.

Native noise is always enabled when `libcanvas_stream` is loaded.

## 3. Native CNBT slab codec

`src/nbt.rs` exports `cs_nbt_abi_version`, `cs_nbt_decode`, and `cs_nbt_encode` (zero native
allocation, caller-owned flat slab, modified UTF-8 validation, max depth 512).

## Layout / build

- `Cargo.toml` — Rust crate `canvas_stream` (`cdylib`)
- `src/region.rs`, `src/noise.rs`, `src/nbt.rs` — native implementations
- `smoke/RegionStreamSmoke.java`, `smoke/NoiseParitySmoke.java`, `smoke/NbtStreamSmoke.java`,
  `smoke/DivineWorldgenSmoke.java` — CI smoke/parity tests
- `build.sh` — `forge build --release`

Needs Forge (`https://github.com/0xtlt/forge`, default `~/.forge/bin/forge` or `FORGE_BIN`; if
Forge is absent the script falls back to plain `cargo build --release`) and a
C linker (`clang`/`lld` recommended). The runtime loads the system `libzstd.so.1`
(`libzstd.1.dylib` on macOS) for B_LINEAR bucket compression.

Supported targets are **Linux and macOS (Unix)** only: the region layer uses Unix
`pread`/`pwrite`/`O_DSYNC` and `dlopen`. Windows builds are rejected by `native/build.sh`.

```sh
bash native/build.sh /tmp/canvas-native
./gradlew createPaperclipJar --offline
```
