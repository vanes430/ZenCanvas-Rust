package io.canvasmc.canvas.stream;

import java.lang.foreign.Arena;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.SymbolLookup;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;
import java.util.Objects;

/**
 * Panama FFM bridge for DivineMC-inspired Rust-native worldgen math exports
 * in {@code libcanvas_stream.so}.
 */
public final class DivineWorldgenNative {
    public static final int NOISE_ABI_VERSION = 2;

    private static final Linker LINKER = Linker.nativeLinker();
    private static final MethodHandle BIOME_ACCESS_SAMPLE;
    private static final MethodHandle BIOME_ACCESS_BATCH;
    private static final MethodHandle AQUIFER_REFRESH_DIST;
    private static final MethodHandle BIOME_SEARCH_TREE;
    private static final boolean AVAILABLE;

    static {
        MethodHandle sample = null;
        MethodHandle batch = null;
        MethodHandle aquifer = null;
        MethodHandle rtree = null;
        boolean ok = false;
        try {
            NativeStreamLibrary.Loaded loaded = NativeStreamLibrary.get();
            if (loaded.isLoaded()) {
                SymbolLookup lookup = loaded.lookup();
                // Require noise ABI v2 (aquifer gained packed_pos_len in v2); reject old
                // -Dcanvas.stream.library overrides explicitly instead of crashing later.
                int abiVersion = (int) LINKER.downcallHandle(
                    NativeStreamLibrary.find(lookup, "cs_noise_abi_version"),
                    FunctionDescriptor.of(ValueLayout.JAVA_INT)
                ).invokeExact();
                if (abiVersion != NOISE_ABI_VERSION) {
                    throw new IllegalStateException("noise ABI mismatch: library=" + abiVersion + ", expected=" + NOISE_ABI_VERSION);
                }
                sample = LINKER.downcallHandle(
                    NativeStreamLibrary.find(lookup, "cs_wg_biome_access_sample"),
                    FunctionDescriptor.of(
                        ValueLayout.JAVA_INT,
                        ValueLayout.JAVA_LONG,
                        ValueLayout.JAVA_INT,
                        ValueLayout.JAVA_INT,
                        ValueLayout.JAVA_INT
                    )
                );
                batch = LINKER.downcallHandle(
                    NativeStreamLibrary.find(lookup, "cs_wg_biome_access_batch"),
                    FunctionDescriptor.of(
                        ValueLayout.JAVA_INT,
                        ValueLayout.JAVA_LONG,
                        ValueLayout.ADDRESS,
                        ValueLayout.ADDRESS,
                        ValueLayout.ADDRESS,
                        ValueLayout.ADDRESS,
                        ValueLayout.JAVA_LONG
                    )
                );
                aquifer = LINKER.downcallHandle(
                    NativeStreamLibrary.find(lookup, "cs_wg_aquifer_refresh_dist"),
                    FunctionDescriptor.of(
                        ValueLayout.JAVA_INT,
                        ValueLayout.ADDRESS,
                        ValueLayout.ADDRESS,
                        ValueLayout.JAVA_INT,
                        ValueLayout.JAVA_INT,
                        ValueLayout.JAVA_INT,
                        ValueLayout.JAVA_INT,
                        ValueLayout.JAVA_INT,
                        ValueLayout.JAVA_INT,
                        ValueLayout.JAVA_INT,
                        ValueLayout.JAVA_INT,
                        ValueLayout.JAVA_INT
                    )
                );
                rtree = LINKER.downcallHandle(
                    NativeStreamLibrary.find(lookup, "cs_wg_biome_search_tree_calc_args"),
                    FunctionDescriptor.of(
                        ValueLayout.JAVA_INT,
                        ValueLayout.ADDRESS,
                        ValueLayout.JAVA_INT,
                        ValueLayout.JAVA_INT,
                        ValueLayout.JAVA_SHORT,
                        ValueLayout.JAVA_SHORT,
                        ValueLayout.JAVA_SHORT,
                        ValueLayout.JAVA_SHORT,
                        ValueLayout.JAVA_SHORT,
                        ValueLayout.JAVA_SHORT,
                        ValueLayout.JAVA_SHORT
                    )
                );
                ok = true;
            }
        } catch (Throwable ignored) {
            ok = false;
        }
        BIOME_ACCESS_SAMPLE = sample;
        BIOME_ACCESS_BATCH = batch;
        AQUIFER_REFRESH_DIST = aquifer;
        BIOME_SEARCH_TREE = rtree;
        AVAILABLE = ok;
    }

