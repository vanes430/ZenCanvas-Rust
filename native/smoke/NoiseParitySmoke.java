import java.lang.foreign.Arena;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.SymbolLookup;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Locale;
import java.util.Random;

/**
 * CI parity smoke test for the native MC 26.1.2 noise & density-slice tape evaluator
 * ({@code native/src/canvas_stream_noise.c}). Self-contained: loads libcanvas_stream through
 * Panama FFM, builds bank/tape blobs, and compares every result bit-for-bit
 * ({@code Double.doubleToRawLongBits}) against Java reference ports of ImprovedNoise,
 * PerlinNoise, NormalNoise, BlendedNoise, Mth and DensityFunctions ops.
 */
public final class NoiseParitySmoke {
    // Mirrors the native ABI exports in libcanvas_stream.
    static final int MAGIC_BANK = 0x424E5343;    // "CSNB" little-endian
    static final int MAGIC_PROGRAM = 0x47575343; // "CSWG" little-endian

    static final int OP_CONST = 1;
    static final int OP_Y_CLAMPED_GRADIENT = 2;
    static final int OP_FLAT_CACHE = 3;
    static final int OP_ADD = 4;
    static final int OP_MUL = 5;
    static final int OP_MIN = 6;
    static final int OP_MAX = 7;
    static final int OP_MUL_IMM = 8;
    static final int OP_ADD_IMM = 9;
    static final int OP_CLAMP = 10;
    static final int OP_MAPPED = 11;
    static final int OP_RANGE_CHOICE = 12;
    static final int OP_NOISE = 13;
    static final int OP_WEIRD_SCALED = 14;
    static final int OP_BLENDED = 15;

    static final int MAP_ABS = 0;
    static final int MAP_SQUARE = 1;
    static final int MAP_CUBE = 2;
    static final int MAP_HALF_NEGATIVE = 3;
    static final int MAP_QUARTER_NEGATIVE = 4;
    static final int MAP_INVERT = 5;
    static final int MAP_SQUEEZE = 6;

    static final int RARITY_TYPE1 = 0;
    static final int RARITY_TYPE2 = 1;

    static long comparisons;
    static volatile double sink;

    public static void main(String[] args) throws Exception {
        String explicit = args.length > 0 ? args[0] : null;
        Native nat = Native.load(explicit);
        try {
            int abi = nat.noiseAbiVersion();
            if (abi != 2) throw new AssertionError("cs_noise_abi_version()=" + abi + ", expected 2");
            BankData data = buildBank();
            byte[] bankBlob = data.serialize();
            long bank = nat.createBank(bankBlob);
            if (bank == 0) throw new AssertionError("cs_noise_bank_create returned 0 for valid blob");
            try {
                testImproved(nat, bank, data);
                testPerlin(nat, bank, data);
                testNormal(nat, bank, data);
                testBlended(nat, bank, data);
                testTape(nat, bank, data);
                testValidation(nat, bank, bankBlob, data);
                testBenchmark(nat, bank, data);
            } finally {
                nat.destroyBank(bank);
            }
            if (comparisons < 10_000) {
                throw new AssertionError("expected >= 10,000 parity comparisons, got " + comparisons);
            }
            System.out.println("NoiseParitySmoke OK (" + comparisons + " bit-exact comparisons)");
        } finally {
            nat.close();
        }
    }

    // ---------------------------------------------------------------- helpers

    static String hex(double d) {
        return "0x" + Long.toHexString(Double.doubleToRawLongBits(d));
    }

    static void check(String what, double expected, double actual) {
        comparisons++;
        long eb = Double.doubleToRawLongBits(expected);
        long ab = Double.doubleToRawLongBits(actual);
        if (eb != ab) {
            throw new AssertionError(what + ": expected " + expected + " (" + hex(expected)
                + ") but got " + actual + " (" + hex(actual) + ")");
        }
    }

    static void expectZero(long handle, String what) {
        if (handle != 0) throw new AssertionError(what + ": expected 0, got " + handle);
    }

    static RuntimeException rethrow(Throwable t) {
        if (t instanceof RuntimeException re) return re;
        if (t instanceof Error e) throw e;
        return new RuntimeException(t);
    }

    // ---------------------------------------------------------------- Panama FFM binding

    static final class Native {
        final Arena arena;
        final MethodHandle noiseAbiVersion;
        final MethodHandle bankCreate;
        final MethodHandle bankDestroy;
        final MethodHandle programCreate;
        final MethodHandle programDestroy;
        final MethodHandle programScratchBytes;
        final MethodHandle sliceEval;
        final MethodHandle improvedBatch;
        final MethodHandle perlinBatch;
        final MethodHandle normalBatch;
        final MethodHandle blendedBatch;

        private Native(Arena arena, SymbolLookup lookup) {
            this.arena = arena;
            Linker linker = Linker.nativeLinker();
            this.noiseAbiVersion = linker.downcallHandle(sym(lookup, "cs_noise_abi_version"),
                FunctionDescriptor.of(ValueLayout.JAVA_INT), Linker.Option.critical(true));
            this.bankCreate = linker.downcallHandle(sym(lookup, "cs_noise_bank_create"),
                FunctionDescriptor.of(ValueLayout.JAVA_LONG, ValueLayout.ADDRESS, ValueLayout.JAVA_LONG),
                Linker.Option.critical(true));
            this.bankDestroy = linker.downcallHandle(sym(lookup, "cs_noise_bank_destroy"),
                FunctionDescriptor.ofVoid(ValueLayout.JAVA_LONG), Linker.Option.critical(true));
            this.programCreate = linker.downcallHandle(sym(lookup, "cs_wg_program_create"),
                FunctionDescriptor.of(ValueLayout.JAVA_LONG, ValueLayout.ADDRESS, ValueLayout.JAVA_LONG),
                Linker.Option.critical(true));
            this.programDestroy = linker.downcallHandle(sym(lookup, "cs_wg_program_destroy"),
                FunctionDescriptor.ofVoid(ValueLayout.JAVA_LONG), Linker.Option.critical(true));
            this.programScratchBytes = linker.downcallHandle(sym(lookup, "cs_wg_program_scratch_bytes"),
                FunctionDescriptor.of(ValueLayout.JAVA_LONG, ValueLayout.JAVA_LONG),
                Linker.Option.critical(true));
            this.sliceEval = linker.downcallHandle(sym(lookup, "cs_wg_slice_eval"),
                FunctionDescriptor.of(ValueLayout.JAVA_INT,
                    ValueLayout.JAVA_LONG, ValueLayout.JAVA_LONG, ValueLayout.ADDRESS,
                    ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                    ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                    ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                    ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                    ValueLayout.ADDRESS, ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.JAVA_LONG),
                Linker.Option.critical(true));
            this.improvedBatch = linker.downcallHandle(sym(lookup, "cs_wg_improved_batch"),
                FunctionDescriptor.of(ValueLayout.JAVA_INT,
                    ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT,
                    ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                    ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.JAVA_LONG),
                Linker.Option.critical(true));
            this.perlinBatch = linker.downcallHandle(sym(lookup, "cs_wg_perlin_batch"),
                FunctionDescriptor.of(ValueLayout.JAVA_INT,
                    ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT,
                    ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                    ValueLayout.JAVA_LONG),
                Linker.Option.critical(true));
            this.normalBatch = linker.downcallHandle(sym(lookup, "cs_wg_normal_batch"),
                FunctionDescriptor.of(ValueLayout.JAVA_INT,
                    ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT,
                    ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                    ValueLayout.JAVA_LONG),
                Linker.Option.critical(true));
            this.blendedBatch = linker.downcallHandle(sym(lookup, "cs_wg_blended_batch"),
                FunctionDescriptor.of(ValueLayout.JAVA_INT,
                    ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT,
                    ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS,
                    ValueLayout.JAVA_LONG),
                Linker.Option.critical(true));
        }

        static MemorySegment sym(SymbolLookup lookup, String name) {
            return lookup.find(name).orElseThrow(() -> new AssertionError("missing native symbol " + name));
        }

        static Native load(String explicitPath) {
            Path path = resolveLibrary(explicitPath);
            try {
                Arena arena = Arena.ofShared();
                SymbolLookup lookup = SymbolLookup.libraryLookup(path, arena);
                return new Native(arena, lookup);
            } catch (Throwable t) {
                throw new AssertionError("failed to load native library " + path, t);
            }
        }

        static Path resolveLibrary(String explicitPath) {
            List<String> candidates = new ArrayList<>();
            if (explicitPath != null && !explicitPath.isEmpty()) candidates.add(explicitPath);
            String prop = System.getProperty("canvas.stream.library");
            if (prop != null && !prop.isEmpty()) candidates.add(prop);
            prop = System.getProperty("canvas.noise.library");
            if (prop != null && !prop.isEmpty()) candidates.add(prop);
            String os = System.getProperty("os.name", "").toLowerCase(Locale.ROOT);
            String arch = System.getProperty("os.arch", "").toLowerCase(Locale.ROOT);
            String osName = os.contains("win") ? "windows" : (os.contains("mac") ? "macos" : "linux");
            String archName = (arch.equals("amd64") || arch.equals("x86_64")) ? "x64"
                : ((arch.equals("aarch64") || arch.equals("arm64")) ? "arm64" : arch);
            String libName = osName.equals("windows") ? "canvas_stream.dll"
                : (osName.equals("macos") ? "libcanvas_stream.dylib" : "libcanvas_stream.so");
            candidates.add("native/" + osName + "-" + archName + "/" + libName);
            candidates.add("native/lib/" + osName + "-" + archName + "/" + libName);
            for (String c : candidates) {
                Path p = Path.of(c);
                if (Files.isRegularFile(p)) return p.toAbsolutePath();
            }
            throw new AssertionError("libcanvas_stream not found; tried " + candidates);
        }

        void close() {
            arena.close();
        }

        int noiseAbiVersion() {
            try {
                return (int) noiseAbiVersion.invokeExact();
            } catch (Throwable t) {
                throw rethrow(t);
            }
        }

        long createBank(byte[] blob) {
            try (Arena a = Arena.ofConfined()) {
                MemorySegment seg = blob == null ? MemorySegment.NULL : allocBytes(a, blob);
                long len = blob == null ? 0L : (long) blob.length;
                return (long) bankCreate.invokeExact(seg, len);
            } catch (Throwable t) {
                throw rethrow(t);
            }
        }

        void destroyBank(long handle) {
            try {
                bankDestroy.invokeExact(handle);
            } catch (Throwable t) {
                throw rethrow(t);
            }
        }

        long createProgram(byte[] blob) {
            try (Arena a = Arena.ofConfined()) {
                MemorySegment seg = blob == null ? MemorySegment.NULL : allocBytes(a, blob);
                long len = blob == null ? 0L : (long) blob.length;
                return (long) programCreate.invokeExact(seg, len);
            } catch (Throwable t) {
                throw rethrow(t);
            }
        }

        void destroyProgram(long handle) {
            try {
                programDestroy.invokeExact(handle);
            } catch (Throwable t) {
                throw rethrow(t);
            }
        }

        long scratchBytes(long program) {
            try {
                return (long) programScratchBytes.invokeExact(program);
            } catch (Throwable t) {
                throw rethrow(t);
            }
        }

        int sliceEval(long bank, long program, MemorySegment flatCaches, int flatCount, int flatSize,
                      int firstNoiseX, int firstNoiseZ, int blockX, int blockZ, int y0, int dy,
                      MemorySegment out, int n, MemorySegment scratch, long scratchBytes) {
            try {
                return (int) sliceEval.invokeExact(bank, program, flatCaches, flatCount, flatSize,
                    firstNoiseX, firstNoiseZ, blockX, blockZ, y0, dy, out, n, scratch, scratchBytes);
            } catch (Throwable t) {
                throw rethrow(t);
            }
        }

        int improvedBatch(long bank, int id, MemorySegment x, MemorySegment y, MemorySegment z,
                          MemorySegment yScale, MemorySegment yFudge, MemorySegment out, long n) {
            try {
                return (int) improvedBatch.invokeExact(bank, id, x, y, z, yScale, yFudge, out, n);
            } catch (Throwable t) {
                throw rethrow(t);
            }
        }

        int perlinBatch(long bank, int id, MemorySegment x, MemorySegment y, MemorySegment z,
                        MemorySegment out, long n) {
            try {
                return (int) perlinBatch.invokeExact(bank, id, x, y, z, out, n);
            } catch (Throwable t) {
                throw rethrow(t);
            }
        }

        int normalBatch(long bank, int id, MemorySegment x, MemorySegment y, MemorySegment z,
                        MemorySegment out, long n) {
            try {
                return (int) normalBatch.invokeExact(bank, id, x, y, z, out, n);
            } catch (Throwable t) {
                throw rethrow(t);
            }
        }

