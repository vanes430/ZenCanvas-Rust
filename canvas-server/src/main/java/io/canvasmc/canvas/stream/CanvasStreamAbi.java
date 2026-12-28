package io.canvasmc.canvas.stream;

import java.lang.foreign.Arena;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.SymbolLookup;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;
import java.nio.file.Path;
import java.util.Objects;

/**
 * Self-contained Panama FFM bindings for the {@code libcanvas_stream} native stream ABI.
 *
 * <p>{@link Linker.Option#critical(boolean)} is enabled only for short, pure-memory entry points
 * with no I/O, native allocation, locking, or callbacks: the NBT codec and DivineMC worldgen math
 * exports (plus the no-argument noise/NBT ABI version queries). Region storage functions perform
 * file I/O and locking; noise bank/program functions allocate native state or acquire the handle
 * table lock; slice evaluation can run for tens of microseconds, so none of those are critical.</p>
 */
public final class CanvasStreamAbi implements AutoCloseable {
    public static final int CS_ABI_VERSION = 1;
    public static final int CS_REGION_ABI_VERSION = 2;
    public static final int CS_NOISE_ABI_VERSION = 2;
    public static final int CS_NOISE_BANK_MAGIC = 0x424E5343;
    public static final int CS_NOISE_BANK_VERSION = 1;
    public static final int CS_WG_PROGRAM_MAGIC = 0x47575343;
    public static final int CS_WG_PROGRAM_VERSION = 1;
    public static final int CS_NBT_ABI_VERSION = 1;

    public static final int CS_OK = 0;
    public static final int CS_ERR_INVALID_ARG = -1;
    public static final int CS_ERR_IO = -2;
    public static final int CS_ERR_CORRUPT = -3;
    public static final int CS_ERR_TRUNCATED = -4;
    public static final int CS_ERR_CHECKSUM = -5;
    public static final int CS_ERR_DICTIONARY = -6;
    public static final int CS_ERR_TOO_LARGE = -7;
    public static final int CS_ERR_INTERNAL = -8;
    public static final int CS_ERR_NOT_FOUND = -9;

    public static final int CS_WG_OP_CONST = 1;
    public static final int CS_WG_OP_Y_CLAMPED_GRADIENT = 2;
    public static final int CS_WG_OP_FLAT_CACHE = 3;
    public static final int CS_WG_OP_ADD = 4;
    public static final int CS_WG_OP_MUL = 5;
    public static final int CS_WG_OP_MIN = 6;
    public static final int CS_WG_OP_MAX = 7;
    public static final int CS_WG_OP_MUL_IMM = 8;
    public static final int CS_WG_OP_ADD_IMM = 9;
    public static final int CS_WG_OP_CLAMP = 10;
    public static final int CS_WG_OP_MAPPED = 11;
    public static final int CS_WG_OP_RANGE_CHOICE = 12;
    public static final int CS_WG_OP_NOISE = 13;
    public static final int CS_WG_OP_WEIRD_SCALED = 14;
    public static final int CS_WG_OP_BLENDED = 15;

    public static final int CS_WG_MAP_ABS = 0;
    public static final int CS_WG_MAP_SQUARE = 1;
    public static final int CS_WG_MAP_CUBE = 2;
    public static final int CS_WG_MAP_HALF_NEGATIVE = 3;
    public static final int CS_WG_MAP_QUARTER_NEGATIVE = 4;
    public static final int CS_WG_MAP_INVERT = 5;
    public static final int CS_WG_MAP_SQUEEZE = 6;

    public static final int CS_WG_RARITY_TYPE1 = 0;
    public static final int CS_WG_RARITY_TYPE2 = 1;

    public record RegionChunk(int status, byte[] data, int version, int external) {
    }

    /** Region runtime counters: flushes, compactions, cache evictions, global cached bytes, max flush µs. */
    public record RegionStats(long flushCount, long compactionCount, long evictionCount, long globalCachedBytes, long maxFlushUs) {
    }

    public record NbtDecodeResult(int status, byte[] slab, long slabLength, int rootType, int tagCount) {
    }

    public record NbtEncodeResult(int status, byte[] wire, long wireLength) {
    }

    private static final Linker LINKER = Linker.nativeLinker();
    private static final Linker.Option CRITICAL = Linker.Option.critical(true);