    private DivineWorldgenNative() {}

    public static boolean isAvailable() {
        return AVAILABLE;
    }

    private static void requireAvailable() {
        if (!AVAILABLE) {
            throw new IllegalStateException("DivineWorldgenNative is unavailable");
        }
    }

    public static int biomeAccessSample(long seed, int x, int y, int z) {
        requireAvailable();
        try {
            return (int) BIOME_ACCESS_SAMPLE.invokeExact(seed, x, y, z);
        } catch (Throwable t) {
            throw new RuntimeException("cs_wg_biome_access_sample failed", t);
        }
    }

    public static int biomeAccessBatch(long seed, int[] xs, int[] ys, int[] zs, int[] out) {
        requireAvailable();
        Objects.requireNonNull(xs, "xs");
        Objects.requireNonNull(ys, "ys");
        Objects.requireNonNull(zs, "zs");
        Objects.requireNonNull(out, "out");
        int n = out.length;
        if (xs.length < n || ys.length < n || zs.length < n) {
            throw new IllegalArgumentException("input coordinate arrays must have length >= out.length (" + n + ")");
        }
        if (n == 0) {
            return 0;
        }
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment xSeg = arena.allocate(ValueLayout.JAVA_INT, n);
            MemorySegment ySeg = arena.allocate(ValueLayout.JAVA_INT, n);
            MemorySegment zSeg = arena.allocate(ValueLayout.JAVA_INT, n);
            MemorySegment.copy(xs, 0, xSeg, ValueLayout.JAVA_INT, 0L, n);
            MemorySegment.copy(ys, 0, ySeg, ValueLayout.JAVA_INT, 0L, n);
            MemorySegment.copy(zs, 0, zSeg, ValueLayout.JAVA_INT, 0L, n);
            MemorySegment oSeg = arena.allocate(ValueLayout.JAVA_INT, n);
            int rc = (int) BIOME_ACCESS_BATCH.invokeExact(seed, xSeg, ySeg, zSeg, oSeg, (long) n);
            if (rc == 0) {
                MemorySegment.copy(oSeg, ValueLayout.JAVA_INT, 0, out, 0, n);
            }
            return rc;
        } catch (Throwable t) {
            throw new RuntimeException("cs_wg_biome_access_batch failed", t);
        }
    }

    public static int aquiferRefreshDist(
        short[] packedPos,
        int[] res,
        int startX,
        int startY,
        int startZ,
        int sizeX,
        int sizeZ,
        int x,
        int y,
        int z
    ) {
        requireAvailable();
        Objects.requireNonNull(packedPos, "packedPos");
        Objects.requireNonNull(res, "res");
        if (res.length < 4 || sizeX <= 0 || sizeZ <= 0 || packedPos.length == 0) {
            throw new IllegalArgumentException("invalid aquiferRefreshDist arguments");
        }
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment pSeg = arena.allocateFrom(ValueLayout.JAVA_SHORT, packedPos);
            MemorySegment rSeg = arena.allocate(ValueLayout.JAVA_INT, 4);
            int rc = (int) AQUIFER_REFRESH_DIST.invokeExact(
                pSeg, rSeg, startX, startY, startZ, sizeX, sizeZ, x, y, z, packedPos.length
            );
            if (rc == 0) {
                MemorySegment.copy(rSeg, ValueLayout.JAVA_INT, 0, res, 0, 4);
            }
            return rc;
        } catch (Throwable t) {
            throw new RuntimeException("cs_wg_aquifer_refresh_dist failed", t);
        }
    }

    public static int biomeSearchTreeCalcArgs(
        byte[] nodes,
        int nodesCount,
        int treeDepth,
        short p0, short p1, short p2, short p3, short p4, short p5, short p6
    ) {
        requireAvailable();
        Objects.requireNonNull(nodes, "nodes");
        if (nodesCount < 0 || (long) nodesCount * 32L > nodes.length) {
            throw new IllegalArgumentException(
                "nodes buffer too small: need " + ((long) nodesCount * 32L) + " bytes, got " + nodes.length
            );
        }
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment nSeg = arena.allocateFrom(ValueLayout.JAVA_BYTE, nodes);
            return (int) BIOME_SEARCH_TREE.invokeExact(
                nSeg, nodesCount, treeDepth, p0, p1, p2, p3, p4, p5, p6
            );
        } catch (Throwable t) {
            throw new RuntimeException("cs_wg_biome_search_tree_calc_args failed", t);
        }
    }
}