        int blendedBatch(long bank, int id, MemorySegment blockX, MemorySegment blockY, MemorySegment blockZ,
                         MemorySegment out, long n) {
            try {
                return (int) blendedBatch.invokeExact(bank, id, blockX, blockY, blockZ, out, n);
            } catch (Throwable t) {
                throw rethrow(t);
            }
        }
    }

    static MemorySegment allocBytes(Arena arena, byte[] data) {
        MemorySegment seg = arena.allocate(data.length, 1L);
        for (int i = 0; i < data.length; i++) seg.set(ValueLayout.JAVA_BYTE, i, data[i]);
        return seg;
    }

    static MemorySegment allocDoubles(Arena arena, double[] data) {
        MemorySegment seg = arena.allocate((long) data.length * 8L, 8L);
        for (int i = 0; i < data.length; i++) seg.setAtIndex(ValueLayout.JAVA_DOUBLE, i, data[i]);
        return seg;
    }

    static double[] readDoubles(MemorySegment seg, int n) {
        double[] out = new double[n];
        for (int i = 0; i < n; i++) out[i] = seg.getAtIndex(ValueLayout.JAVA_DOUBLE, i);
        return out;
    }

    // ---------------------------------------------------------------- blob writer

    static final class BlobWriter {
        private byte[] buf = new byte[256];
        private int len;

        private void ensure(int extra) {
            if (len + extra > buf.length) {
                buf = Arrays.copyOf(buf, Math.max(buf.length * 2, len + extra));
            }
        }

        void u8(int v) {
            ensure(1);
            buf[len++] = (byte) v;
        }

        void u32(int v) {
            ensure(4);
            buf[len++] = (byte) v;
            buf[len++] = (byte) (v >>> 8);
            buf[len++] = (byte) (v >>> 16);
            buf[len++] = (byte) (v >>> 24);
        }

        void i32(int v) {
            u32(v);
        }

        void f64(double v) {
            long bits = Double.doubleToRawLongBits(v);
            ensure(8);
            for (int i = 0; i < 8; i++) buf[len++] = (byte) (bits >>> (8 * i));
        }

        void bytes(byte[] b) {
            ensure(b.length);
            System.arraycopy(b, 0, buf, len, b.length);
            len += b.length;
        }

        byte[] toByteArray() {
            return Arrays.copyOf(buf, len);
        }
    }

    // ---------------------------------------------------------------- Java reference Mth

    static final class RefMth {
        static double clamp(double value, double min, double max) {
            return value < min ? min : Math.min(value, max);
        }

        static double lerp(double alpha, double p0, double p1) {
            return p0 + alpha * (p1 - p0);
        }

        static double clampedLerp(double factor, double min, double max) {
            if (factor < 0.0) return min;
            return factor > 1.0 ? max : lerp(factor, min, max);
        }

        static double inverseLerp(double value, double min, double max) {
            return (value - min) / (max - min);
        }

        static double clampedMap(double value, double fromMin, double fromMax, double toMin, double toMax) {
            return clampedLerp(inverseLerp(value, fromMin, fromMax), toMin, toMax);
        }

        static long lfloor(double v) {
            return (long) Math.floor(v);
        }
    }

    // ---------------------------------------------------------------- Java reference noise

    static final class RefImprovedNoise {
        static final double[] FLAT_SIMPLEX_GRAD = new double[]{
            1, 1, 0, 0,
            -1, 1, 0, 0,
            1, -1, 0, 0,
            -1, -1, 0, 0,
            1, 0, 1, 0,
            -1, 0, 1, 0,
            1, 0, -1, 0,
            -1, 0, -1, 0,
            0, 1, 1, 0,
            0, -1, 1, 0,
            0, 1, -1, 0,
            0, -1, -1, 0,
            1, 1, 0, 0,
            0, -1, 1, 0,
            -1, 1, 0, 0,
            0, -1, -1, 0,
        };

        final byte[] p;
        final double xo;
        final double yo;
        final double zo;

        RefImprovedNoise(double xo, double yo, double zo, byte[] p) {
            this.xo = xo;
            this.yo = yo;
            this.zo = zo;
            this.p = p;
        }

        double noise(double _x, double _y, double _z) {
            return noise(_x, _y, _z, 0.0, 0.0);
        }

        double noise(double _x, double _y, double _z, double yScale, double yFudge) {
            double x = _x + this.xo;
            double y = _y + this.yo;
            double z = _z + this.zo;
            double xf = Math.floor(x);
            double yf = Math.floor(y);
            double zf = Math.floor(z);
            double xr = x - xf;
            double yr = y - yf;
            double zr = z - zf;
            double yrFudge;
            if (yScale != 0.0) {
                double fudgeLimit;
                if (yFudge >= 0.0 && yFudge < yr) {
                    fudgeLimit = yFudge;
                } else {
                    fudgeLimit = yr;
                }
                yrFudge = Math.floor(fudgeLimit / yScale + 1.0E-7F) * yScale;
            } else {
                yrFudge = 0.0;
            }
            return this.sampleAndLerp((int) xf, (int) yf, (int) zf, xr, yr - yrFudge, zr, yr);
        }

        private double sampleAndLerp(int x, int y, int z, double xr, double yr, double zr, double yrOriginal) {
            final int var0 = x & 0xFF;
            final int var1 = (x + 1) & 0xFF;
            final int var2 = this.p[var0] & 0xFF;
            final int var3 = this.p[var1] & 0xFF;
            final int var4 = (var2 + y) & 0xFF;
            final int var5 = (var3 + y) & 0xFF;
            final int var6 = (var2 + y + 1) & 0xFF;
            final int var7 = (var3 + y + 1) & 0xFF;
            final int var8 = this.p[var4] & 0xFF;
            final int var9 = this.p[var5] & 0xFF;
            final int var10 = this.p[var6] & 0xFF;
            final int var11 = this.p[var7] & 0xFF;

            final int var12 = (var8 + z) & 0xFF;
            final int var13 = (var9 + z) & 0xFF;
            final int var14 = (var10 + z) & 0xFF;
            final int var15 = (var11 + z) & 0xFF;
            final int var16 = (var8 + z + 1) & 0xFF;
            final int var17 = (var9 + z + 1) & 0xFF;
            final int var18 = (var10 + z + 1) & 0xFF;
            final int var19 = (var11 + z + 1) & 0xFF;
            final int var20 = (this.p[var12] & 15) << 2;
            final int var21 = (this.p[var13] & 15) << 2;
            final int var22 = (this.p[var14] & 15) << 2;
            final int var23 = (this.p[var15] & 15) << 2;
            final int var24 = (this.p[var16] & 15) << 2;
            final int var25 = (this.p[var17] & 15) << 2;
            final int var26 = (this.p[var18] & 15) << 2;
            final int var27 = (this.p[var19] & 15) << 2;
            final double var60 = xr - 1.0;
            final double var61 = yr - 1.0;
            final double var62 = zr - 1.0;
            final double var87 = FLAT_SIMPLEX_GRAD[(var20) | 0] * xr + FLAT_SIMPLEX_GRAD[(var20) | 1] * yr + FLAT_SIMPLEX_GRAD[(var20) | 2] * zr;
            final double var88 = FLAT_SIMPLEX_GRAD[(var21) | 0] * var60 + FLAT_SIMPLEX_GRAD[(var21) | 1] * yr + FLAT_SIMPLEX_GRAD[(var21) | 2] * zr;
            final double var89 = FLAT_SIMPLEX_GRAD[(var22) | 0] * xr + FLAT_SIMPLEX_GRAD[(var22) | 1] * var61 + FLAT_SIMPLEX_GRAD[(var22) | 2] * zr;
            final double var90 = FLAT_SIMPLEX_GRAD[(var23) | 0] * var60 + FLAT_SIMPLEX_GRAD[(var23) | 1] * var61 + FLAT_SIMPLEX_GRAD[(var23) | 2] * zr;
            final double var91 = FLAT_SIMPLEX_GRAD[(var24) | 0] * xr + FLAT_SIMPLEX_GRAD[(var24) | 1] * yr + FLAT_SIMPLEX_GRAD[(var24) | 2] * var62;
            final double var92 = FLAT_SIMPLEX_GRAD[(var25) | 0] * var60 + FLAT_SIMPLEX_GRAD[(var25) | 1] * yr + FLAT_SIMPLEX_GRAD[(var25) | 2] * var62;
            final double var93 = FLAT_SIMPLEX_GRAD[(var26) | 0] * xr + FLAT_SIMPLEX_GRAD[(var26) | 1] * var61 + FLAT_SIMPLEX_GRAD[(var26) | 2] * var62;
            final double var94 = FLAT_SIMPLEX_GRAD[(var27) | 0] * var60 + FLAT_SIMPLEX_GRAD[(var27) | 1] * var61 + FLAT_SIMPLEX_GRAD[(var27) | 2] * var62;

            final double var95 = xr * 6.0 - 15.0;
            final double var96 = yrOriginal * 6.0 - 15.0;
            final double var97 = zr * 6.0 - 15.0;
            final double var98 = xr * var95 + 10.0;
            final double var99 = yrOriginal * var96 + 10.0;
            final double var100 = zr * var97 + 10.0;
            final double var101 = xr * xr * xr * var98;
            final double var102 = yrOriginal * yrOriginal * yrOriginal * var99;
            final double var103 = zr * zr * zr * var100;

            final double var113 = var87 + var101 * (var88 - var87);
            final double var114 = var93 + var101 * (var94 - var93);
            final double var115 = var91 + var101 * (var92 - var91);
            final double var116 = var89 + var101 * (var90 - var89);
            final double var117 = var114 - var115;
            final double var118 = var102 * (var116 - var113);
            final double var119 = var102 * var117;
            final double var120 = var113 + var118;
            final double var121 = var115 + var119;
            return var120 + (var103 * (var121 - var120));
        }
    }

    static final class RefPerlinNoise {
        final RefImprovedNoise[] noiseLevels;
        final double[] amplitudes;
        final double lowestFreqInputFactor;
        final double lowestFreqValueFactor;

        RefPerlinNoise(int firstOctave, double[] amplitudes, RefImprovedNoise[] noiseLevels) {
            this.amplitudes = amplitudes;
            this.noiseLevels = noiseLevels;
            int octaves = amplitudes.length;
            int zeroOctaveIndex = -firstOctave;
            this.lowestFreqInputFactor = Math.pow(2.0, -zeroOctaveIndex);
            this.lowestFreqValueFactor = Math.pow(2.0, octaves - 1) / (Math.pow(2.0, octaves) - 1.0);
        }

        double getValue(double x, double y, double z) {
            double d = 0.0;
            double factor = this.lowestFreqInputFactor;
            double valueFactor = this.lowestFreqValueFactor;
            for (int octave = 0; octave < this.noiseLevels.length; ++octave) {
                RefImprovedNoise noiseLevel = this.noiseLevels[octave];
                if (noiseLevel != null) {
                    double g = noiseLevel.noise(
                        wrap(x * factor), wrap(y * factor), wrap(z * factor), 0.0, 0.0
                    );
                    d += this.amplitudes[octave] * g * valueFactor;
                }
                factor *= 2.0;
                valueFactor /= 2.0;
            }
            return d;
        }

        RefImprovedNoise getOctaveNoise(int i) {
            return this.noiseLevels[this.noiseLevels.length - 1 - i];
        }

        static double wrap(double x) {
            return x - RefMth.lfloor(x / 3.3554432E7 + 0.5) * 3.3554432E7;
        }
    }

    static final class RefNormalNoise {
        static final double INPUT_FACTOR = 1.0181268882175227;

        final RefPerlinNoise first;
        final RefPerlinNoise second;
        final double valueFactor;

        RefNormalNoise(RefPerlinNoise first, RefPerlinNoise second, double[] amplitudes) {
            this.first = first;
            this.second = second;
            int minOctave = Integer.MAX_VALUE;
            int maxOctave = Integer.MIN_VALUE;
            for (int i = 0; i < amplitudes.length; i++) {
                double amplitude = amplitudes[i];
                if (amplitude != 0.0) {
                    minOctave = Math.min(minOctave, i);
                    maxOctave = Math.max(maxOctave, i);
                }
            }
            this.valueFactor = 0.16666666666666666 / expectedDeviation(maxOctave - minOctave);
        }

        static double expectedDeviation(int octaveSpan) {
            return 0.1 * (1.0 + 1.0 / (octaveSpan + 1));
        }

        double getValue(double x, double y, double z) {
            double x2 = x * 1.0181268882175227;
            double y2 = y * 1.0181268882175227;
            double z2 = z * 1.0181268882175227;
            return (this.first.getValue(x, y, z) + this.second.getValue(x2, y2, z2)) * this.valueFactor;
        }
    }