    private final Arena ownedArena;
    private final MethodHandle cs_region_abi_version;
    private final MethodHandle cs_region_open_linear;
    private final MethodHandle cs_region_close;
    private final MethodHandle cs_region_get;
    private final MethodHandle cs_region_put;
    private final MethodHandle cs_region_clear;
    private final MethodHandle cs_region_has;
    private final MethodHandle cs_region_exists;
    private final MethodHandle cs_region_flush;
    private final MethodHandle cs_region_recover;
    private final MethodHandle cs_region_stats;
    private final MethodHandle cs_region_file_exists;
    private final MethodHandle cs_noise_abi_version;
    private final MethodHandle cs_noise_bank_create;
    private final MethodHandle cs_noise_bank_destroy;
    private final MethodHandle cs_wg_program_create;
    private final MethodHandle cs_wg_program_destroy;
    private final MethodHandle cs_wg_program_scratch_bytes;
    private final MethodHandle cs_wg_slice_eval;
    private final MethodHandle cs_wg_improved_batch;
    private final MethodHandle cs_wg_perlin_batch;
    private final MethodHandle cs_wg_normal_batch;
    private final MethodHandle cs_wg_blended_batch;
    private final MethodHandle cs_nbt_abi_version;
    private final MethodHandle cs_nbt_decode;
    private final MethodHandle cs_nbt_encode;
    private final MethodHandle cs_wg_biome_access_sample;
    private final MethodHandle cs_wg_biome_access_batch;
    private final MethodHandle cs_wg_aquifer_refresh_dist;
    private final MethodHandle cs_wg_biome_search_tree_calc_args;

