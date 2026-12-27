package io.canvasmc.canvas.stream;

import java.lang.foreign.Arena;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.SymbolLookup;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;
import java.nio.file.Path;

/**
 * Panama FFM bridge for DivineMC-inspired Rust-native worldgen math exports
 * in {@code libcanvas_stream.so}.
 */
public final class DivineWorldgenNative {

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
            String libPath = System.getProperty("canvas.stream.library");
            SymbolLookup lookup;
            if (libPath != null && !libPath.isBlank() && java.nio.file.Files.isRegularFile(Path.of(libPath.trim()))) {
                lookup = SymbolLookup.libraryLookup(Path.of(libPath.trim()).toAbsolutePath(), Arena.ofShared());
            } else {
                lookup = SymbolLookup.loaderLookup();
            }
            sample = LINKER.downcallHandle(
                lookup.find("cs_wg_biome_access_sample").orElseThrow(),
                FunctionDescriptor.of(
                    ValueLayout.JAVA_INT,
                    ValueLayout.JAVA_LONG,
                    ValueLayout.JAVA_INT,
                    ValueLayout.JAVA_INT,
                    ValueLayout.JAVA_INT
                )
            );
            batch = LINKER.downcallHandle(
                lookup.find("cs_wg_biome_access_batch").orElseThrow(),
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
                lookup.find("cs_wg_aquifer_refresh_dist").orElseThrow(),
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
                    ValueLayout.JAVA_INT
                )
            );
            rtree = LINKER.downcallHandle(
                lookup.find("cs_wg_biome_search_tree_calc_args").orElseThrow(),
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

    public static int biomeAccessSample(long seed, int x, int y, int z) {
        try {
            return (int) BIOME_ACCESS_SAMPLE.invokeExact(seed, x, y, z);
        } catch (Throwable t) {
            throw new RuntimeException("cs_wg_biome_access_sample failed", t);
        }
    }

    public static int biomeAccessBatch(long seed, int[] xs, int[] ys, int[] zs, int[] out) {
        int n = out.length;
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment xSeg = arena.allocateFrom(ValueLayout.JAVA_INT, xs);
            MemorySegment ySeg = arena.allocateFrom(ValueLayout.JAVA_INT, ys);
            MemorySegment zSeg = arena.allocateFrom(ValueLayout.JAVA_INT, zs);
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
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment pSeg = arena.allocateFrom(ValueLayout.JAVA_SHORT, packedPos);
            MemorySegment rSeg = arena.allocate(ValueLayout.JAVA_INT, 4);
            int rc = (int) AQUIFER_REFRESH_DIST.invokeExact(
                pSeg, rSeg, startX, startY, startZ, sizeX, sizeZ, x, y, z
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