    static final class RefBlendedNoise {
        final RefPerlinNoise minLimitNoise;
        final RefPerlinNoise maxLimitNoise;
        final RefPerlinNoise mainNoise;
        final double xzScale;
        final double yScale;
        final double xzFactor;
        final double yFactor;
        final double smearScaleMultiplier;
        final double xzMultiplier;
        final double yMultiplier;

        RefBlendedNoise(RefPerlinNoise minLimitNoise, RefPerlinNoise maxLimitNoise, RefPerlinNoise mainNoise,
                        double xzScale, double yScale, double xzFactor, double yFactor, double smearScaleMultiplier) {
            this.minLimitNoise = minLimitNoise;
            this.maxLimitNoise = maxLimitNoise;
            this.mainNoise = mainNoise;
            this.xzScale = xzScale;
            this.yScale = yScale;
            this.xzFactor = xzFactor;
            this.yFactor = yFactor;
            this.smearScaleMultiplier = smearScaleMultiplier;
            this.xzMultiplier = 684.412 * this.xzScale;
            this.yMultiplier = 684.412 * this.yScale;
        }

        double compute(int blockX, int blockY, int blockZ) {
            double limitX = blockX * this.xzMultiplier;
            double limitY = blockY * this.yMultiplier;
            double limitZ = blockZ * this.xzMultiplier;
            double mainX = limitX / this.xzFactor;
            double mainY = limitY / this.yFactor;
            double mainZ = limitZ / this.xzFactor;
            double limitSmear = this.yMultiplier * this.smearScaleMultiplier;
            double mainSmear = limitSmear / this.yFactor;
            double blendMin = 0.0;
            double blendMax = 0.0;
            double mainNoiseValue = 0.0;
            double pow = 1.0;

            for (int i = 0; i < 8; i++) {
                RefImprovedNoise noise = this.mainNoise.getOctaveNoise(i);
                if (noise != null) {
                    mainNoiseValue += noise.noise(
                            RefPerlinNoise.wrap(mainX * pow), RefPerlinNoise.wrap(mainY * pow),
                            RefPerlinNoise.wrap(mainZ * pow), mainSmear * pow, mainY * pow
                        ) / pow;
                }
                pow /= 2.0;
            }

            double factor = (mainNoiseValue / 10.0 + 1.0) / 2.0;
            boolean isMax = factor >= 1.0;
            boolean isMin = factor <= 0.0;
            pow = 1.0;

            for (int i = 0; i < 16; i++) {
                double wx = RefPerlinNoise.wrap(limitX * pow);
                double wy = RefPerlinNoise.wrap(limitY * pow);
                double wz = RefPerlinNoise.wrap(limitZ * pow);
                double yScalePow = limitSmear * pow;
                if (!isMax) {
                    RefImprovedNoise minNoise = this.minLimitNoise.getOctaveNoise(i);
                    if (minNoise != null) {
                        blendMin += minNoise.noise(wx, wy, wz, yScalePow, limitY * pow) / pow;
                    }
                }
                if (!isMin) {
                    RefImprovedNoise maxNoise = this.maxLimitNoise.getOctaveNoise(i);
                    if (maxNoise != null) {
                        blendMax += maxNoise.noise(wx, wy, wz, yScalePow, limitY * pow) / pow;
                    }
                }
                pow /= 2.0;
            }

            return RefMth.clampedLerp(factor, blendMin / 512.0, blendMax / 512.0) / 128.0;
        }

        double factorAt(int blockX, int blockY, int blockZ) {
            double limitX = blockX * this.xzMultiplier;
            double limitY = blockY * this.yMultiplier;
            double limitZ = blockZ * this.xzMultiplier;
            double mainX = limitX / this.xzFactor;
            double mainY = limitY / this.yFactor;
            double mainZ = limitZ / this.xzFactor;
            double limitSmear = this.yMultiplier * this.smearScaleMultiplier;
            double mainSmear = limitSmear / this.yFactor;
            double mainNoiseValue = 0.0;
            double pow = 1.0;
            for (int i = 0; i < 8; i++) {
                RefImprovedNoise noise = this.mainNoise.getOctaveNoise(i);
                if (noise != null) {
                    mainNoiseValue += noise.noise(
                            RefPerlinNoise.wrap(mainX * pow), RefPerlinNoise.wrap(mainY * pow),
                            RefPerlinNoise.wrap(mainZ * pow), mainSmear * pow, mainY * pow
                        ) / pow;
                }
                pow /= 2.0;
            }
            return (mainNoiseValue / 10.0 + 1.0) / 2.0;
        }
    }

    // ---------------------------------------------------------------- bank builders

    static RefImprovedNoise makeImproved(long seed) {
        Random random = new Random(seed);
        double xo = random.nextDouble() * 256.0;
        double yo = random.nextDouble() * 256.0;
        double zo = random.nextDouble() * 256.0;
        byte[] p = new byte[256];
        for (int i = 0; i < 256; i++) p[i] = (byte) i;
        for (int i = 0; i < 256; i++) {
            int offset = random.nextInt(256 - i);
            byte tmp = p[i];
            p[i] = p[i + offset];
            p[i + offset] = tmp;
        }
        return new RefImprovedNoise(xo, yo, zo, p);
    }

    static RefImprovedNoise makeImprovedZeroOffsets(long seed) {
        RefImprovedNoise base = makeImproved(seed);
        return new RefImprovedNoise(0.0, 0.0, 0.0, base.p);
    }

    static RefImprovedNoise makeImprovedIdentity() {
        byte[] p = new byte[256];
        for (int i = 0; i < 256; i++) p[i] = (byte) i;
        return new RefImprovedNoise(0.0, 0.0, 0.0, p);
    }

    static RefPerlinNoise makePerlin(int firstOctave, double[] amplitudes, long seedBase) {
        RefImprovedNoise[] levels = new RefImprovedNoise[amplitudes.length];
        for (int i = 0; i < amplitudes.length; i++) {
            if (amplitudes[i] != 0.0) levels[i] = makeImproved(seedBase + i * 1_000_003L);
        }
        return new RefPerlinNoise(firstOctave, amplitudes.clone(), levels);
    }

    static RefNormalNoise makeNormal(int firstOctave, double[] amplitudes, long seed) {
        RefPerlinNoise first = makePerlin(firstOctave, amplitudes, seed);
        RefPerlinNoise second = makePerlin(firstOctave, amplitudes, seed + 7_919L);
        return new RefNormalNoise(first, second, amplitudes);
    }

    static double[] filled(int n, double value) {
        double[] a = new double[n];
        Arrays.fill(a, value);
        return a;
    }

    static double[] alternating(int n, double a, double b) {
        double[] r = new double[n];
        for (int i = 0; i < n; i++) r[i] = (i & 1) == 0 ? a : b;
        return r;
    }

    static final class BankData {
        final List<RefImprovedNoise> improved = new ArrayList<>();
        final List<RefPerlinNoise> perlin = new ArrayList<>();
        final List<RefNormalNoise> normal = new ArrayList<>();
        final List<RefBlendedNoise> blended = new ArrayList<>();

        int addImproved(RefImprovedNoise n) {
            improved.add(n);
            return improved.size() - 1;
        }

        int addPerlin(RefPerlinNoise n) {
            perlin.add(n);
            return perlin.size() - 1;
        }

        int addNormal(RefNormalNoise n) {
            normal.add(n);
            return normal.size() - 1;
        }

        int addBlended(RefBlendedNoise n) {
            blended.add(n);
            return blended.size() - 1;
        }

        RefNormalNoise[] normalArray() {
            return normal.toArray(new RefNormalNoise[0]);
        }

        RefBlendedNoise[] blendedArray() {
            return blended.toArray(new RefBlendedNoise[0]);
        }

        byte[] serialize() {
            BlobWriter w = new BlobWriter();
            w.u32(MAGIC_BANK);
            w.u32(1);
            w.u32(improved.size());
            w.u32(perlin.size());
            w.u32(normal.size());
            w.u32(blended.size());
            for (RefImprovedNoise n : improved) writeImproved(w, n);
            for (RefPerlinNoise p : perlin) writePerlin(w, p);
            for (RefNormalNoise n : normal) {
                w.f64(n.valueFactor);
                writePerlin(w, n.first);
                writePerlin(w, n.second);
            }
            for (RefBlendedNoise b : blended) {
                w.f64(b.xzScale);
                w.f64(b.yScale);
                w.f64(b.xzFactor);
                w.f64(b.yFactor);
                w.f64(b.smearScaleMultiplier);
                writePerlin(w, b.minLimitNoise);
                writePerlin(w, b.maxLimitNoise);
                writePerlin(w, b.mainNoise);
            }
            return w.toByteArray();
        }

        static void writeImproved(BlobWriter w, RefImprovedNoise n) {
            w.f64(n.xo);
            w.f64(n.yo);
            w.f64(n.zo);
            w.bytes(n.p);
        }

        static void writePerlin(BlobWriter w, RefPerlinNoise p) {
            w.f64(p.lowestFreqInputFactor);
            w.f64(p.lowestFreqValueFactor);
            w.u32(p.amplitudes.length);
            for (int i = 0; i < p.amplitudes.length; i++) {
                w.f64(p.amplitudes[i]);
                RefImprovedNoise level = p.noiseLevels[i];
                w.u8(level != null ? 1 : 0);
                if (level != null) writeImproved(w, level);
            }
        }
    }

    static BankData buildBank() {
        BankData data = new BankData();

        // improved bank: 0..1 random offsets, 2..3 zero offsets (for y-fudge control)
        data.addImproved(makeImproved(101L));
        data.addImproved(makeImproved(202L));
        data.addImproved(makeImprovedZeroOffsets(303L));
        data.addImproved(makeImprovedIdentity());

        // perlin bank
        RefPerlinNoise p0 = makePerlin(-4, new double[]{1.0}, 1000L);
        RefPerlinNoise p1 = makePerlin(-4, new double[]{1.0, 0.5, 0.25, 0.125}, 2000L);
        RefPerlinNoise p2 = makePerlin(-4, new double[]{1.0, 0.0, 0.5, 0.0, 0.25}, 3000L);
        RefPerlinNoise p3 = makePerlin(-2, new double[]{0.0, 0.0, 0.0}, 4000L);
        RefPerlinNoise p4 = makePerlin(-15, filled(16, 1.0), 5000L);
        RefPerlinNoise p5 = makePerlin(-7, filled(8, 1.0), 6000L);
        RefPerlinNoise p6 = makePerlin(-7, filled(8, 1000.0), 7000L);
        RefPerlinNoise p7 = makePerlin(-15, alternating(16, 0.0, 1.0), 8000L);
        RefPerlinNoise p8 = makePerlin(-7, alternating(8, 0.0, 1.0), 9000L);
        RefPerlinNoise p9 = makePerlin(-15, filled(16, 1.0), 10000L);
        data.addPerlin(p0);
        data.addPerlin(p1);
        data.addPerlin(p2);
        data.addPerlin(p3);
        data.addPerlin(p4);
        data.addPerlin(p5);
        data.addPerlin(p6);
        data.addPerlin(p7);
        data.addPerlin(p8);
        data.addPerlin(p9);

        // normal bank
        data.addNormal(makeNormal(-4, new double[]{1.0, 0.5, 0.25, 0.125}, 20000L));
        data.addNormal(makeNormal(-4, new double[]{1.0}, 21000L));
        data.addNormal(makeNormal(-4, new double[]{1.0, 0.0, 0.5, 0.0, 0.25}, 22000L));
        data.addNormal(makeNormal(-4, new double[]{0.0, 0.0, 0.0}, 23000L));
        data.addNormal(makeNormal(-4, new double[]{0.5, 0.25, 0.125, 0.0625, 0.03125}, 24000L));

        // blended bank
        // 0: MC overworld params, standard octaves
        data.addBlended(new RefBlendedNoise(p4, p9, p5, 0.25, 0.125, 80.0, 160.0, 8.0));
        // 1: extreme mainNoise amplitudes to hit factor >= 1.0 / <= 0.0 branches
        data.addBlended(new RefBlendedNoise(p4, p9, p6, 0.25, 0.125, 80.0, 160.0, 8.0));
        // 2: null octaves in min/main perlin noises
        data.addBlended(new RefBlendedNoise(p7, p9, p8, 0.25, 0.125, 80.0, 160.0, 8.0));
        // 3: nether-like params (used by the benchmark's out-of-range branch)
        data.addBlended(new RefBlendedNoise(p4, p9, p5, 0.25, 0.375, 80.0, 60.0, 8.0));
        return data;
    }

    // ---------------------------------------------------------------- tape builder + Java ref

    static final class EvalContext {
        int blockX;
        int blockY;
        int blockZ;
        double[] flatCaches;
        int flatCount;
        int flatSize;
        int firstNoiseX;
        int firstNoiseZ;
    }