    private CanvasStreamAbi(SymbolLookup lookup, Arena ownedArena) {
        this.ownedArena = ownedArena;

        cs_region_abi_version = downcall(lookup, "cs_region_abi_version",
            FunctionDescriptor.of(ValueLayout.JAVA_INT));
        cs_region_open_linear = downcall(lookup, "cs_region_open_linear",
            FunctionDescriptor.of(ValueLayout.JAVA_LONG,
                ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT));
        cs_region_close = downcall(lookup, "cs_region_close",
            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG));
        cs_region_get = downcall(lookup, "cs_region_get",
            FunctionDescriptor.of(ValueLayout.JAVA_INT,
                ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS));
        cs_region_put = downcall(lookup, "cs_region_put",
            FunctionDescriptor.of(ValueLayout.JAVA_INT,
                ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG));
        cs_region_clear = downcall(lookup, "cs_region_clear",
            FunctionDescriptor.of(ValueLayout.JAVA_INT,
                ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT));
        cs_region_has = downcall(lookup, "cs_region_has",
            FunctionDescriptor.of(ValueLayout.JAVA_INT,
                ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT));
        cs_region_exists = downcall(lookup, "cs_region_exists",
            FunctionDescriptor.of(ValueLayout.JAVA_INT,
                ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT));
        cs_region_flush = downcall(lookup, "cs_region_flush",
            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG));
        cs_region_recover = downcall(lookup, "cs_region_recover",
            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT));
        cs_region_stats = downcall(lookup, "cs_region_stats",
            FunctionDescriptor.of(ValueLayout.JAVA_LONG, ValueLayout.ADDRESS, ValueLayout.JAVA_LONG));
        cs_region_file_exists = downcall(lookup, "cs_region_file_exists",
            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.ADDRESS));

        cs_noise_abi_version = downcall(lookup, "cs_noise_abi_version",
            FunctionDescriptor.of(ValueLayout.JAVA_INT), CRITICAL);
        cs_noise_bank_create = downcall(lookup, "cs_noise_bank_create",
            FunctionDescriptor.of(ValueLayout.JAVA_LONG, ValueLayout.ADDRESS, ValueLayout.JAVA_LONG));
        cs_noise_bank_destroy = downcall(lookup, "cs_noise_bank_destroy",
            FunctionDescriptor.ofVoid(ValueLayout.JAVA_LONG));
        cs_wg_program_create = downcall(lookup, "cs_wg_program_create",
            FunctionDescriptor.of(ValueLayout.JAVA_LONG, ValueLayout.ADDRESS, ValueLayout.JAVA_LONG));
        cs_wg_program_destroy = downcall(lookup, "cs_wg_program_destroy",
            FunctionDescriptor.ofVoid(ValueLayout.JAVA_LONG));
        cs_wg_program_scratch_bytes = downcall(lookup, "cs_wg_program_scratch_bytes",
            FunctionDescriptor.of(ValueLayout.JAVA_LONG, ValueLayout.JAVA_LONG));
        cs_wg_slice_eval = downcall(lookup, "cs_wg_slice_eval",
            FunctionDescriptor.of(ValueLayout.JAVA_INT,
                ValueLayout.JAVA_LONG, ValueLayout.JAVA_LONG,
                ValueLayout.ADDRESS, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                ValueLayout.JAVA_INT, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                ValueLayout.ADDRESS, ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.JAVA_LONG));
        cs_wg_improved_batch = downcall(lookup, "cs_wg_improved_batch",
            FunctionDescriptor.of(ValueLayout.JAVA_INT,
                ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT,
                ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.JAVA_LONG));
        cs_wg_perlin_batch = downcall(lookup, "cs_wg_perlin_batch",
            FunctionDescriptor.of(ValueLayout.JAVA_INT,
                ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT,
                ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                ValueLayout.JAVA_LONG));
        cs_wg_normal_batch = downcall(lookup, "cs_wg_normal_batch",
            FunctionDescriptor.of(ValueLayout.JAVA_INT,
                ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT,
                ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                ValueLayout.JAVA_LONG));
        cs_wg_blended_batch = downcall(lookup, "cs_wg_blended_batch",
            FunctionDescriptor.of(ValueLayout.JAVA_INT,
                ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT,
                ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                ValueLayout.JAVA_LONG));

        cs_nbt_abi_version = downcall(lookup, "cs_nbt_abi_version",
            FunctionDescriptor.of(ValueLayout.JAVA_INT), CRITICAL);
        cs_nbt_decode = downcall(lookup, "cs_nbt_decode",
            FunctionDescriptor.of(ValueLayout.JAVA_INT,
                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT,
                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS), CRITICAL);
        cs_nbt_encode = downcall(lookup, "cs_nbt_encode",
            FunctionDescriptor.of(ValueLayout.JAVA_INT,
                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG, ValueLayout.ADDRESS), CRITICAL);

        cs_wg_biome_access_sample = downcall(lookup, "cs_wg_biome_access_sample",
            FunctionDescriptor.of(ValueLayout.JAVA_INT,
                ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT),
            CRITICAL);
        cs_wg_biome_access_batch = downcall(lookup, "cs_wg_biome_access_batch",
            FunctionDescriptor.of(ValueLayout.JAVA_INT,
                ValueLayout.JAVA_LONG, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.JAVA_LONG), CRITICAL);
        cs_wg_aquifer_refresh_dist = downcall(lookup, "cs_wg_aquifer_refresh_dist",
            FunctionDescriptor.of(ValueLayout.JAVA_INT,
                ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                ValueLayout.JAVA_INT, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                ValueLayout.JAVA_INT, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                ValueLayout.JAVA_INT), CRITICAL);
        cs_wg_biome_search_tree_calc_args = downcall(lookup, "cs_wg_biome_search_tree_calc_args",
            FunctionDescriptor.of(ValueLayout.JAVA_INT,
                ValueLayout.ADDRESS, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                ValueLayout.JAVA_SHORT, ValueLayout.JAVA_SHORT, ValueLayout.JAVA_SHORT,
                ValueLayout.JAVA_SHORT, ValueLayout.JAVA_SHORT, ValueLayout.JAVA_SHORT,
                ValueLayout.JAVA_SHORT), CRITICAL);
    }

    /** Loads the library and owns its shared arena; close the returned binding to release it. */
    public static CanvasStreamAbi load(Path libraryPath) {
        Objects.requireNonNull(libraryPath, "libraryPath");
        Arena arena = Arena.ofShared();
        try {
            return new CanvasStreamAbi(SymbolLookup.libraryLookup(libraryPath, arena), arena);
        } catch (Throwable t) {
            arena.close();
            throw new RuntimeException("failed to load native library " + libraryPath, t);
        }
    }

    /** Loads the library into a caller-owned arena. */
    public static CanvasStreamAbi load(Path libraryPath, Arena arena) {
        Objects.requireNonNull(libraryPath, "libraryPath");
        Objects.requireNonNull(arena, "arena");
        return new CanvasStreamAbi(SymbolLookup.libraryLookup(libraryPath, arena), null);
    }

    /** Binds to an existing symbol lookup without taking ownership of any arena. */
    public static CanvasStreamAbi bind(SymbolLookup lookup) {
        Objects.requireNonNull(lookup, "lookup");
        return new CanvasStreamAbi(lookup, null);
    }

    @Override
    public void close() {
        if (ownedArena != null) {
            ownedArena.close();
        }
    }

    private static MethodHandle downcall(
        SymbolLookup lookup,
        String name,
        FunctionDescriptor descriptor,
        Linker.Option... options
    ) {
        MemorySegment symbol = lookup.find(name)
            .orElseThrow(() -> new UnsatisfiedLinkError("missing native symbol: " + name));
        return LINKER.downcallHandle(symbol, descriptor, options);
    }

    private static RuntimeException rethrow(String symbol, Throwable t) {
        if (t instanceof RuntimeException e) {
            return e;
        }
        if (t instanceof Error e) {
            throw e;
        }
        return new RuntimeException(symbol + " failed", t);
    }

    private static long checkedProduct(long a, long b, String what) {
        try {
            return Math.multiplyExact(a, b);
        } catch (ArithmeticException e) {
            throw new IllegalArgumentException(what + " overflows", e);
        }
    }

    private static MemorySegment bytes(Arena arena, byte[] data) {
        return data.length == 0 ? MemorySegment.NULL : arena.allocateFrom(ValueLayout.JAVA_BYTE, data);
    }

    private static MemorySegment bytes(Arena arena, byte[] data, int length) {
        if (length == 0) {
            return MemorySegment.NULL;
        }
        MemorySegment segment = arena.allocate(length);
        MemorySegment.copy(data, 0, segment, ValueLayout.JAVA_BYTE, 0L, length);
        return segment;
    }

    private static MemorySegment shorts(Arena arena, short[] data) {
        return data.length == 0 ? MemorySegment.NULL : arena.allocateFrom(ValueLayout.JAVA_SHORT, data);
    }

    private static MemorySegment ints(Arena arena, int[] data, int length) {
        if (length == 0) {
            return MemorySegment.NULL;
        }
        MemorySegment segment = arena.allocate(ValueLayout.JAVA_INT, length);
        MemorySegment.copy(data, 0, segment, ValueLayout.JAVA_INT, 0L, length);
        return segment;
    }

    private static MemorySegment doubles(Arena arena, double[] data, int length) {
        if (length == 0) {
            return MemorySegment.NULL;
        }
        MemorySegment segment = arena.allocate(ValueLayout.JAVA_DOUBLE, length);
        MemorySegment.copy(data, 0, segment, ValueLayout.JAVA_DOUBLE, 0L, length);
        return segment;
    }

    private static void requireLength(String name, int actual, int needed) {
        if (needed < 0 || actual < needed) {
            throw new IllegalArgumentException(name + " has length " + actual + ", need at least " + needed);
        }
    }

    // ---- Native B_LINEAR region streaming (non-critical: I/O, locking, and traps) ----

    public int cs_region_abi_version() {
        try {
            return (int) cs_region_abi_version.invokeExact();
        } catch (Throwable t) {
            throw rethrow("cs_region_abi_version", t);
        }
    }

    public long cs_region_open_linear(MemorySegment path, MemorySegment folder, int sync, int version_id) {
        try {
            return (long) cs_region_open_linear.invokeExact(path, folder, sync, version_id);
        } catch (Throwable t) {
            throw rethrow("cs_region_open_linear", t);
        }
    }

    public long cs_region_open_linear(String path, String folder, int sync, int version_id) {
        Objects.requireNonNull(path, "path");
        Objects.requireNonNull(folder, "folder");
        try (Arena arena = Arena.ofConfined()) {
            return cs_region_open_linear(
                arena.allocateFrom(path), arena.allocateFrom(folder), sync, version_id);
        }
    }

    public int cs_region_close(long handle) {
        try {
            return (int) cs_region_close.invokeExact(handle);
        } catch (Throwable t) {
            throw rethrow("cs_region_close", t);
        }
    }

    public int cs_region_get(
        long handle, int x, int z,
        MemorySegment out, long out_cap, MemorySegment out_len,
        MemorySegment out_version, MemorySegment out_external
    ) {
        try {
            return (int) cs_region_get.invokeExact(
                handle, x, z, out, out_cap, out_len, out_version, out_external);
        } catch (Throwable t) {
            throw rethrow("cs_region_get", t);
        }
    }

    public RegionChunk cs_region_get(long handle, int x, int z) {
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment outLen = arena.allocate(ValueLayout.JAVA_LONG);
            MemorySegment outVersion = arena.allocate(ValueLayout.JAVA_BYTE);
            MemorySegment outExternal = arena.allocate(ValueLayout.JAVA_INT);
            int status = cs_region_get(
                handle, x, z, MemorySegment.NULL, 0L, outLen, outVersion, outExternal);
            long need = outLen.get(ValueLayout.JAVA_LONG, 0L);
            int version = outVersion.get(ValueLayout.JAVA_BYTE, 0L) & 0xFF;
            int external = outExternal.get(ValueLayout.JAVA_INT, 0L);
            if (status == CS_ERR_NOT_FOUND || (status != CS_OK && status != CS_ERR_TOO_LARGE)) {
                return new RegionChunk(status, null, version, external);
            }
            if (need < 0L || need > Integer.MAX_VALUE) {
                return new RegionChunk(CS_ERR_TOO_LARGE, null, version, external);
            }
            MemorySegment out = need == 0L ? MemorySegment.NULL : arena.allocate(need);
            status = cs_region_get(handle, x, z, out, need, outLen, outVersion, outExternal);
            version = outVersion.get(ValueLayout.JAVA_BYTE, 0L) & 0xFF;
            external = outExternal.get(ValueLayout.JAVA_INT, 0L);
            byte[] data = status == CS_OK ? out.toArray(ValueLayout.JAVA_BYTE) : null;
            return new RegionChunk(status, data, version, external);
        }
    }

    public int cs_region_put(long handle, int x, int z, MemorySegment data, long len) {
        try {
            return (int) cs_region_put.invokeExact(handle, x, z, data, len);
        } catch (Throwable t) {
            throw rethrow("cs_region_put", t);
        }
    }

    public int cs_region_put(long handle, int x, int z, byte[] data) {
        Objects.requireNonNull(data, "data");
        try (Arena arena = Arena.ofConfined()) {
            return cs_region_put(handle, x, z, bytes(arena, data), data.length);
        }
    }

    public int cs_region_clear(long handle, int x, int z) {
        try {
            return (int) cs_region_clear.invokeExact(handle, x, z);
        } catch (Throwable t) {
            throw rethrow("cs_region_clear", t);
        }
    }

    public int cs_region_has(long handle, int x, int z) {
        try {
            return (int) cs_region_has.invokeExact(handle, x, z);
        } catch (Throwable t) {
            throw rethrow("cs_region_has", t);
        }
    }

    public int cs_region_exists(long handle, int x, int z) {
        try {
            return (int) cs_region_exists.invokeExact(handle, x, z);
        } catch (Throwable t) {
            throw rethrow("cs_region_exists", t);
        }
    }

    public int cs_region_flush(long handle) {
        try {
            return (int) cs_region_flush.invokeExact(handle);
        } catch (Throwable t) {
            throw rethrow("cs_region_flush", t);
        }
    }

    public int cs_region_recover(long handle, int retire) {
        try {
            return (int) cs_region_recover.invokeExact(handle, retire);
        } catch (Throwable t) {
            throw rethrow("cs_region_recover", t);
        }
    }

    public RegionStats cs_region_stats() {
        long[] values = new long[5];
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment out = arena.allocateFrom(ValueLayout.JAVA_LONG, values);
            long written = (long) cs_region_stats.invokeExact(out, (long) values.length);
            if (written > 0) {
                MemorySegment.copy(out, ValueLayout.JAVA_LONG, 0L, values, 0, (int) Math.min(written, values.length));
            }
            return new RegionStats(values[0], values[1], values[2], values[3], values[4]);
        } catch (Throwable t) {
            throw rethrow("cs_region_stats", t);
        }
    }

    public int cs_region_file_exists(MemorySegment path) {
        try {
            return (int) cs_region_file_exists.invokeExact(path);
        } catch (Throwable t) {
            throw rethrow("cs_region_file_exists", t);
        }
    }

    public int cs_region_file_exists(String path) {
        Objects.requireNonNull(path, "path");
        try (Arena arena = Arena.ofConfined()) {
            return cs_region_file_exists(arena.allocateFrom(path));
        }
    }

    // ---- Noise & tape evaluator (non-critical: handle-table locking, native allocation, long eval) ----

    public int cs_noise_abi_version() {
        try {
            return (int) cs_noise_abi_version.invokeExact();
        } catch (Throwable t) {
            throw rethrow("cs_noise_abi_version", t);
        }
    }

    public long cs_noise_bank_create(MemorySegment blob, long blob_len) {
        try {
            return (long) cs_noise_bank_create.invokeExact(blob, blob_len);
        } catch (Throwable t) {
            throw rethrow("cs_noise_bank_create", t);
        }
    }

    public long cs_noise_bank_create(byte[] blob) {
        Objects.requireNonNull(blob, "blob");
        try (Arena arena = Arena.ofConfined()) {
            return cs_noise_bank_create(bytes(arena, blob), (long) blob.length);
        }
    }

    public void cs_noise_bank_destroy(long bank) {
        try {
            cs_noise_bank_destroy.invokeExact(bank);
        } catch (Throwable t) {
            throw rethrow("cs_noise_bank_destroy", t);
        }
    }

    public long cs_wg_program_create(MemorySegment blob, long blob_len) {
        try {
            return (long) cs_wg_program_create.invokeExact(blob, blob_len);
        } catch (Throwable t) {
            throw rethrow("cs_wg_program_create", t);
        }
    }

    public long cs_wg_program_create(byte[] blob) {
        Objects.requireNonNull(blob, "blob");
        try (Arena arena = Arena.ofConfined()) {
            return cs_wg_program_create(bytes(arena, blob), (long) blob.length);
        }
    }

    public void cs_wg_program_destroy(long program) {
        try {
            cs_wg_program_destroy.invokeExact(program);
        } catch (Throwable t) {
            throw rethrow("cs_wg_program_destroy", t);
        }
    }

    public long cs_wg_program_scratch_bytes(long program) {
        try {
            return (long) cs_wg_program_scratch_bytes.invokeExact(program);
        } catch (Throwable t) {
            throw rethrow("cs_wg_program_scratch_bytes", t);
        }
    }

    public int cs_wg_slice_eval(
        long bank, long program,
        MemorySegment flatCaches, int flatCount, int flatSize,
        int firstNoiseX, int firstNoiseZ, int blockX, int blockZ,
        int y0, int dy,
        MemorySegment out, int n,
        MemorySegment scratch, long scratchBytes
    ) {
        try {
            return (int) cs_wg_slice_eval.invokeExact(
                bank, program, flatCaches, flatCount, flatSize,
                firstNoiseX, firstNoiseZ, blockX, blockZ,
                y0, dy, out, n, scratch, scratchBytes);
        } catch (Throwable t) {
            throw rethrow("cs_wg_slice_eval", t);
        }
    }

    public int cs_wg_slice_eval(
        long bank, long program,
        double[] flatCaches, int flatCount, int flatSize,
        int firstNoiseX, int firstNoiseZ, int blockX, int blockZ,
        int y0, int dy,
        double[] out, int n,
        MemorySegment scratch, long scratchBytes
    ) {
        Objects.requireNonNull(flatCaches, "flatCaches");
        Objects.requireNonNull(out, "out");
        if (flatCount < 0 || flatSize < 0) {
            throw new IllegalArgumentException("flatCount and flatSize must be non-negative");
        }
        long plane = checkedProduct(flatSize, flatSize, "flatSize * flatSize");
        long needed = checkedProduct(flatCount, plane, "flatCount * flatSize * flatSize");
        if (needed > Integer.MAX_VALUE || flatCaches.length < needed) {
            throw new IllegalArgumentException("flatCaches buffer too small");
        }
        requireLength("out", out.length, n);
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment flatSeg = doubles(arena, flatCaches, (int) needed);
            MemorySegment outSeg = n == 0 ? MemorySegment.NULL : arena.allocate(ValueLayout.JAVA_DOUBLE, n);
            int rc = cs_wg_slice_eval(
                bank, program, flatSeg, flatCount, flatSize,
                firstNoiseX, firstNoiseZ, blockX, blockZ,
                y0, dy, outSeg, n, scratch, scratchBytes);
            if (rc == CS_OK && n > 0) {
                MemorySegment.copy(outSeg, ValueLayout.JAVA_DOUBLE, 0L, out, 0, n);
            }
            return rc;
        }
    }

    public int cs_wg_improved_batch(
        long bank, int id,
        MemorySegment x, MemorySegment y, MemorySegment z,
        MemorySegment yScale, MemorySegment yFudge,
        MemorySegment out, long n
    ) {
        try {
            return (int) cs_wg_improved_batch.invokeExact(
                bank, id, x, y, z, yScale, yFudge, out, n);
        } catch (Throwable t) {
            throw rethrow("cs_wg_improved_batch", t);
        }
    }

    public int cs_wg_improved_batch(
        long bank, int id,
        double[] x, double[] y, double[] z,
        double[] yScale, double[] yFudge,
        double[] out, int n
    ) {
        requireBatchInputs(x, y, z, yScale, yFudge, out, n);
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment outSeg = n == 0 ? MemorySegment.NULL : arena.allocate(ValueLayout.JAVA_DOUBLE, n);
            int rc = cs_wg_improved_batch(
                bank, id,
                doubles(arena, x, n), doubles(arena, y, n), doubles(arena, z, n),
                doubles(arena, yScale, n), doubles(arena, yFudge, n),
                outSeg, (long) n);
            if (rc == CS_OK && n > 0) {
                MemorySegment.copy(outSeg, ValueLayout.JAVA_DOUBLE, 0L, out, 0, n);
            }
            return rc;
        }
    }

    public int cs_wg_perlin_batch(
        long bank, int id,
        MemorySegment x, MemorySegment y, MemorySegment z,
        MemorySegment out, long n
    ) {
        try {
            return (int) cs_wg_perlin_batch.invokeExact(bank, id, x, y, z, out, n);
        } catch (Throwable t) {
            throw rethrow("cs_wg_perlin_batch", t);
        }
    }

    public int cs_wg_perlin_batch(
        long bank, int id,
        double[] x, double[] y, double[] z,
        double[] out, int n
    ) {
        requireBatchInputs(x, y, z, null, null, out, n);
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment outSeg = n == 0 ? MemorySegment.NULL : arena.allocate(ValueLayout.JAVA_DOUBLE, n);
            int rc = cs_wg_perlin_batch(
                bank, id,
                doubles(arena, x, n), doubles(arena, y, n), doubles(arena, z, n),
                outSeg, (long) n);
            if (rc == CS_OK && n > 0) {
                MemorySegment.copy(outSeg, ValueLayout.JAVA_DOUBLE, 0L, out, 0, n);
            }
            return rc;
        }
    }

    public int cs_wg_normal_batch(
        long bank, int id,
        MemorySegment x, MemorySegment y, MemorySegment z,
        MemorySegment out, long n
    ) {
        try {
            return (int) cs_wg_normal_batch.invokeExact(bank, id, x, y, z, out, n);
        } catch (Throwable t) {
            throw rethrow("cs_wg_normal_batch", t);
        }
    }

    public int cs_wg_normal_batch(
        long bank, int id,
        double[] x, double[] y, double[] z,
        double[] out, int n
    ) {
        requireBatchInputs(x, y, z, null, null, out, n);
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment outSeg = n == 0 ? MemorySegment.NULL : arena.allocate(ValueLayout.JAVA_DOUBLE, n);
            int rc = cs_wg_normal_batch(
                bank, id,
                doubles(arena, x, n), doubles(arena, y, n), doubles(arena, z, n),
                outSeg, (long) n);
            if (rc == CS_OK && n > 0) {
                MemorySegment.copy(outSeg, ValueLayout.JAVA_DOUBLE, 0L, out, 0, n);
            }
            return rc;
        }
    }

    public int cs_wg_blended_batch(
        long bank, int id,
        MemorySegment blockX, MemorySegment blockY, MemorySegment blockZ,
        MemorySegment out, long n
    ) {
        try {
            return (int) cs_wg_blended_batch.invokeExact(bank, id, blockX, blockY, blockZ, out, n);
        } catch (Throwable t) {
            throw rethrow("cs_wg_blended_batch", t);
        }
    }

    public int cs_wg_blended_batch(
        long bank, int id,
        double[] blockX, double[] blockY, double[] blockZ,
        double[] out, int n
    ) {
        requireBatchInputs(blockX, blockY, blockZ, null, null, out, n);
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment outSeg = n == 0 ? MemorySegment.NULL : arena.allocate(ValueLayout.JAVA_DOUBLE, n);
            int rc = cs_wg_blended_batch(
                bank, id,
                doubles(arena, blockX, n), doubles(arena, blockY, n), doubles(arena, blockZ, n),
                outSeg, (long) n);
            if (rc == CS_OK && n > 0) {
                MemorySegment.copy(outSeg, ValueLayout.JAVA_DOUBLE, 0L, out, 0, n);
            }
            return rc;
        }
    }

    private static void requireBatchInputs(
        double[] a, double[] b, double[] c,
        double[] d, double[] e,
        double[] out, int n
    ) {
        Objects.requireNonNull(a, "input");
        Objects.requireNonNull(b, "input");
        Objects.requireNonNull(c, "input");
        if (d != null) {
            Objects.requireNonNull(d, "input");
            Objects.requireNonNull(e, "input");
        }
        Objects.requireNonNull(out, "out");
        if (n < 0) {
            throw new IllegalArgumentException("n must be non-negative");
        }
        requireLength("input", a.length, n);
        requireLength("input", b.length, n);
        requireLength("input", c.length, n);
        if (d != null) {
            requireLength("input", d.length, n);
            requireLength("input", e.length, n);
        }
        requireLength("out", out.length, n);
    }

    // ---- CNBT flat-slab codec (critical: zero native allocation, no locking) ----

    public int cs_nbt_abi_version() {
        try {
            return (int) cs_nbt_abi_version.invokeExact();
        } catch (Throwable t) {
            throw rethrow("cs_nbt_abi_version", t);
        }
    }

    public int cs_nbt_decode(
        MemorySegment wire, long wire_len, int flags,
        MemorySegment slab, long slab_cap,
        MemorySegment slab_len, MemorySegment root_type, MemorySegment tag_count
    ) {
        try {
            return (int) cs_nbt_decode.invokeExact(
                wire, wire_len, flags, slab, slab_cap, slab_len, root_type, tag_count);
        } catch (Throwable t) {
            throw rethrow("cs_nbt_decode", t);
        }
    }

    public NbtDecodeResult cs_nbt_decode(byte[] wire, int flags) {
        Objects.requireNonNull(wire, "wire");
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment wireSeg = bytes(arena, wire);
            MemorySegment slabLen = arena.allocate(ValueLayout.JAVA_LONG);
            MemorySegment rootType = arena.allocate(ValueLayout.JAVA_INT);
            MemorySegment tagCount = arena.allocate(ValueLayout.JAVA_INT);
            int status = cs_nbt_decode(
                wireSeg, wire.length, flags, MemorySegment.NULL, 0L,
                slabLen, rootType, tagCount);
            long need = slabLen.get(ValueLayout.JAVA_LONG, 0L);
            int root = rootType.get(ValueLayout.JAVA_INT, 0L);
            int tags = tagCount.get(ValueLayout.JAVA_INT, 0L);
            if (status != CS_OK && status != CS_ERR_TOO_LARGE) {
                return new NbtDecodeResult(status, null, need, root, tags);
            }
            if (need < 0L || need > Integer.MAX_VALUE) {
                return new NbtDecodeResult(CS_ERR_TOO_LARGE, null, need, root, tags);
            }
            MemorySegment slabSeg = need == 0L ? MemorySegment.NULL : arena.allocate(need);
            status = cs_nbt_decode(
                wireSeg, wire.length, flags, slabSeg, need,
                slabLen, rootType, tagCount);
            need = slabLen.get(ValueLayout.JAVA_LONG, 0L);
            root = rootType.get(ValueLayout.JAVA_INT, 0L);
            tags = tagCount.get(ValueLayout.JAVA_INT, 0L);
            byte[] slabData = status == CS_OK ? slabSeg.toArray(ValueLayout.JAVA_BYTE) : null;
            return new NbtDecodeResult(status, slabData, need, root, tags);
        }
    }

    public int cs_nbt_encode(
        MemorySegment slab, long slab_len,
        MemorySegment wire, long wire_cap, MemorySegment wire_len
    ) {
        try {
            return (int) cs_nbt_encode.invokeExact(slab, slab_len, wire, wire_cap, wire_len);
        } catch (Throwable t) {
            throw rethrow("cs_nbt_encode", t);
        }
    }

    public NbtEncodeResult cs_nbt_encode(byte[] slab) {
        Objects.requireNonNull(slab, "slab");
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment slabSeg = bytes(arena, slab);
            MemorySegment wireLen = arena.allocate(ValueLayout.JAVA_LONG);
            int status = cs_nbt_encode(
                slabSeg, slab.length, MemorySegment.NULL, 0L, wireLen);
            long need = wireLen.get(ValueLayout.JAVA_LONG, 0L);
            if (status != CS_OK && status != CS_ERR_TOO_LARGE) {
                return new NbtEncodeResult(status, null, need);
            }
            if (need < 0L || need > Integer.MAX_VALUE) {
                return new NbtEncodeResult(CS_ERR_TOO_LARGE, null, need);
            }
            MemorySegment wireSeg = need == 0L ? MemorySegment.NULL : arena.allocate(need);
            status = cs_nbt_encode(slabSeg, slab.length, wireSeg, need, wireLen);
            need = wireLen.get(ValueLayout.JAVA_LONG, 0L);
            byte[] wire = status == CS_OK ? wireSeg.toArray(ValueLayout.JAVA_BYTE) : null;
            return new NbtEncodeResult(status, wire, need);
        }
    }

    // ---- DivineMC-inspired worldgen math (critical: pure-memory, no allocation/locking) ----

    public int cs_wg_biome_access_sample(long seed, int x, int y, int z) {
        try {
            return (int) cs_wg_biome_access_sample.invokeExact(seed, x, y, z);
        } catch (Throwable t) {
            throw rethrow("cs_wg_biome_access_sample", t);
        }
    }

    public int cs_wg_biome_access_batch(
        long seed,
        MemorySegment xs, MemorySegment ys, MemorySegment zs,
        MemorySegment out, long n
    ) {
        try {
            return (int) cs_wg_biome_access_batch.invokeExact(seed, xs, ys, zs, out, n);
        } catch (Throwable t) {
            throw rethrow("cs_wg_biome_access_batch", t);
        }
    }

    public int cs_wg_biome_access_batch(
        long seed,
        int[] xs, int[] ys, int[] zs,
        int[] out, int n
    ) {
        Objects.requireNonNull(xs, "xs");
        Objects.requireNonNull(ys, "ys");
        Objects.requireNonNull(zs, "zs");
        Objects.requireNonNull(out, "out");
        requireLength("xs", xs.length, n);
        requireLength("ys", ys.length, n);
        requireLength("zs", zs.length, n);
        requireLength("out", out.length, n);
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment outSeg = n == 0 ? MemorySegment.NULL : arena.allocate(ValueLayout.JAVA_INT, n);
            int rc = cs_wg_biome_access_batch(
                seed, ints(arena, xs, n), ints(arena, ys, n), ints(arena, zs, n),
                outSeg, (long) n);
            if (rc == CS_OK && n > 0) {
                MemorySegment.copy(outSeg, ValueLayout.JAVA_INT, 0L, out, 0, n);
            }
            return rc;
        }
    }

    public int cs_wg_biome_access_batch(long seed, int[] xs, int[] ys, int[] zs, int[] out) {
        Objects.requireNonNull(out, "out");
        return cs_wg_biome_access_batch(seed, xs, ys, zs, out, out.length);
    }

    public int cs_wg_aquifer_refresh_dist(
        MemorySegment packed_pos, MemorySegment res,
        int start_x, int start_y, int start_z,
        int size_x, int size_z,
        int x, int y, int z,
        int packed_pos_len
    ) {
        try {
            return (int) cs_wg_aquifer_refresh_dist.invokeExact(
                packed_pos, res, start_x, start_y, start_z, size_x, size_z, x, y, z, packed_pos_len);
        } catch (Throwable t) {
            throw rethrow("cs_wg_aquifer_refresh_dist", t);
        }
    }

    public int cs_wg_aquifer_refresh_dist(
        short[] packed_pos, int[] res,
        int start_x, int start_y, int start_z,
        int size_x, int size_z,
        int x, int y, int z
    ) {
        Objects.requireNonNull(packed_pos, "packed_pos");
        Objects.requireNonNull(res, "res");
        requireLength("res", res.length, 4);
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment resSeg = arena.allocate(ValueLayout.JAVA_INT, 4);
            int rc = cs_wg_aquifer_refresh_dist(
                shorts(arena, packed_pos), resSeg,
                start_x, start_y, start_z, size_x, size_z, x, y, z, packed_pos.length);
            if (rc == CS_OK) {
                MemorySegment.copy(resSeg, ValueLayout.JAVA_INT, 0L, res, 0, 4);
            }
            return rc;
        }
    }

    public int cs_wg_biome_search_tree_calc_args(
        MemorySegment nodes, int nodes_c, int tree_depth,
        short p0, short p1, short p2, short p3, short p4, short p5, short p6
    ) {
        try {
            return (int) cs_wg_biome_search_tree_calc_args.invokeExact(
                nodes, nodes_c, tree_depth, p0, p1, p2, p3, p4, p5, p6);
        } catch (Throwable t) {
            throw rethrow("cs_wg_biome_search_tree_calc_args", t);
        }
    }

    public int cs_wg_biome_search_tree_calc_args(
        byte[] nodes, int nodes_c, int tree_depth,
        short p0, short p1, short p2, short p3, short p4, short p5, short p6
    ) {
        Objects.requireNonNull(nodes, "nodes");
        if (nodes_c < 0 || (long) nodes_c * 32L > nodes.length) {
            throw new IllegalArgumentException("nodes buffer too small for " + nodes_c + " nodes");
        }
        try (Arena arena = Arena.ofConfined()) {
            return cs_wg_biome_search_tree_calc_args(
                bytes(arena, nodes), nodes_c, tree_depth, p0, p1, p2, p3, p4, p5, p6);
        }
    }
}
