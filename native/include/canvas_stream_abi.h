/*
 * canvas_stream_abi.h — minimal C ABI for ZenCanvas-Rust's native stream layer:
 *   - Rust-native B_LINEAR region streaming (hardcoded, .b_linear + .swp journal)
 *   - MC 26.1.2 double-precision noise & density-slice tape evaluator
 *
 * Java calls these symbols through Panama FFM (java.lang.foreign).
 * Layout/rule changes require bumping the relevant ABI version.
 */
#ifndef CANVAS_STREAM_ABI_H
#define CANVAS_STREAM_ABI_H

#include <stddef.h>
#include <stdint.h>

#if defined(_WIN32)
#define CS_EXPORT __declspec(dllexport)
#else
#define CS_EXPORT __attribute__((visibility("default")))
#endif

#ifdef __cplusplus
extern "C" {
#endif

#define CS_ABI_VERSION 1u

enum cs_status {
    CS_OK              =  0,
    CS_ERR_INVALID_ARG = -1,
    CS_ERR_IO          = -2,
    CS_ERR_CORRUPT     = -3,
    CS_ERR_TRUNCATED   = -4,
    CS_ERR_CHECKSUM    = -5,
    CS_ERR_DICTIONARY  = -6,
    CS_ERR_TOO_LARGE   = -7,
    CS_ERR_INTERNAL    = -8,
    CS_ERR_NOT_FOUND   = -9
};

/* ---- Native B_LINEAR region streaming ---- */
/* v2 adds cs_region_recover(); v1 library overrides missing it are rejected as ABI mismatch. */
#define CS_REGION_ABI_VERSION 2u

CS_EXPORT uint32_t cs_region_abi_version(void);

/*
 * Opens/creates the Rust-native B_LINEAR single-file region (<path>, usually
 * r.X.Z.b_linear). Returns a bit-63-tagged opaque handle (0 on failure). Writes are
 * staged in the .swp journal and compressed into buckets on flush/close. The handle
 * works with cs_region_close/get/put/clear/has/exists/flush; cs_region_file_exists
 * stats a path without opening it.
 */
CS_EXPORT uint64_t cs_region_open_linear(const char *path, const char *folder, int sync, int version_id);
CS_EXPORT int cs_region_close(uint64_t handle);

/*
 * Reads a chunk record. out receives the raw NBT payload; out_version receives the
 * compression id (always 3/none for B_LINEAR records); out_external is always 0.
 * Call with out == NULL / out_cap == 0 (or a small buffer) to learn the required
 * size: CS_ERR_TOO_LARGE with *out_len set.
 * Returns CS_ERR_NOT_FOUND when the chunk is absent or empty.
 */
CS_EXPORT int cs_region_get(uint64_t handle, int32_t x, int32_t z,
                            uint8_t *out, size_t out_cap, size_t *out_len,
                            uint8_t *out_version, int *out_external);

/* Writes a full 5-byte+payload record into the B_LINEAR journal/bucket state. */
CS_EXPORT int cs_region_put(uint64_t handle, int32_t x, int32_t z,
                            const uint8_t *data, size_t len);

CS_EXPORT int cs_region_clear(uint64_t handle, int32_t x, int32_t z);
CS_EXPORT int cs_region_has(uint64_t handle, int32_t x, int32_t z);
CS_EXPORT int cs_region_exists(uint64_t handle, int32_t x, int32_t z);
CS_EXPORT int cs_region_flush(uint64_t handle);
/*
 * Recover a slot left TAKEN by a trapped scoped lease. MUST be called on the same native
 * thread that observed the trap, before returning the error to callers. Publishes a poison
 * IDLE state (or retires it when retire != 0) so other threads can close/retire it later.
 * Returns CS_OK if the handle was TAKEN and recovered, CS_ERR_INVALID_ARG otherwise.
 */
CS_EXPORT int cs_region_recover(uint64_t handle, int retire);

/* stat() without opening the region file; 1 if the path exists, 0 otherwise. */
CS_EXPORT int cs_region_file_exists(const char *path);

/* ---- Native MC 26.1.2 noise & density-slice tape evaluator ----
 *
 * Bit-exact double-precision ports of ImprovedNoise, PerlinNoise, NormalNoise,
 * BlendedNoise, Mth helpers and the DensityFunctions tape ops below. Compiled without
 * fast-math, FMA contraction or vectorization; no allocation happens during eval.
 * Banks and programs are immutable after creation and safe to share across threads.
 */
#define CS_NOISE_ABI_VERSION 1u

CS_EXPORT uint32_t cs_noise_abi_version(void);

/*
 * Immutable bank of MC noise objects. `blob` is little-endian; see "Noise bank blob"
 * below. Returns an opaque handle, or 0 if the blob is malformed. Banks are immutable
 * after creation and may be shared across threads.
 */
CS_EXPORT uint64_t cs_noise_bank_create(const uint8_t *blob, size_t blob_len);
CS_EXPORT void     cs_noise_bank_destroy(uint64_t bank);

/*
 * Immutable post-order density tape program. `blob` is little-endian; see "Tape program
 * blob" below. Returns an opaque handle, or 0 if the blob is malformed. Programs are
 * immutable after creation and may be shared across threads.
 */
CS_EXPORT uint64_t cs_wg_program_create(const uint8_t *blob, size_t blob_len);
CS_EXPORT void     cs_wg_program_destroy(uint64_t program);

/*
 * Scratch bytes required by cs_wg_slice_eval for `program` (0 for an invalid handle).
 * The returned size includes alignment padding; the buffer need not be 8-byte aligned.
 */
CS_EXPORT size_t   cs_wg_program_scratch_bytes(uint64_t program);

/*
 * Evaluates `program` on a vertical density slice: blockX/blockZ fixed, blockY =
 * y0 + yi*dy for yi in [0, n), writing n results to out[0..n).
 *
 * FlatCache: `flatCaches` holds flatCount caches, each flatSize*flatSize doubles laid out
 * exactly like NoiseChunk.FlatCache.values[x + z*flatSize], where
 * x = (blockX >> 2) - firstNoiseX, z = (blockZ >> 2) - firstNoiseZ, and
 * flatSize = noiseSizeXZ + 1. Out-of-range flatIdx / localX / localZ, missing bank ids,
 * and insufficient scratch return an error so Java can fall back to its own evaluator.
 *
 * (The cache read is flatCaches[flatIdx*flatSize*flatSize + x + z*flatSize].)
 *
 * No allocation is performed. `scratch` is caller-owned, must be at least
 * cs_wg_program_scratch_bytes(program) bytes, and may be reused across calls.
 * Returns CS_OK, CS_ERR_INVALID_ARG, CS_ERR_NOT_FOUND, CS_ERR_TOO_LARGE, or CS_ERR_CORRUPT.
 */
CS_EXPORT int cs_wg_slice_eval(uint64_t bank, uint64_t program,
                               const double *flatCaches, uint32_t flatCount, uint32_t flatSize,
                               int32_t firstNoiseX, int32_t firstNoiseZ,
                               int32_t blockX, int32_t blockZ,
                               int32_t y0, int32_t dy,
                               double *out, uint32_t n,
                               void *scratch, size_t scratchBytes);

/* Raw batch helpers (bit-exact ports of the MC Java noise methods). No allocation. */
CS_EXPORT int cs_wg_improved_batch(uint64_t bank, uint32_t id,
                                   const double *x, const double *y, const double *z,
                                   const double *yScale, const double *yFudge,
                                   double *out, size_t n);
CS_EXPORT int cs_wg_perlin_batch(uint64_t bank, uint32_t id,
                                 const double *x, const double *y, const double *z,
                                 double *out, size_t n);
CS_EXPORT int cs_wg_normal_batch(uint64_t bank, uint32_t id,
                                 const double *x, const double *y, const double *z,
                                 double *out, size_t n);
CS_EXPORT int cs_wg_blended_batch(uint64_t bank, uint32_t id,
                                  const double *blockX, const double *blockY, const double *blockZ,
                                  double *out, size_t n);

#define CS_NOISE_BANK_MAGIC    0x424E5343u /* bytes 'C','S','N','B' little-endian */
#define CS_NOISE_BANK_VERSION  1u
#define CS_WG_PROGRAM_MAGIC    0x47575343u /* bytes 'C','S','W','G' little-endian */
#define CS_WG_PROGRAM_VERSION  1u

enum cs_wg_opcode {
    CS_WG_OP_CONST              = 1,
    CS_WG_OP_Y_CLAMPED_GRADIENT = 2,
    CS_WG_OP_FLAT_CACHE         = 3,
    CS_WG_OP_ADD                = 4,
    CS_WG_OP_MUL                = 5,
    CS_WG_OP_MIN                = 6,
    CS_WG_OP_MAX                = 7,
    CS_WG_OP_MUL_IMM            = 8,
    CS_WG_OP_ADD_IMM            = 9,
    CS_WG_OP_CLAMP              = 10,
    CS_WG_OP_MAPPED             = 11,
    CS_WG_OP_RANGE_CHOICE       = 12,
    CS_WG_OP_NOISE              = 13,
    CS_WG_OP_WEIRD_SCALED       = 14,
    CS_WG_OP_BLENDED            = 15
};

enum cs_wg_mapped_type {
    CS_WG_MAP_ABS              = 0,
    CS_WG_MAP_SQUARE           = 1,
    CS_WG_MAP_CUBE             = 2,
    CS_WG_MAP_HALF_NEGATIVE    = 3,
    CS_WG_MAP_QUARTER_NEGATIVE = 4,
    CS_WG_MAP_INVERT           = 5,
    CS_WG_MAP_SQUEEZE          = 6
};

enum cs_wg_rarity_type {
    CS_WG_RARITY_TYPE1 = 0, /* 3D spaghetti rarity: 0.75 / 1.0 / 1.5 / 2.0 */
    CS_WG_RARITY_TYPE2 = 1  /* 2D spaghetti rarity: 0.5 / 0.75 / 1.0 / 2.0 / 3.0 */
};

/*
 * Noise bank blob (all integers/f64 little-endian, no padding):
 *   u32 magic = CS_NOISE_BANK_MAGIC
 *   u32 version = CS_NOISE_BANK_VERSION
 *   u32 improvedCount, u32 perlinCount, u32 normalCount, u32 blendedCount
 *   improved[improvedCount]:
 *     f64 xo, f64 yo, f64 zo, u8 p[256]  (Java byte[] p; only p[i] & 0xFF is used)
 *   perlin[perlinCount]:
 *     f64 lowestFreqInputFactor  (Math.pow(2.0, -zeroOctaveIndex), zeroOctaveIndex = -firstOctave)
 *     f64 lowestFreqValueFactor  (Math.pow(2.0, octaves-1) / (Math.pow(2.0, octaves) - 1.0))
 *     u32 octaves
 *     repeat octaves times:
 *       f64 amplitude            (PerlinNoise.amplitudes[o])
 *       u8 hasNoise              (1 iff PerlinNoise.noiseLevels[o] != null, else 0)
 *       if hasNoise == 1: ImprovedNoise entry (xo, yo, zo, p[256])
 *   normal[normalCount]:
 *     f64 valueFactor            (0.16666666666666666 / expectedDeviation(maxOctave-minOctave),
 *                                 exact double computed by NormalNoise's constructor)
 *     PerlinNoise first
 *     PerlinNoise second
 *   blended[blendedCount]:
 *     f64 xzScale, f64 yScale, f64 xzFactor, f64 yFactor, f64 smearScaleMultiplier
 *     PerlinNoise minLimitNoise  (requires octaves >= 16)
 *     PerlinNoise maxLimitNoise  (requires octaves >= 16)
 *     PerlinNoise mainNoise      (requires octaves >= 8)
 * No trailing bytes are allowed. BlendedNoise computes xzMultiplier = 684.412*xzScale and
 * yMultiplier = 684.412*yScale exactly as the Java constructor.
 *
 * Tape program blob (all integers/f64 little-endian, no padding):
 *   u32 magic = CS_WG_PROGRAM_MAGIC
 *   u32 version = CS_WG_PROGRAM_VERSION
 *   u32 nodeCount
 *   u32 outputNode             (must be < nodeCount)
 *   nodeCount node records in post-order; every referenced child index must be < the
 *   node's own index.
 * Node record: u8 opcode followed by payload:
 *   1  CONST               f64 imm
 *   2  Y_CLAMPED_GRADIENT  i32 fromY, i32 toY, f64 fromValue, f64 toValue
 *   3  FLAT_CACHE          u32 flatIdx
 *   4  ADD                 u32 a, u32 b
 *   5  MUL                 u32 a, u32 b
 *   6  MIN                 u32 a, u32 b
 *   7  MAX                 u32 a, u32 b
 *   8  MUL_IMM             u32 a, f64 imm
 *   9  ADD_IMM             u32 a, f64 imm
 *   10 CLAMP               u32 a, f64 min, f64 max
 *   11 MAPPED              u32 a, u8 subtype (enum cs_wg_mapped_type)
 *   12 RANGE_CHOICE        u32 a(input), u32 b(inRange), u32 c(outOfRange),
 *                          f64 minInclusive, f64 maxExclusive
 *   13 NOISE               u32 normalId, f64 xzScale, f64 yScale
 *   14 WEIRD_SCALED        u32 a(input), u32 normalId, u32 rarityType (enum cs_wg_rarity_type)
 *   15 BLENDED             u32 blendedId
 * No trailing bytes are allowed.
 *
 * Evaluation is lazy and memoized per Y point: each node is computed at most once per y,
 * so post-order DAG sharing covers CacheOnce / identical subgraphs. RANGE_CHOICE
 * evaluates its input and only the chosen branch (inRange iff
 * minInclusive <= input < maxExclusive). Semantics:
 *   ADD        a + b
 *   MUL        Java Ap2.MUL: a == 0.0 ? 0.0 : a * b (a == 0.0 matches +-0.0, yields +0.0,
 *              and b is not evaluated when a == 0.0)
 *   MIN / MAX  Java Math.min / Math.max (NaN propagation, -0.0/+0.0 ordering)
 *   MUL_IMM    Java MulOrAdd.transform: a * imm (no zero shortcut)
 *   ADD_IMM    Java MulOrAdd.transform: a + imm
 *   CLAMP      Mth.clamp(a, min, max) = a < min ? min : Math.min(a, max)
 *   MAPPED     Mapped.transform: ABS=Math.abs, SQUARE=a*a, CUBE=a*a*a,
 *              HALF_NEGATIVE=a>0?a:a*0.5, QUARTER_NEGATIVE=a>0?a:a*0.25,
 *              INVERT=1.0/a, SQUEEZE=(c=clamp(a,-1,1); c/2 - c*c*c/24)
 *   Y_CLAMPED  Mth.clampedMap(blockY, fromY, toY, fromValue, toValue)
 *   FLAT_CACHE FlatCache.values[((blockX>>2) - firstNoiseX) + ((blockZ>>2) - firstNoiseZ)*flatSize]
 *   NOISE      normal[id].getValue(blockX*xzScale, blockY*yScale, blockZ*xzScale)
 *   WEIRD      rarity(input) * Math.abs(normal[id].getValue(blockX/rarity, blockY/rarity,
 *              blockZ/rarity)); TYPE1/TYPE2 rarity thresholds are those of
 *              NoiseRouterData.QuantizedSpaghettiRarity.getSpaghettiRarity3D/2D
 *   BLENDED    blended[id].compute(blockX, blockY, blockZ)
 * A null NoiseHolder (noise == null) lowers to CONST 0.0. BlendDensity with Blender.EMPTY,
 * CacheOnce and NoiseInterpolator roots are lowering-time concerns (identity / DAG sharing).
 */

/* NBT slab codec ABI (zero native allocation, caller-owned flat slab). */
#define CS_NBT_ABI_VERSION 1u

CS_EXPORT uint32_t cs_nbt_abi_version(void);
CS_EXPORT int cs_nbt_decode(const uint8_t *wire, size_t wire_len,
                            uint32_t flags,
                            uint8_t *slab, size_t slab_cap,
                            size_t *slab_len,
                            uint32_t *root_type,
                            uint32_t *tag_count);
CS_EXPORT int cs_nbt_encode(const uint8_t *slab, size_t slab_len,
                            uint8_t *wire, size_t wire_cap,
                            size_t *wire_len);

/* DivineMC-inspired worldgen math exports (Rust native). */
CS_EXPORT uint32_t cs_wg_biome_access_sample(int64_t seed, int32_t x, int32_t y, int32_t z);
CS_EXPORT int32_t  cs_wg_biome_access_batch(int64_t seed, const int32_t *xs, const int32_t *ys,
                                            const int32_t *zs, uint32_t *out, uint64_t n);
CS_EXPORT int32_t  cs_wg_aquifer_refresh_dist(const uint16_t *packed_pos, uint32_t *res,
                                              int32_t start_x, int32_t start_y, int32_t start_z,
                                              int32_t size_x, int32_t size_z,
                                              int32_t x, int32_t y, int32_t z);
CS_EXPORT uint32_t cs_wg_biome_search_tree_calc_args(const uint8_t *nodes, uint32_t nodes_c,
                                                     uint32_t tree_depth,
                                                     int16_t p0, int16_t p1, int16_t p2,
                                                     int16_t p3, int16_t p4, int16_t p5,
                                                     int16_t p6);

#ifdef __cplusplus
}
#endif

#endif /* CANVAS_STREAM_ABI_H */