    static final class RefNode {
        final int index;
        final int op;
        RefNode a;
        RefNode b;
        RefNode c;
        double d0;
        double d1;
        int i0;
        int i1;
        int u0;
        int u1;
        RefNormalNoise[] normals;
        RefBlendedNoise[] blendeds;

        RefNode(int index, int op) {
            this.index = index;
            this.op = op;
        }

        double eval(EvalContext ctx) {
            switch (op) {
                case OP_CONST:
                    return d0;
                case OP_Y_CLAMPED_GRADIENT:
                    return RefMth.clampedMap(ctx.blockY, i0, i1, d0, d1);
                case OP_FLAT_CACHE: {
                    int quartX = ctx.blockX >> 2;
                    int quartZ = ctx.blockZ >> 2;
                    int x = quartX - ctx.firstNoiseX;
                    int z = quartZ - ctx.firstNoiseZ;
                    if (ctx.flatCaches == null || ctx.flatCount <= 0 || ctx.flatSize <= 0
                        || x < 0 || z < 0 || x >= ctx.flatSize || z >= ctx.flatSize) {
                        throw new IllegalStateException("FlatCache out of bounds x=" + x + " z=" + z);
                    }
                    if (u0 < 0 || u0 >= ctx.flatCount) {
                        throw new IllegalStateException("flatIdx out of range " + u0);
                    }
                    return ctx.flatCaches[u0 * ctx.flatSize * ctx.flatSize + x + z * ctx.flatSize];
                }
                case OP_ADD:
                    return a.eval(ctx) + b.eval(ctx);
                case OP_MUL: {
                    double v1 = a.eval(ctx);
                    return v1 == 0.0 ? 0.0 : v1 * b.eval(ctx);
                }
                case OP_MIN:
                    return Math.min(a.eval(ctx), b.eval(ctx));
                case OP_MAX:
                    return Math.max(a.eval(ctx), b.eval(ctx));
                case OP_MUL_IMM:
                    return a.eval(ctx) * d0;
                case OP_ADD_IMM:
                    return a.eval(ctx) + d0;
                case OP_CLAMP:
                    return RefMth.clamp(a.eval(ctx), d0, d1);
                case OP_MAPPED:
                    return mapped(u0, a.eval(ctx));
                case OP_RANGE_CHOICE: {
                    double v = a.eval(ctx);
                    return v >= d0 && v < d1 ? b.eval(ctx) : c.eval(ctx);
                }
                case OP_NOISE:
                    return normals[u0].getValue(ctx.blockX * d0, ctx.blockY * d1, ctx.blockZ * d0);
                case OP_WEIRD_SCALED: {
                    double input = a.eval(ctx);
                    double rarity = rarity(u1, input);
                    return rarity * Math.abs(normals[u0].getValue(
                        ctx.blockX / rarity, ctx.blockY / rarity, ctx.blockZ / rarity));
                }
                case OP_BLENDED:
                    return blendeds[u0].compute(ctx.blockX, ctx.blockY, ctx.blockZ);
                default:
                    throw new IllegalStateException("bad opcode " + op);
            }
        }

        static double mapped(int type, double input) {
            switch (type) {
                case MAP_ABS:
                    return Math.abs(input);
                case MAP_SQUARE:
                    return input * input;
                case MAP_CUBE:
                    return input * input * input;
                case MAP_HALF_NEGATIVE:
                    return input > 0.0 ? input : input * 0.5;
                case MAP_QUARTER_NEGATIVE:
                    return input > 0.0 ? input : input * 0.25;
                case MAP_INVERT:
                    return 1.0 / input;
                case MAP_SQUEEZE: {
                    double c = RefMth.clamp(input, -1.0, 1.0);
                    return c / 2.0 - c * c * c / 24.0;
                }
                default:
                    throw new IllegalStateException("bad mapped type " + type);
            }
        }

        static double rarity(int type, double rarityFactor) {
            if (type == RARITY_TYPE1) {
                if (rarityFactor < -0.5) return 0.75;
                if (rarityFactor < 0.0) return 1.0;
                return rarityFactor < 0.5 ? 1.5 : 2.0;
            } else {
                if (rarityFactor < -0.75) return 0.5;
                if (rarityFactor < -0.5) return 0.75;
                if (rarityFactor < 0.5) return 1.0;
                return rarityFactor < 0.75 ? 2.0 : 3.0;
            }
        }
    }

    static final class TapeBuilder {
        final BlobWriter nodesBlob = new BlobWriter();
        final List<RefNode> nodes = new ArrayList<>();
        final RefNormalNoise[] normals;
        final RefBlendedNoise[] blendeds;

        TapeBuilder(RefNormalNoise[] normals, RefBlendedNoise[] blendeds) {
            this.normals = normals;
            this.blendeds = blendeds;
        }

        private RefNode newNode(int op) {
            RefNode n = new RefNode(nodes.size(), op);
            n.normals = normals;
            n.blendeds = blendeds;
            nodes.add(n);
            return n;
        }

        RefNode constant(double v) {
            RefNode n = newNode(OP_CONST);
            n.d0 = v;
            nodesBlob.u8(OP_CONST);
            nodesBlob.f64(v);
            return n;
        }

        RefNode yGradient(int fromY, int toY, double fromValue, double toValue) {
            RefNode n = newNode(OP_Y_CLAMPED_GRADIENT);
            n.i0 = fromY;
            n.i1 = toY;
            n.d0 = fromValue;
            n.d1 = toValue;
            nodesBlob.u8(OP_Y_CLAMPED_GRADIENT);
            nodesBlob.i32(fromY);
            nodesBlob.i32(toY);
            nodesBlob.f64(fromValue);
            nodesBlob.f64(toValue);
            return n;
        }

        RefNode flatCache(int flatIdx) {
            RefNode n = newNode(OP_FLAT_CACHE);
            n.u0 = flatIdx;
            nodesBlob.u8(OP_FLAT_CACHE);
            nodesBlob.u32(flatIdx);
            return n;
        }

        RefNode add(RefNode a, RefNode b) {
            RefNode n = newNode(OP_ADD);
            n.a = a;
            n.b = b;
            nodesBlob.u8(OP_ADD);
            nodesBlob.u32(a.index);
            nodesBlob.u32(b.index);
            return n;
        }

        RefNode mul(RefNode a, RefNode b) {
            RefNode n = newNode(OP_MUL);
            n.a = a;
            n.b = b;
            nodesBlob.u8(OP_MUL);
            nodesBlob.u32(a.index);
            nodesBlob.u32(b.index);
            return n;
        }

        RefNode min(RefNode a, RefNode b) {
            RefNode n = newNode(OP_MIN);
            n.a = a;
            n.b = b;
            nodesBlob.u8(OP_MIN);
            nodesBlob.u32(a.index);
            nodesBlob.u32(b.index);
            return n;
        }

        RefNode max(RefNode a, RefNode b) {
            RefNode n = newNode(OP_MAX);
            n.a = a;
            n.b = b;
            nodesBlob.u8(OP_MAX);
            nodesBlob.u32(a.index);
            nodesBlob.u32(b.index);
            return n;
        }

        RefNode mulImm(RefNode a, double imm) {
            RefNode n = newNode(OP_MUL_IMM);
            n.a = a;
            n.d0 = imm;
            nodesBlob.u8(OP_MUL_IMM);
            nodesBlob.u32(a.index);
            nodesBlob.f64(imm);
            return n;
        }

        RefNode addImm(RefNode a, double imm) {
            RefNode n = newNode(OP_ADD_IMM);
            n.a = a;
            n.d0 = imm;
            nodesBlob.u8(OP_ADD_IMM);
            nodesBlob.u32(a.index);
            nodesBlob.f64(imm);
            return n;
        }

        RefNode clamp(RefNode a, double min, double max) {
            RefNode n = newNode(OP_CLAMP);
            n.a = a;
            n.d0 = min;
            n.d1 = max;
            nodesBlob.u8(OP_CLAMP);
            nodesBlob.u32(a.index);
            nodesBlob.f64(min);
            nodesBlob.f64(max);
            return n;
        }

        RefNode mapped(int subtype, RefNode a) {
            RefNode n = newNode(OP_MAPPED);
            n.a = a;
            n.u0 = subtype;
            nodesBlob.u8(OP_MAPPED);
            nodesBlob.u32(a.index);
            nodesBlob.u8(subtype);
            return n;
        }

        RefNode rangeChoice(RefNode input, double minInclusive, double maxExclusive,
                            RefNode inRange, RefNode outOfRange) {
            RefNode n = newNode(OP_RANGE_CHOICE);
            n.a = input;
            n.b = inRange;
            n.c = outOfRange;
            n.d0 = minInclusive;
            n.d1 = maxExclusive;
            nodesBlob.u8(OP_RANGE_CHOICE);
            nodesBlob.u32(input.index);
            nodesBlob.u32(inRange.index);
            nodesBlob.u32(outOfRange.index);
            nodesBlob.f64(minInclusive);
            nodesBlob.f64(maxExclusive);
            return n;
        }

        RefNode noise(int normalId, double xzScale, double yScale) {
            RefNode n = newNode(OP_NOISE);
            n.u0 = normalId;
            n.d0 = xzScale;
            n.d1 = yScale;
            nodesBlob.u8(OP_NOISE);
            nodesBlob.u32(normalId);
            nodesBlob.f64(xzScale);
            nodesBlob.f64(yScale);
            return n;
        }

        RefNode weirdScaled(RefNode input, int normalId, int rarityType) {
            RefNode n = newNode(OP_WEIRD_SCALED);
            n.a = input;
            n.u0 = normalId;
            n.u1 = rarityType;
            nodesBlob.u8(OP_WEIRD_SCALED);
            nodesBlob.u32(input.index);
            nodesBlob.u32(normalId);
            nodesBlob.u32(rarityType);
            return n;
        }

        RefNode blended(int blendedId) {
            RefNode n = newNode(OP_BLENDED);
            n.u0 = blendedId;
            nodesBlob.u8(OP_BLENDED);
            nodesBlob.u32(blendedId);
            return n;
        }

        byte[] build(RefNode root) {
            BlobWriter out = new BlobWriter();
            out.u32(MAGIC_PROGRAM);
            out.u32(1);
            out.u32(nodes.size());
            out.u32(root.index);
            out.bytes(nodesBlob.toByteArray());
            return out.toByteArray();
        }
    }

    // ---------------------------------------------------------------- native eval wrappers

    static double[] nativeImprovedBatch(Native nat, long bank, int id,
                                        double[] x, double[] y, double[] z,
                                        double[] yScale, double[] yFudge) {
        int n = x.length;
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment sx = allocDoubles(arena, x);
            MemorySegment sy = allocDoubles(arena, y);
            MemorySegment sz = allocDoubles(arena, z);
            MemorySegment sys = allocDoubles(arena, yScale);
            MemorySegment syf = allocDoubles(arena, yFudge);
            MemorySegment sout = arena.allocate((long) n * 8L, 8L);
            int rc = nat.improvedBatch(bank, id, sx, sy, sz, sys, syf, sout, n);
            if (rc != 0) throw new AssertionError("cs_wg_improved_batch rc=" + rc + " id=" + id);
            return readDoubles(sout, n);
        }
    }

    static double[] nativePerlinBatch(Native nat, long bank, int id, double[] x, double[] y, double[] z) {
        int n = x.length;
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment sx = allocDoubles(arena, x);
            MemorySegment sy = allocDoubles(arena, y);
            MemorySegment sz = allocDoubles(arena, z);
            MemorySegment sout = arena.allocate((long) n * 8L, 8L);
            int rc = nat.perlinBatch(bank, id, sx, sy, sz, sout, n);
            if (rc != 0) throw new AssertionError("cs_wg_perlin_batch rc=" + rc + " id=" + id);
            return readDoubles(sout, n);
        }
    }

    static double[] nativeNormalBatch(Native nat, long bank, int id, double[] x, double[] y, double[] z) {
        int n = x.length;
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment sx = allocDoubles(arena, x);
            MemorySegment sy = allocDoubles(arena, y);
            MemorySegment sz = allocDoubles(arena, z);
            MemorySegment sout = arena.allocate((long) n * 8L, 8L);
            int rc = nat.normalBatch(bank, id, sx, sy, sz, sout, n);
            if (rc != 0) throw new AssertionError("cs_wg_normal_batch rc=" + rc + " id=" + id);
            return readDoubles(sout, n);
        }
    }

    static double[] nativeBlendedBatch(Native nat, long bank, int id,
                                       double[] bx, double[] by, double[] bz) {
        int n = bx.length;
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment sx = allocDoubles(arena, bx);
            MemorySegment sy = allocDoubles(arena, by);
            MemorySegment sz = allocDoubles(arena, bz);
            MemorySegment sout = arena.allocate((long) n * 8L, 8L);
            int rc = nat.blendedBatch(bank, id, sx, sy, sz, sout, n);
            if (rc != 0) throw new AssertionError("cs_wg_blended_batch rc=" + rc + " id=" + id);
            return readDoubles(sout, n);
        }
    }

    static long createProgram(Native nat, byte[] blob) {
        long p = nat.createProgram(blob);
        if (p == 0) throw new AssertionError("cs_wg_program_create returned 0");
        return p;
    }

    static double[] evalSliceWithProgram(Native nat, long bank, long program, long scratchBytes,
                                         double[] flatCaches, int flatCount, int flatSize,
                                         int firstNoiseX, int firstNoiseZ, int blockX, int blockZ,
                                         int y0, int dy, int n, int scratchOffset) {
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment sflat = flatCaches == null ? MemorySegment.NULL : allocDoubles(arena, flatCaches);
            MemorySegment sout = arena.allocate((long) Math.max(n, 1) * 8L, 8L);
            MemorySegment sscratch = arena.allocate(scratchBytes + scratchOffset + 8L, 8L);
            MemorySegment suse = scratchOffset == 0 ? sscratch : sscratch.asSlice(scratchOffset);
            int rc = nat.sliceEval(bank, program, sflat, flatCount, flatSize,
                firstNoiseX, firstNoiseZ, blockX, blockZ, y0, dy, sout, n, suse, scratchBytes);
            if (rc != 0) throw new AssertionError("cs_wg_slice_eval rc=" + rc);
            return readDoubles(sout, n);
        }
    }

    static int sliceEvalRaw(Native nat, long bank, long program,
                            double[] flatCaches, int flatCount, int flatSize,
                            int firstNoiseX, int firstNoiseZ, int blockX, int blockZ,
                            int y0, int dy, double[] out, int n, long scratchBytes, int scratchOffset) {
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment sflat = flatCaches == null ? MemorySegment.NULL : allocDoubles(arena, flatCaches);
            MemorySegment sout = arena.allocate((long) Math.max(n, 1) * 8L, 8L);
            MemorySegment sscratch = arena.allocate(Math.max(scratchBytes, 0L) + scratchOffset + 8L, 8L);
            MemorySegment suse = scratchOffset == 0 ? sscratch : sscratch.asSlice(scratchOffset);
            int rc = nat.sliceEval(bank, program, sflat, flatCount, flatSize,
                firstNoiseX, firstNoiseZ, blockX, blockZ, y0, dy, sout, n, suse, scratchBytes);
            if (rc == 0 && out != null && n > 0) {
                double[] got = readDoubles(sout, n);
                System.arraycopy(got, 0, out, 0, n);
            }
            return rc;
        }
    }

    static void compareSlice(String label, Native nat, long bank, long program, long scratchBytes,
                             RefNode root, double[] flatCaches, int flatCount, int flatSize,
                             int firstNoiseX, int firstNoiseZ, int blockX, int blockZ,
                             int y0, int dy, int n, int scratchOffset) {
        double[] got = evalSliceWithProgram(nat, bank, program, scratchBytes, flatCaches, flatCount, flatSize,
            firstNoiseX, firstNoiseZ, blockX, blockZ, y0, dy, n, scratchOffset);
        EvalContext ctx = new EvalContext();
        ctx.blockX = blockX;
        ctx.blockZ = blockZ;
        ctx.flatCaches = flatCaches;
        ctx.flatCount = flatCount;
        ctx.flatSize = flatSize;
        ctx.firstNoiseX = firstNoiseX;
        ctx.firstNoiseZ = firstNoiseZ;
        for (int yi = 0; yi < n; yi++) {
            ctx.blockY = y0 + yi * dy;
            double expected = root.eval(ctx);
            check(label + " blockX=" + blockX + " blockZ=" + blockZ + " y=" + ctx.blockY, expected, got[yi]);
        }
    }

    // ---------------------------------------------------------------- raw batch parity tests

    static void testImproved(Native nat, long bank, BankData data) {
        int nPerId = 800;
        Random rnd = new Random(0x5EED_0001L);
        double[] scales = {0.0, -0.0, 1.0, 0.5, -0.5, 0.125, 1e-3, 8.0};
        double eps = (double) 1.0E-7F;
        double belowHalf = 1.0 - eps * 0.5;
        double belowOneAndHalf = 1.0 - eps * 1.5;
        double belowOne = 1.0 - eps;

        for (int id = 0; id < data.improved.size(); id++) {
            RefImprovedNoise ref = data.improved.get(id);
            double[] x = new double[nPerId];
            double[] y = new double[nPerId];
            double[] z = new double[nPerId];
            double[] ys = new double[nPerId];
            double[] yf = new double[nPerId];
            int p = 0;

            if (id == 2) {
                // Zero offsets: exact y-fudge / 1.0E-7F boundary cases.
                double[] testY = {
                    0.25, 1.25, -0.75, 0.99999999, 0.99999999, 0.99999999, 0.99999999,
                    0.6, 0.6, 0.3, 0.3, 0.3, 0.3, 1.7, -0.2, 2.9, -0.0, 0.0
                };
                double[] testYF = {
                    0.25, Math.nextDown(0.25), 0.0,
                    1.0 - 1e-8, belowHalf, belowOneAndHalf, belowOne,
                    0.5 - 5e-8, 0.5 - 4e-8,
                    0.4, -0.1, Double.NaN, Double.POSITIVE_INFINITY,
                    0.3, 0.9, 0.5, 0.0, 0.0
                };
                double[] testYS = {
                    1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0,
                    0.5, 0.5,
                    1.0, 1.0, 1.0, 1.0, 0.5, 2.0, -1.0, -0.0, 0.0
                };
                for (int i = 0; i < testY.length && p < nPerId; i++) {
                    x[p] = 0.125 * i - 2.0;
                    y[p] = testY[i];
                    z[p] = 0.375 * i - 1.0;
                    ys[p] = testYS[i];
                    yf[p] = testYF[i];
                    p++;
                }
            }

            while (p < nPerId) {
                double bx = (rnd.nextDouble() - 0.5) * 2.0e6;
                double by = (rnd.nextDouble() - 0.5) * 2.0e6;
                double bz = (rnd.nextDouble() - 0.5) * 2.0e6;
                if ((p & 7) == 0) {
                    bx = Math.rint(bx / 64.0) * 64.0 + (rnd.nextDouble() - 0.5);
                    by = Math.rint(by / 8.0) * 8.0 + (rnd.nextDouble() - 0.5);
                    bz = Math.rint(bz / 64.0) * 64.0 + (rnd.nextDouble() - 0.5);
                }
                double s = scales[rnd.nextInt(scales.length)];
                double f;
                switch (rnd.nextInt(5)) {
                    case 0 -> f = 0.0;
                    case 1 -> f = rnd.nextDouble();
                    case 2 -> f = -rnd.nextDouble();
                    case 3 -> f = 1.0 + rnd.nextDouble();
                    default -> f = rnd.nextDouble() * 2.0;
                }
                x[p] = bx;
                y[p] = by;
                z[p] = bz;
                ys[p] = s;
                yf[p] = f;
                p++;
            }

            double[] got = nativeImprovedBatch(nat, bank, id, x, y, z, ys, yf);
            for (int i = 0; i < nPerId; i++) {
                double expected = ref.noise(x[i], y[i], z[i], ys[i], yf[i]);
                check("improved id=" + id + " i=" + i + " p=(" + x[i] + "," + y[i] + "," + z[i]
                    + ") ys=" + ys[i] + " yf=" + yf[i], expected, got[i]);
            }
        }
    }

    static void testPerlin(Native nat, long bank, BankData data) {
        int nPerId = 800;
        Random rnd = new Random(0x5EED_0002L);
        double[] bases = {0.0, 33554432.0, -33554432.0, 67108864.0, -67108864.0};
        double[] deltas = {-1.0, -1e-6, -1e-9, 0.0, 1e-9, 1e-6, 1.0, 0.5, -0.5};
        double[] extreme = {1e9, -1e9, 1e12, -1e12, 1e15, -1e15, 1e18, -1e18,
            1e300, -1e300, Double.MAX_VALUE, -Double.MAX_VALUE};

        for (int id = 0; id < data.perlin.size(); id++) {
            RefPerlinNoise ref = data.perlin.get(id);
            double[] x = new double[nPerId];
            double[] y = new double[nPerId];
            double[] z = new double[nPerId];
            int p = 0;
            outer:
            for (double base : bases) {
                for (double d : deltas) {
                    if (p >= nPerId) break outer;
                    x[p] = base + d;
                    y[p] = base + d * 0.5;
                    z[p] = -base + d;
                    p++;
                }
            }
            for (double v : extreme) {
                if (p >= nPerId) break;
                x[p] = v;
                y[p] = -v * 0.5;
                z[p] = v * 0.25;
                p++;
            }
            while (p < nPerId) {
                double bx = (rnd.nextDouble() - 0.5) * 8.0e7;
                double by = (rnd.nextDouble() - 0.5) * 8.0e7;
                double bz = (rnd.nextDouble() - 0.5) * 8.0e7;
                if ((p & 3) == 0) {
                    bx = Math.rint(bx / 64.0) * 64.0 + (rnd.nextDouble() - 0.5);
                    by = Math.rint(by / 8.0) * 8.0 + (rnd.nextDouble() - 0.5);
                    bz = Math.rint(bz / 64.0) * 64.0 + (rnd.nextDouble() - 0.5);
                }
                x[p] = bx;
                y[p] = by;
                z[p] = bz;
                p++;
            }
            double[] got = nativePerlinBatch(nat, bank, id, x, y, z);
            for (int i = 0; i < nPerId; i++) {
                double expected = ref.getValue(x[i], y[i], z[i]);
                check("perlin id=" + id + " i=" + i + " p=(" + x[i] + "," + y[i] + "," + z[i] + ")",
                    expected, got[i]);
            }
        }
    }

    static void testNormal(Native nat, long bank, BankData data) {
        int nPerId = 800;
        Random rnd = new Random(0x5EED_0003L);
        double boundary = 3.3554432E7 / 1.0181268882175227;
        double[] bases = {0.0, boundary, -boundary, 2.0 * boundary, -2.0 * boundary, 16.0 * boundary};
        double[] deltas = {-1.0, -1e-6, 0.0, 1e-6, 1.0};

        for (int id = 0; id < data.normal.size(); id++) {
            RefNormalNoise ref = data.normal.get(id);
            double[] x = new double[nPerId];
            double[] y = new double[nPerId];
            double[] z = new double[nPerId];
            int p = 0;
            outer:
            for (double base : bases) {
                for (double d : deltas) {
                    if (p >= nPerId) break outer;
                    x[p] = base + d;
                    y[p] = -base * 0.125 + d;
                    z[p] = -base + d;
                    p++;
                }
            }
            while (p < nPerId) {
                double bx = (rnd.nextDouble() - 0.5) * 6.0e7;
                double by = (rnd.nextDouble() - 0.5) * 4000.0;
                double bz = (rnd.nextDouble() - 0.5) * 6.0e7;
                if ((p & 7) == 0) {
                    bx = Math.rint(bx / 64.0) * 64.0 + (rnd.nextDouble() - 0.5);
                    by = Math.rint(by / 8.0) * 8.0 + (rnd.nextDouble() - 0.5);
                    bz = Math.rint(bz / 64.0) * 64.0 + (rnd.nextDouble() - 0.5);
                }
                x[p] = bx;
                y[p] = by;
                z[p] = bz;
                p++;
            }
            double[] got = nativeNormalBatch(nat, bank, id, x, y, z);
            for (int i = 0; i < nPerId; i++) {
                double expected = ref.getValue(x[i], y[i], z[i]);
                check("normal id=" + id + " i=" + i + " p=(" + x[i] + "," + y[i] + "," + z[i] + ")",
                    expected, got[i]);
            }
        }
    }

    static void testBlended(Native nat, long bank, BankData data) {
        int nPerId = 800;
        Random rnd = new Random(0x5EED_0004L);
        for (int id = 0; id < data.blended.size(); id++) {
            RefBlendedNoise ref = data.blended.get(id);
            double[] bx = new double[nPerId];
            double[] by = new double[nPerId];
            double[] bz = new double[nPerId];
            int maxHits = 0;
            int minHits = 0;
            for (int p = 0; p < nPerId; p++) {
                int x;
                int y;
                int z;
                if (id == 1 && p < 400) {
                    x = rnd.nextInt(60_000_000) - 30_000_000;
                    y = rnd.nextInt(800) - 200;
                    z = rnd.nextInt(60_000_000) - 30_000_000;
                    double factor = ref.factorAt(x, y, z);
                    if (factor >= 1.0) maxHits++;
                    if (factor <= 0.0) minHits++;
                } else if ((p & 3) == 0) {
                    x = (rnd.nextInt(15_000_001) - 7_500_000) * 4;
                    y = (rnd.nextInt(100) - 20) * 8;
                    z = (rnd.nextInt(15_000_001) - 7_500_000) * 4;
                } else {
                    x = rnd.nextInt(60_000_001) - 30_000_000;
                    y = rnd.nextInt(800) - 200;
                    z = rnd.nextInt(60_000_001) - 30_000_000;
                }
                bx[p] = x;
                by[p] = y;
                bz[p] = z;
            }
            double[] got = nativeBlendedBatch(nat, bank, id, bx, by, bz);
            for (int i = 0; i < nPerId; i++) {
                int x = (int) bx[i];
                int y = (int) by[i];
                int z = (int) bz[i];
                double expected = ref.compute(x, y, z);
                check("blended id=" + id + " i=" + i + " block=(" + x + "," + y + "," + z + ")",
                    expected, got[i]);
            }
            if (id == 1 && (maxHits == 0 || minHits == 0)) {
                throw new AssertionError("blended extreme id=1 did not cover isMax/isMin: maxHits="
                    + maxHits + " minHits=" + minHits);
            }
        }
    }

    // ---------------------------------------------------------------- tape parity tests

    static void testTape(Native nat, long bank, BankData data) {
        RefNormalNoise[] normals = data.normalArray();
        RefBlendedNoise[] blendeds = data.blendedArray();
        testKitchenSink(nat, bank, normals, blendeds);
        testFlatCache(nat, bank, normals, blendeds);
        testRangeChoiceAndShortCircuit(nat, bank, normals, blendeds);
        testWeirdScaled(nat, bank, normals, blendeds);
        testMappedAndClamp(nat, bank, normals, blendeds);
        testYClampedGradient(nat, bank, normals, blendeds);
        testMinMaxMulEdges(nat, bank, normals, blendeds);
    }

    static void testKitchenSink(Native nat, long bank, RefNormalNoise[] normals, RefBlendedNoise[] blendeds) {
        int flatCount = 3;
        int flatSize = 5;
        double[] flatCaches = new double[flatCount * flatSize * flatSize];
        for (int i = 0; i < flatCaches.length; i++) {
            flatCaches[i] = ((i * 37 % 23) - 11) * 0.1;
        }

        TapeBuilder tb = new TapeBuilder(normals, blendeds);
        RefNode yGrad = tb.yGradient(-64, 320, 1.5, -1.5);
        RefNode flat = tb.flatCache(0);
        RefNode n0 = tb.noise(0, 0.25, 0.5);
        RefNode n2 = tb.noise(2, 1.0, 1.0);
        RefNode w1 = tb.weirdScaled(yGrad, 0, RARITY_TYPE1);
        RefNode w2 = tb.weirdScaled(flat, 1, RARITY_TYPE2);
        RefNode b0 = tb.blended(0);
        RefNode b2 = tb.blended(2);
        RefNode sq = tb.mapped(MAP_SQUEEZE, yGrad);
        RefNode add1 = tb.add(n0, w1);
        RefNode add2 = tb.add(add1, n2);
        RefNode mul1 = tb.mul(add2, b0);
        RefNode mul2 = tb.mul(sq, flat);
        RefNode min1 = tb.min(mul1, mul2);
        RefNode max1 = tb.max(min1, w2);
        RefNode cl = tb.clamp(max1, -4.0, 4.0);
        RefNode addImm = tb.addImm(cl, 0.25);
        RefNode mulImm = tb.mulImm(addImm, 0.5);
        RefNode b2sq = tb.mapped(MAP_HALF_NEGATIVE, b2);
        RefNode rc = tb.rangeChoice(yGrad, -0.5, 0.5, mulImm, b2sq);
        RefNode root = tb.mapped(MAP_SQUEEZE, rc);
        byte[] blob = tb.build(root);
        long program = createProgram(nat, blob);
        long scratchBytes = nat.scratchBytes(program);
        try {
            int[] xs = {0, 4, -4, -1, -5, 16, -16, 12345, -12345, 33554432, -33554432, 7,
                -8, 100, -100, 1024, -1024, 3, -2, 999999, -999999, 42, -43, 255};
            int[] zs = {0, -4, 4, -1, 1, -16, 16, -6789, 6789, -33554432, 33554432, -3,
                9, -99, 101, -1024, 1024, 2, -3, -999999, 999999, -42, 43, 256};
            for (int s = 0; s < xs.length; s++) {
                int blockX = xs[s];
                int blockZ = zs[s];
                int ox = Math.floorMod(s, flatSize);
                int oz = Math.floorMod(s * 3 + 1, flatSize);
                int firstNoiseX = (blockX >> 2) - ox;
                int firstNoiseZ = (blockZ >> 2) - oz;
                int y0 = -64 + (s % 3) * 8;
                int scratchOffset = (s % 5 == 0) ? 1 : 0; // exercise misaligned scratch
                compareSlice("kitchenSink[" + s + "]", nat, bank, program, scratchBytes, root,
                    flatCaches, flatCount, flatSize, firstNoiseX, firstNoiseZ,
                    blockX, blockZ, y0, 8, 49, scratchOffset);
            }
        } finally {
            nat.destroyProgram(program);
        }
    }

    static void testFlatCache(Native nat, long bank, RefNormalNoise[] normals, RefBlendedNoise[] blendeds) {
        int flatCount = 3;
        int flatSize = 5;
        double[] flatCaches = new double[flatCount * flatSize * flatSize];
        for (int f = 0; f < flatCount; f++) {
            for (int x = 0; x < flatSize; x++) {
                for (int z = 0; z < flatSize; z++) {
                    flatCaches[f * flatSize * flatSize + x + z * flatSize] = 1000.0 * f + 100.0 * x + z;
                }
            }
        }
        TapeBuilder tb = new TapeBuilder(normals, blendeds);
        RefNode fc = tb.flatCache(1);
        long program = createProgram(nat, tb.build(fc));
        long scratchBytes = nat.scratchBytes(program);
        try {
            for (int qx : new int[]{-3, -1, 0, 2, 5}) {
                for (int lx = 0; lx < flatSize; lx++) {
                    int blockX = qx * 4 + 1; // blockX >> 2 == qx
                    int firstNoiseX = qx - lx;
                    int blockZ = -2 * 4 + 1;
                    int firstNoiseZ = (blockZ >> 2) - 1;
                    compareSlice("flatCacheX qx=" + qx + " lx=" + lx, nat, bank, program, scratchBytes, fc,
                        flatCaches, flatCount, flatSize, firstNoiseX, firstNoiseZ,
                        blockX, blockZ, 0, 1, 1, 0);
                }
            }
            for (int qz : new int[]{-3, -1, 0, 2, 5}) {
                for (int lz = 0; lz < flatSize; lz++) {
                    int blockZ = qz * 4 + 1;
                    int firstNoiseZ = qz - lz;
                    int blockX = 1 * 4 + 1;
                    int firstNoiseX = (blockX >> 2) - 2;
                    compareSlice("flatCacheZ qz=" + qz + " lz=" + lz, nat, bank, program, scratchBytes, fc,
                        flatCaches, flatCount, flatSize, firstNoiseX, firstNoiseZ,
                        blockX, blockZ, 0, 1, 1, 0);
                }
            }
            // Out-of-bounds localX/localZ must fail cleanly.
            double[] out = new double[1];
            if (sliceEvalRaw(nat, bank, program, flatCaches, flatCount, flatSize,
                1, 0, 0, 0, 0, 1, out, 1, scratchBytes, 0) == 0) {
                throw new AssertionError("expected FlatCache localX < 0 to fail");
            }
            if (sliceEvalRaw(nat, bank, program, flatCaches, flatCount, flatSize,
                -flatSize, 0, 0, 0, 0, 1, out, 1, scratchBytes, 0) == 0) {
                throw new AssertionError("expected FlatCache localX >= flatSize to fail");
            }
            if (sliceEvalRaw(nat, bank, program, flatCaches, flatCount, flatSize,
                0, 1, 0, 0, 0, 1, out, 1, scratchBytes, 0) == 0) {
                throw new AssertionError("expected FlatCache localZ < 0 to fail");
            }
            if (sliceEvalRaw(nat, bank, program, flatCaches, flatCount, flatSize,
                0, -flatSize, 0, 0, 0, 1, out, 1, scratchBytes, 0) == 0) {
                throw new AssertionError("expected FlatCache localZ >= flatSize to fail");
            }
            if (sliceEvalRaw(nat, bank, program, null, 0, 0,
                0, 0, 0, 0, 0, 1, out, 1, scratchBytes, 0) == 0) {
                throw new AssertionError("expected FlatCache without caches to fail");
            }
            // flatIdx >= flatCount must fail.
            TapeBuilder tbi = new TapeBuilder(normals, blendeds);
            RefNode badFc = tbi.flatCache(5);
            long badProg = createProgram(nat, tbi.build(badFc));
            long badScratch = nat.scratchBytes(badProg);
            try {
                if (sliceEvalRaw(nat, bank, badProg, flatCaches, flatCount, flatSize,
                    0, 0, 0, 0, 0, 1, out, 1, badScratch, 0) == 0) {
                    throw new AssertionError("expected flatIdx >= flatCount to fail");
                }
            } finally {
                nat.destroyProgram(badProg);
            }
        } finally {
            nat.destroyProgram(program);
        }
    }

    static double evalProgramOne(Native nat, long bank, TapeBuilder tb, RefNode root,
                                 int blockX, int blockZ, int y0, double[] flatCaches,
                                 int flatCount, int flatSize, int firstNoiseX, int firstNoiseZ) {
        long program = createProgram(nat, tb.build(root));
        long scratchBytes = nat.scratchBytes(program);
        try {
            double[] got = evalSliceWithProgram(nat, bank, program, scratchBytes,
                flatCaches, flatCount, flatSize, firstNoiseX, firstNoiseZ, blockX, blockZ, y0, 1, 1, 0);
            EvalContext ctx = new EvalContext();
            ctx.blockX = blockX;
            ctx.blockY = y0;
            ctx.blockZ = blockZ;
            ctx.flatCaches = flatCaches;
            ctx.flatCount = flatCount;
            ctx.flatSize = flatSize;
            ctx.firstNoiseX = firstNoiseX;
            ctx.firstNoiseZ = firstNoiseZ;
            double expected = root.eval(ctx);
            check("tapeConst blockX=" + blockX + " blockY=" + y0 + " blockZ=" + blockZ, expected, got[0]);
            return got[0];
        } finally {
            nat.destroyProgram(program);
        }
    }

    static void testRangeChoiceAndShortCircuit(Native nat, long bank,
                                               RefNormalNoise[] normals, RefBlendedNoise[] blendeds) {
        // Dead branches use an out-of-bounds FlatCache: native must short-circuit (no error).
        double[] inputs = {0.0, 1.0, Math.nextDown(1.0), -0.0, Double.NaN, 0.5, -0.5, 1.5};
        double[] mins = {0.0, 0.0, 0.0, 0.0, 0.0, -0.5, -0.5, 0.0};
        double[] maxs = {1.0, 1.0, 1.0, 1.0, 1.0, 0.5, 0.5, 1.0};
        for (int i = 0; i < inputs.length; i++) {
            boolean in = inputs[i] >= mins[i] && inputs[i] < maxs[i];
            // In-range branch = 42.0, out-of-range = 7.0; dead branch = bad FlatCache.
            TapeBuilder tb = new TapeBuilder(normals, blendeds);
            RefNode inNode = in ? tb.constant(42.0) : tb.flatCache(999);
            RefNode outNode = in ? tb.flatCache(999) : tb.constant(7.0);
            RefNode input = tb.constant(inputs[i]);
            RefNode rc = tb.rangeChoice(input, mins[i], maxs[i], inNode, outNode);
            double got = evalProgramOne(nat, bank, tb, rc, 0, 0, 0, null, 0, 0, 0, 0);
            check("rangeChoice boundary i=" + i + " input=" + inputs[i], in ? 42.0 : 7.0, got);
        }
        // Empty range: 0.0 is not < 0.0 -> outOfRange.
        {
            TapeBuilder tb = new TapeBuilder(normals, blendeds);
            RefNode rc = tb.rangeChoice(tb.constant(0.0), 0.0, 0.0, tb.constant(42.0), tb.constant(7.0));
            check("rangeChoice empty", 7.0, evalProgramOne(nat, bank, tb, rc, 0, 0, 0, null, 0, 0, 0, 0));
        }
        // MUL zero shortcut: b (bad FlatCache) must not be evaluated, result is +0.0.
        for (double zero : new double[]{0.0, -0.0}) {
            TapeBuilder tb = new TapeBuilder(normals, blendeds);
            RefNode mul = tb.mul(tb.constant(zero), tb.flatCache(999));
            double got = evalProgramOne(nat, bank, tb, mul, 0, 0, 0, null, 0, 0, 0, 0);
            check("mul zero shortcut a=" + zero, 0.0, got);
            if (Double.doubleToRawLongBits(got) != 0L) {
                throw new AssertionError("mul zero shortcut should produce +0.0, got " + hex(got));
            }
        }
    }

    static void testWeirdScaled(Native nat, long bank, RefNormalNoise[] normals, RefBlendedNoise[] blendeds) {
        double[] thresholds = {
            -1.0, -0.75, Math.nextDown(-0.75), -0.5, Math.nextDown(-0.5), -0.1,
            0.0, Math.nextUp(0.0), 0.5, Math.nextDown(0.5), 0.75, Math.nextDown(0.75),
            1.0, Double.NaN, Double.POSITIVE_INFINITY, Double.NEGATIVE_INFINITY
        };
        int flatCount = 1;
        int flatSize = 4;
        double[] flatCaches = new double[flatCount * flatSize * flatSize];
        for (int i = 0; i < thresholds.length; i++) {
            int x = i & 3;
            int z = i >> 2;
            flatCaches[x + z * flatSize] = thresholds[i];
        }
        int[][] qs = {{-1, -1}, {0, 0}, {12345, -6789}};
        for (int rtype = 0; rtype < 2; rtype++) {
            TapeBuilder tb = new TapeBuilder(normals, blendeds);
            RefNode input = tb.flatCache(0);
            RefNode ws = tb.weirdScaled(input, 0, rtype);
            byte[] blob = tb.build(ws);
            long program = createProgram(nat, blob);
            long scratchBytes = nat.scratchBytes(program);
            try {
                for (int cell = 0; cell < 16; cell++) {
                    int lx = cell & 3;
                    int lz = cell >> 2;
                    for (int[] q : qs) {
                        int qx = q[0];
                        int qz = q[1];
                        int blockX = qx * 4 + 1;
                        int blockZ = qz * 4 + 1;
                        int firstNoiseX = qx - lx;
                        int firstNoiseZ = qz - lz;
                        compareSlice("weirdScaled rtype=" + rtype + " cell=" + cell + " q=" + qx + "," + qz,
                            nat, bank, program, scratchBytes, ws, flatCaches, flatCount, flatSize,
                            firstNoiseX, firstNoiseZ, blockX, blockZ, -64, 37, 5, 0);
                    }
                }
            } finally {
                nat.destroyProgram(program);
            }
        }
    }

    static void testMappedAndClamp(Native nat, long bank,
                                   RefNormalNoise[] normals, RefBlendedNoise[] blendeds) {
        double negNaN = Double.longBitsToDouble(0xfff8000000000123L);
        double[] edge = {
            Double.NEGATIVE_INFINITY, -2.0, -1.0, -0.0,
            0.0, Double.MIN_VALUE, 0.5, 1.0,
            2.0, Double.POSITIVE_INFINITY, Double.NaN, negNaN,
            Math.nextDown(-1.0), Math.nextUp(1.0), -0.5, 1e-300
        };
        int flatCount = 1;
        int flatSize = 4;
        double[] flatCaches = new double[flatCount * flatSize * flatSize];
        for (int i = 0; i < edge.length; i++) {
            flatCaches[(i & 3) + (i >> 2) * flatSize] = edge[i];
        }

        // Every mapped subtype over all edge values.
        for (int subtype = 0; subtype <= MAP_SQUEEZE; subtype++) {
            TapeBuilder tb = new TapeBuilder(normals, blendeds);
            RefNode root = tb.mapped(subtype, tb.flatCache(0));
            byte[] blob = tb.build(root);
            long program = createProgram(nat, blob);
            long scratchBytes = nat.scratchBytes(program);
            try {
                for (int cell = 0; cell < 16; cell++) {
                    int lx = cell & 3;
                    int lz = cell >> 2;
                    int qx = cell - 8;
                    int qz = 3 - cell;
                    int blockX = qx * 4 + 1;
                    int blockZ = qz * 4 + 1;
                    compareSlice("mapped subtype=" + subtype + " cell=" + cell,
                        nat, bank, program, scratchBytes, root, flatCaches, flatCount, flatSize,
                        qx - lx, qz - lz, blockX, blockZ, 0, 1, 2, 0);
                }
            } finally {
                nat.destroyProgram(program);
            }
        }

        // Clamp edge cases, including min > max and signed zeros.
        double[][] clampPairs = {
            {-1.0, 1.0}, {1.0, -1.0}, {0.0, -0.0}, {-0.0, 0.0}, {0.5, 0.5}, {-2.0, 2.0}
        };
        for (double[] pair : clampPairs) {
            TapeBuilder tb = new TapeBuilder(normals, blendeds);
            RefNode root = tb.clamp(tb.flatCache(0), pair[0], pair[1]);
            byte[] blob = tb.build(root);
            long program = createProgram(nat, blob);
            long scratchBytes = nat.scratchBytes(program);
            try {
                for (int cell = 0; cell < 16; cell++) {
                    int lx = cell & 3;
                    int lz = cell >> 2;
                    int qx = cell - 8;
                    int qz = 3 - cell;
                    int blockX = qx * 4 + 1;
                    int blockZ = qz * 4 + 1;
                    compareSlice("clamp min=" + pair[0] + " max=" + pair[1] + " cell=" + cell,
                        nat, bank, program, scratchBytes, root, flatCaches, flatCount, flatSize,
                        qx - lx, qz - lz, blockX, blockZ, 0, 1, 1, 0);
                }
            } finally {
                nat.destroyProgram(program);
            }
        }
    }

    static void testYClampedGradient(Native nat, long bank,
                                     RefNormalNoise[] normals, RefBlendedNoise[] blendeds) {
        int[][] ranges = {
            {-64, 320}, {0, 0}, {10, -10}, {-64, 320}, {5, 5}
        };
        double[][] values = {
            {1.5, -1.5}, {1.0, 2.0}, {-1.0, 1.0}, {-0.0, 0.0}, {3.0, 3.0}
        };
        int[] y0s = {-128, -64, -1, 0, 1, 5, 9, 10, 11, 63, 64, 127, 128, 319, 320, 321};
        int[] dys = {1, -1, 8, 0};
        for (int r = 0; r < ranges.length; r++) {
            TapeBuilder tb = new TapeBuilder(normals, blendeds);
            RefNode root = tb.yGradient(ranges[r][0], ranges[r][1], values[r][0], values[r][1]);
            byte[] blob = tb.build(root);
            long program = createProgram(nat, blob);
            long scratchBytes = nat.scratchBytes(program);
            try {
                for (int y0 : y0s) {
                    for (int dy : dys) {
                        int n = dy == 0 ? 3 : 7;
                        compareSlice("yGrad range=" + ranges[r][0] + ".." + ranges[r][1]
                                + " values=" + values[r][0] + "," + values[r][1]
                                + " y0=" + y0 + " dy=" + dy,
                            nat, bank, program, scratchBytes, root, null, 0, 0,
                            0, 0, 0, 0, y0, dy, n, 0);
                    }
                }
            } finally {
                nat.destroyProgram(program);
            }
        }
    }

    static void testMinMaxMulEdges(Native nat, long bank,
                                   RefNormalNoise[] normals, RefBlendedNoise[] blendeds) {
        double negZero = -0.0;
        double posZero = 0.0;
        double posNaN = Double.longBitsToDouble(0x7ff8000000000001L);
        double posNaN2 = Double.longBitsToDouble(0x7ff8000000000456L);
        double negNaN = Double.longBitsToDouble(0xfff8000000000123L);
        double[][] pairs = {
            {posZero, negZero}, {negZero, posZero}, {posZero, posZero}, {negZero, negZero},
            {posNaN, 1.0}, {1.0, posNaN2}, {negNaN, posNaN}, {posNaN, negNaN},
            {posNaN, posNaN2}, {posNaN2, posNaN}, {-1.0, 1.0}, {1.0, -1.0},
            {Double.POSITIVE_INFINITY, 1.0}, {Double.NEGATIVE_INFINITY, 1.0}
        };
        for (double[] pair : pairs) {
            for (int op = 0; op < 2; op++) {
                TapeBuilder tb = new TapeBuilder(normals, blendeds);
                RefNode a = tb.constant(pair[0]);
                RefNode b = tb.constant(pair[1]);
                RefNode root = op == 0 ? tb.min(a, b) : tb.max(a, b);
                double got = evalProgramOne(nat, bank, tb, root, 0, 0, 0, null, 0, 0, 0, 0);
                double expected = op == 0 ? Math.min(pair[0], pair[1]) : Math.max(pair[0], pair[1]);
                check((op == 0 ? "min" : "max") + " pair=(" + hex(pair[0]) + "," + hex(pair[1]) + ")",
                    expected, got);
            }
        }
        // Explicit signed-zero / NaN sanity checks.
        {
            TapeBuilder tb = new TapeBuilder(normals, blendeds);
            check("min(+0,-0) explicit", negZero,
                evalProgramOne(nat, bank, tb, tb.min(tb.constant(posZero), tb.constant(negZero)),
                    0, 0, 0, null, 0, 0, 0, 0));
        }
        {
            TapeBuilder tb = new TapeBuilder(normals, blendeds);
            check("max(-0,-0) explicit", negZero,
                evalProgramOne(nat, bank, tb, tb.max(tb.constant(negZero), tb.constant(negZero)),
                    0, 0, 0, null, 0, 0, 0, 0));
        }

        // MUL (Ap2) vs MUL_IMM (MulOrAdd) zero/sign semantics.
        double[][] mulCases = {
            {-0.0, 1.0}, {0.0, Double.POSITIVE_INFINITY}, {-0.0, Double.NEGATIVE_INFINITY},
            {1.0, -0.0}, {posNaN, 0.0}, {0.0, posNaN}, {-1.0, -0.0}, {-0.0, -1.0}
        };
        for (double[] c : mulCases) {
            TapeBuilder tb = new TapeBuilder(normals, blendeds);
            RefNode root = tb.mul(tb.constant(c[0]), tb.constant(c[1]));
            double got = evalProgramOne(nat, bank, tb, root, 0, 0, 0, null, 0, 0, 0, 0);
            double expected = c[0] == 0.0 ? 0.0 : c[0] * c[1];
            check("mul Ap2 a=" + hex(c[0]) + " b=" + hex(c[1]), expected, got);
        }
        // MUL_IMM has no zero shortcut: -0.0 * 1.0 == -0.0.
        {
            TapeBuilder tb = new TapeBuilder(normals, blendeds);
            double got = evalProgramOne(nat, bank, tb, tb.mulImm(tb.constant(-0.0), 1.0),
                0, 0, 0, null, 0, 0, 0, 0);
            check("mulImm(-0,1)", -0.0, got);
        }
    }

    // ---------------------------------------------------------------- validation tests

    static void testValidation(Native nat, long bank, byte[] bankBlob, BankData data) {
        // Bank malformed inputs.
        expectZero(nat.createBank(null), "null bank blob");
        expectZero(nat.createBank(new byte[0]), "empty bank blob");
        byte[] bad = bankBlob.clone();
        bad[0] ^= 1;
        expectZero(nat.createBank(bad), "bad bank magic");
        bad = bankBlob.clone();
        bad[4] ^= 1;
        expectZero(nat.createBank(bad), "bad bank version");
        expectZero(nat.createBank(Arrays.copyOf(bankBlob, 20)), "truncated bank header");
        expectZero(nat.createBank(Arrays.copyOf(bankBlob, bankBlob.length - 1)), "truncated bank body");
        expectZero(nat.createBank(Arrays.copyOf(bankBlob, bankBlob.length + 1)), "trailing bank byte");

        BlobWriter bw = new BlobWriter();
        bw.u32(MAGIC_BANK);
        bw.u32(1);
        bw.u32(0);
        bw.u32(1);
        bw.u32(0);
        bw.u32(0);
        bw.f64(1.0);
        bw.f64(1.0);
        bw.u32(1);
        bw.f64(1.0);
        bw.u8(2);
        expectZero(nat.createBank(bw.toByteArray()), "bad hasNoise flag");

        bw = new BlobWriter();
        bw.u32(MAGIC_BANK);
        bw.u32(1);
        bw.u32(0);
        bw.u32(0);
        bw.u32(0);
        bw.u32(1);
        for (int i = 0; i < 5; i++) bw.f64(1.0);
        bw.f64(1.0);
        bw.f64(1.0);
        bw.u32(1);
        bw.f64(1.0);
        bw.u8(0);
        expectZero(nat.createBank(bw.toByteArray()), "blended minLimitNoise octaves < 16");

        // Program malformed inputs.
        expectZero(nat.createProgram(null), "null program blob");
        expectZero(nat.createProgram(new byte[0]), "empty program blob");
        BlobWriter pw = new BlobWriter();
        pw.u32(MAGIC_PROGRAM);
        pw.u32(1);
        pw.u32(1);
        pw.u32(0);
        pw.u8(OP_CONST);
        pw.f64(42.0);
        byte[] validProg = pw.toByteArray();
        bad = validProg.clone();
        bad[0] ^= 1;
        expectZero(nat.createProgram(bad), "bad program magic");
        bad = validProg.clone();
        bad[4] ^= 1;
        expectZero(nat.createProgram(bad), "bad program version");
        expectZero(nat.createProgram(Arrays.copyOf(validProg, 10)), "truncated program");
        expectZero(nat.createProgram(Arrays.copyOf(validProg, validProg.length + 1)), "trailing program byte");

        pw = new BlobWriter();
        pw.u32(MAGIC_PROGRAM);
        pw.u32(1);
        pw.u32(0);
        pw.u32(0);
        expectZero(nat.createProgram(pw.toByteArray()), "nodeCount 0");

        pw = new BlobWriter();
        pw.u32(MAGIC_PROGRAM);
        pw.u32(1);
        pw.u32(1);
        pw.u32(1);
        pw.u8(OP_CONST);
        pw.f64(0.0);
        expectZero(nat.createProgram(pw.toByteArray()), "outputNode >= nodeCount");

        pw = new BlobWriter();
        pw.u32(MAGIC_PROGRAM);
        pw.u32(1);
        pw.u32(1);
        pw.u32(0);
        pw.u8(0);
        expectZero(nat.createProgram(pw.toByteArray()), "bad opcode 0");

        pw = new BlobWriter();
        pw.u32(MAGIC_PROGRAM);
        pw.u32(1);
        pw.u32(1);
        pw.u32(0);
        pw.u8(OP_ADD);
        pw.u32(0);
        pw.u32(0);
        expectZero(nat.createProgram(pw.toByteArray()), "ADD child index >= node index");

        pw = new BlobWriter();
        pw.u32(MAGIC_PROGRAM);
        pw.u32(1);
        pw.u32(2);
        pw.u32(1);
        pw.u8(OP_CONST);
        pw.f64(0.0);
        pw.u8(OP_MAPPED);
        pw.u32(0);
        pw.u8(7);
        expectZero(nat.createProgram(pw.toByteArray()), "bad mapped subtype 7");

        pw = new BlobWriter();
        pw.u32(MAGIC_PROGRAM);
        pw.u32(1);
        pw.u32(2);
        pw.u32(1);
        pw.u8(OP_CONST);
        pw.f64(0.0);
        pw.u8(OP_WEIRD_SCALED);
        pw.u32(0);
        pw.u32(0);
        pw.u32(2);
        expectZero(nat.createProgram(pw.toByteArray()), "bad rarity type 2");

        // Scratch/handle/argument checks on a valid const program.
        if (nat.scratchBytes(0) != 0) throw new AssertionError("scratchBytes(0) != 0");
        long program = createProgram(nat, validProg);
        long scratchBytes = nat.scratchBytes(program);
        if (scratchBytes <= 0) throw new AssertionError("scratchBytes <= 0");
        try {
            double[] out = new double[1];
            if (sliceEvalRaw(nat, 0, program, null, 0, 0, 0, 0, 0, 0, 0, 1, out, 1, scratchBytes, 0) == 0) {
                throw new AssertionError("slice_eval with bank 0 should fail");
            }
            if (sliceEvalRaw(nat, bank, 0, null, 0, 0, 0, 0, 0, 0, 0, 1, out, 1, scratchBytes, 0) == 0) {
                throw new AssertionError("slice_eval with program 0 should fail");
            }
            if (sliceEvalRaw(nat, bank, program, null, 0, 0, 0, 0, 0, 0, 0, 1, out, 1, scratchBytes - 1, 0) == 0) {
                throw new AssertionError("slice_eval with small scratch should fail");
            }
            // n == 0 is a successful no-op.
            int rc0 = nat.sliceEval(bank, program, MemorySegment.NULL, 0, 0,
                0, 0, 0, 0, 0, 0, MemorySegment.NULL, 0, MemorySegment.NULL, 0L);
            if (rc0 != 0) throw new AssertionError("slice_eval n=0 rc=" + rc0);
            // Valid const result 42.0.
            double[] got = evalSliceWithProgram(nat, bank, program, scratchBytes, null, 0, 0,
                0, 0, 0, 0, 0, 1, 1, 0);
            check("validation const 42", 42.0, got[0]);
            // n > 0 with null scratch/out must fail.
            int rcNull = nat.sliceEval(bank, program, MemorySegment.NULL, 0, 0,
                0, 0, 0, 0, 0, 1, MemorySegment.NULL, 1, MemorySegment.NULL, scratchBytes);
            if (rcNull == 0) throw new AssertionError("slice_eval with null out/scratch should fail");
        } finally {
            nat.destroyProgram(program);
        }

        // Batch helper argument checks.
        if (nat.perlinBatch(bank, 0, MemorySegment.NULL, MemorySegment.NULL, MemorySegment.NULL,
            MemorySegment.NULL, 0L) != 0) {
            throw new AssertionError("perlin batch n=0 should succeed");
        }
        if (nat.perlinBatch(bank, 9999, MemorySegment.NULL, MemorySegment.NULL, MemorySegment.NULL,
            MemorySegment.NULL, 0L) == 0) {
            throw new AssertionError("perlin batch bad id should fail");
        }
        if (nat.perlinBatch(0, 0, MemorySegment.NULL, MemorySegment.NULL, MemorySegment.NULL,
            MemorySegment.NULL, 0L) == 0) {
            throw new AssertionError("perlin batch bank 0 should fail");
        }
        if (nat.perlinBatch(bank, 0, MemorySegment.NULL, MemorySegment.NULL, MemorySegment.NULL,
            MemorySegment.NULL, 1L) == 0) {
            throw new AssertionError("perlin batch null pointers with n>0 should fail");
        }
        if (nat.improvedBatch(bank, 9999, MemorySegment.NULL, MemorySegment.NULL, MemorySegment.NULL,
            MemorySegment.NULL, MemorySegment.NULL, MemorySegment.NULL, 0L) == 0) {
            throw new AssertionError("improved batch bad id should fail");
        }
        if (nat.normalBatch(bank, 9999, MemorySegment.NULL, MemorySegment.NULL, MemorySegment.NULL,
            MemorySegment.NULL, 0L) == 0) {
            throw new AssertionError("normal batch bad id should fail");
        }
        if (nat.blendedBatch(bank, 9999, MemorySegment.NULL, MemorySegment.NULL, MemorySegment.NULL,
            MemorySegment.NULL, 0L) == 0) {
            throw new AssertionError("blended batch bad id should fail");
        }
        // n == 0 for the remaining helpers.
        if (nat.improvedBatch(bank, 0, MemorySegment.NULL, MemorySegment.NULL, MemorySegment.NULL,
            MemorySegment.NULL, MemorySegment.NULL, MemorySegment.NULL, 0L) != 0) {
            throw new AssertionError("improved batch n=0 should succeed");
        }
        if (nat.normalBatch(bank, 0, MemorySegment.NULL, MemorySegment.NULL, MemorySegment.NULL,
            MemorySegment.NULL, 0L) != 0) {
            throw new AssertionError("normal batch n=0 should succeed");
        }
        if (nat.blendedBatch(bank, 0, MemorySegment.NULL, MemorySegment.NULL, MemorySegment.NULL,
            MemorySegment.NULL, 0L) != 0) {
            throw new AssertionError("blended batch n=0 should succeed");
        }
    }

    // ---------------------------------------------------------------- microbenchmark

    static void testBenchmark(Native nat, long bank, BankData data) {
        RefNormalNoise[] normals = data.normalArray();
        RefBlendedNoise[] blendeds = data.blendedArray();

        // Representative overworld-ish slice: Y slide + base BlendedNoise + normal noise,
        // then RangeChoice(slopedCheese, ...) choosing between SQUEEZE and another BlendedNoise.
        TapeBuilder tb = new TapeBuilder(normals, blendeds);
        RefNode slide = tb.yGradient(-64, 320, 1.5, -1.5);
        RefNode blended0 = tb.blended(0);
        RefNode sloped = tb.add(slide, blended0);
        RefNode noise = tb.noise(0, 0.25, 0.5);
        RefNode noiseHalf = tb.mulImm(noise, 0.5);
        RefNode input = tb.add(sloped, noiseHalf);
        RefNode squeeze = tb.mapped(MAP_SQUEEZE, input);
        RefNode blended3 = tb.blended(3);
        RefNode root = tb.rangeChoice(input, -0.75, 0.75, squeeze, blended3);
        byte[] blob = tb.build(root);
        long program = createProgram(nat, blob);
        long scratchBytes = nat.scratchBytes(program);
        int blockX = 12345;
        int blockZ = -6789;
        int y0 = -64;
        int dy = 8;
        int n = 49;

        try {
            // Correctness of the benchmark slice + branch coverage.
            double[] expected = new double[n];
            EvalContext ctx = new EvalContext();
            ctx.blockX = blockX;
            ctx.blockZ = blockZ;
            int inRangeCount = 0;
            int outRangeCount = 0;
            for (int yi = 0; yi < n; yi++) {
                ctx.blockY = y0 + yi * dy;
                double v = input.eval(ctx);
                if (v >= -0.75 && v < 0.75) inRangeCount++;
                else outRangeCount++;
                expected[yi] = root.eval(ctx);
            }
            if (inRangeCount == 0 || outRangeCount == 0) {
                throw new AssertionError("benchmark RangeChoice did not exercise both branches: in="
                    + inRangeCount + " out=" + outRangeCount);
            }
            double[] got = evalSliceWithProgram(nat, bank, program, scratchBytes, null, 0, 0,
                0, 0, blockX, blockZ, y0, dy, n, 0);
            for (int yi = 0; yi < n; yi++) {
                check("benchmark slice yi=" + yi, expected[yi], got[yi]);
            }

            // Warm up both paths.
            int warmup = 2000;
            int iters = 5000;
            try (Arena arena = Arena.ofConfined()) {
                MemorySegment sout = arena.allocate((long) n * 8L, 8L);
                MemorySegment sscratch = arena.allocate(scratchBytes, 8L);
                for (int it = 0; it < warmup; it++) {
                    int rc = nat.sliceEval(bank, program, MemorySegment.NULL, 0, 0,
                        0, 0, blockX, blockZ, y0, dy, sout, n, sscratch, scratchBytes);
                    if (rc != 0) throw new AssertionError("benchmark native rc=" + rc);
                }
                double javaSink = 0.0;
                for (int it = 0; it < warmup; it++) {
                    for (int yi = 0; yi < n; yi++) {
                        ctx.blockY = y0 + yi * dy;
                        javaSink += root.eval(ctx);
                    }
                }
                sink = javaSink;

                long t0 = System.nanoTime();
                for (int it = 0; it < iters; it++) {
                    int rc = nat.sliceEval(bank, program, MemorySegment.NULL, 0, 0,
                        0, 0, blockX, blockZ, y0, dy, sout, n, sscratch, scratchBytes);
                    if (rc != 0) throw new AssertionError("benchmark native rc=" + rc);
                }
                long t1 = System.nanoTime();
                double nativeSliceNs = (double) (t1 - t0) / (double) iters;
                double nativeFirst = sout.getAtIndex(ValueLayout.JAVA_DOUBLE, 0);
                double nativeLast = sout.getAtIndex(ValueLayout.JAVA_DOUBLE, n - 1);
                sink = nativeFirst + nativeLast;

                double sum = 0.0;
                long t2 = System.nanoTime();
                for (int it = 0; it < iters; it++) {
                    for (int yi = 0; yi < n; yi++) {
                        ctx.blockY = y0 + yi * dy;
                        sum += root.eval(ctx);
                    }
                }
                long t3 = System.nanoTime();
                sink = sum;
                double javaSliceNs = (double) (t3 - t2) / (double) iters;

                double nativeEvalNs = nativeSliceNs / n;
                double javaEvalNs = javaSliceNs / n;
                System.out.printf(Locale.ROOT,
                    "microbench n=%d iters=%d: native %.2f ns/slice (%.2f ns/eval), java %.2f ns/slice (%.2f ns/eval), speedup %.2fx (branches in=%d out=%d)%n",
                    n, iters, nativeSliceNs, nativeEvalNs, javaSliceNs, javaEvalNs,
                    javaEvalNs / nativeEvalNs, inRangeCount, outRangeCount);
            }
        } finally {
            nat.destroyProgram(program);
        }
    }
}
