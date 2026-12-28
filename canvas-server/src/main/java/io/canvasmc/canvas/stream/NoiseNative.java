package io.canvasmc.canvas.stream;

import java.lang.foreign.Arena;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.SymbolLookup;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;
import java.lang.ref.Cleaner;
import java.lang.ref.WeakReference;
import java.util.ArrayList;
import java.util.Optional;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.locks.ReentrantReadWriteLock;

/**
 * Panama FFM bridge to the native MC 26.1.2 noise & density-slice tape evaluator in
 * libcanvas_stream. Mirrors the loader/property conventions of
 * {@link RegionStreamNative}; the shared library is resolved through
 * {@code -Dcanvas.stream.library}.
 *
 * <p>The slice evaluator uses a non-critical downcall (blended slices take ~94 us) with
 * reusable per-thread direct segments, so evaluating a slice never allocates on the hot
 * path. {@link Bank} and {@link Program} handles own native memory through a
 * {@link Cleaner}, so an unloaded {@code RandomState} never leaks the native bank or
 * compiled tapes.</p>
 */
public final class NoiseNative {
    public static final int ABI_VERSION = 2;
    public static final String LIBRARY_PROPERTY = "canvas.stream.library";
    public static final String VERIFY_PROPERTY = "canvas.stream.noise.verify";
    public static final boolean VERIFY = Boolean.parseBoolean(System.getProperty(VERIFY_PROPERTY, "false").trim());

    public static final int OK = 0;
    public static final int ERR_INVALID_ARG = -1;
    public static final int ERR_TOO_LARGE = -7;
    public static final int ERR_INTERNAL = -8;

    private static final org.slf4j.Logger LOGGER = org.slf4j.LoggerFactory.getLogger(NoiseNative.class);
    private static final Linker LINKER = Linker.nativeLinker();
    private static final boolean AVAILABLE;
    private static final String STATUS;
    private static final MethodHandle BANK_CREATE;
    private static final MethodHandle BANK_DESTROY;
    private static final MethodHandle PROGRAM_CREATE;
    private static final MethodHandle PROGRAM_DESTROY;
    private static final MethodHandle SCRATCH_BYTES;
    private static final MethodHandle SLICE_EVAL;

    private static final ThreadLocal<Scratch> SCRATCH = ThreadLocal.withInitial(Scratch::new);

    static {
        boolean ok = false;
        String status = "disabled";
        MethodHandle bankCreate = null;
        MethodHandle bankDestroy = null;
        MethodHandle programCreate = null;
        MethodHandle programDestroy = null;
        MethodHandle scratchBytes = null;
        MethodHandle sliceEval = null;
        try {
            NativeStreamLibrary.Loaded loaded = NativeStreamLibrary.get();
            if (!loaded.isLoaded()) {
                status = loaded.error();
            } else {
                SymbolLookup lookup = loaded.lookup();
                Optional<MemorySegment> abiSymbol = lookup.find("cs_noise_abi_version");
                if (abiSymbol.isEmpty()) {
                    status = "library has no noise ABI";
                } else {
                    MethodHandle abi = LINKER.downcallHandle(abiSymbol.get(), FunctionDescriptor.of(ValueLayout.JAVA_INT));
                    int version = (int) abi.invokeExact();
                    if (version != ABI_VERSION) {
                        status = "ABI mismatch: library=" + version + ", expected=" + ABI_VERSION;
                    } else {
                        bankCreate = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_noise_bank_create"),
                            FunctionDescriptor.of(ValueLayout.JAVA_LONG, ValueLayout.ADDRESS, ValueLayout.JAVA_LONG)
                        );
                        bankDestroy = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_noise_bank_destroy"),
                            FunctionDescriptor.ofVoid(ValueLayout.JAVA_LONG)
                        );
                        programCreate = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_wg_program_create"),
                            FunctionDescriptor.of(ValueLayout.JAVA_LONG, ValueLayout.ADDRESS, ValueLayout.JAVA_LONG)
                        );
                        programDestroy = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_wg_program_destroy"),
                            FunctionDescriptor.ofVoid(ValueLayout.JAVA_LONG)
                        );
                        scratchBytes = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_wg_program_scratch_bytes"),
                            FunctionDescriptor.of(ValueLayout.JAVA_LONG, ValueLayout.JAVA_LONG)
                        );
                        // Non-critical: blended slices take ~94 us, so critical(true) is not appropriate here.
                        sliceEval = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_wg_slice_eval"),
                            FunctionDescriptor.of(
                                ValueLayout.JAVA_INT,
                                ValueLayout.JAVA_LONG, ValueLayout.JAVA_LONG,
                                ValueLayout.ADDRESS, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                                ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                                ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                                ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                                ValueLayout.ADDRESS, ValueLayout.JAVA_INT,
                                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG
                            )
                        );
                        ok = true;
                        status = "enabled (" + loaded.path().getFileName() + ", abi=" + version + ")";
                    }
                }
            }
        } catch (Throwable t) {
            status = "load failed: " + t.getClass().getSimpleName() + ": " + t.getMessage();
            ok = false;
        }
        AVAILABLE = ok;
        STATUS = status;
        BANK_CREATE = bankCreate;
        BANK_DESTROY = bankDestroy;
        PROGRAM_CREATE = programCreate;
        PROGRAM_DESTROY = programDestroy;
        SCRATCH_BYTES = scratchBytes;
        SLICE_EVAL = sliceEval;
    }

    private NoiseNative() {
    }

    public static boolean isEnabled() {
        return AVAILABLE;
    }

    public static String statusDescription() {
        return STATUS;
    }

    public static long createBank(final byte[] blob) {
        if (!AVAILABLE || blob == null || blob.length == 0) {
            return 0L;
        }
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment segment = arena.allocate(blob.length);
            MemorySegment.copy(blob, 0, segment, ValueLayout.JAVA_BYTE, 0L, blob.length);
            long handle = (long) BANK_CREATE.invokeExact(segment, (long) blob.length);
            if (handle == 0L) {
                LOGGER.warn("cs_noise_bank_create rejected a {}-byte blob; native noise bank unavailable", blob.length);
            }
            return handle;
        } catch (Throwable t) {
            LOGGER.warn("cs_noise_bank_create failed for a {}-byte blob: {}", blob.length, t.toString());
            return 0L;
        }
    }

    public static void destroyBank(final long handle) {
        if (!AVAILABLE || handle == 0L) {
            return;
        }
        try {
            BANK_DESTROY.invokeExact(handle);
        } catch (Throwable ignored) {
        }
    }

    public static long createProgram(final byte[] blob) {
        if (!AVAILABLE || blob == null || blob.length == 0) {
            return 0L;
        }
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment segment = arena.allocate(blob.length);
            MemorySegment.copy(blob, 0, segment, ValueLayout.JAVA_BYTE, 0L, blob.length);
            return (long) PROGRAM_CREATE.invokeExact(segment, (long) blob.length);
        } catch (Throwable t) {
            return 0L;
        }
    }

    public static void destroyProgram(final long handle) {
        if (!AVAILABLE || handle == 0L) {
            return;
        }
        try {
            PROGRAM_DESTROY.invokeExact(handle);
        } catch (Throwable ignored) {
        }
    }

    public static long scratchBytes(final long programHandle) {
        if (!AVAILABLE || programHandle == 0L) {
            return 0L;
        }
        try {
            return (long) SCRATCH_BYTES.invokeExact(programHandle);
        } catch (Throwable t) {
            return 0L;
        }
    }

    /**
     * Evaluates a vertical density slice into {@code out[0..n)}.
     *
     * <p>{@code flatCaches} holds each flat cache's {@code values} array in the program's
     * flat-index order; each array must be laid out as
     * {@code values[x + z * flatSize]} with {@code flatSize = noiseSizeXZ + 1}. The
     * arrays are packed into the worker's direct segment once per chunk (the same
     * {@code flatCaches} identity is reused across slices). Returns {@link #OK} or a
     * negative {@code cs_status}; callers fall back to Java on any non-OK status.</p>
     */
    public static int evalSlice(
        final long bankHandle,
        final long programHandle,
        final long requiredScratchBytes,
        final double[][] flatCaches,
        final int flatSize,
        final int firstNoiseX,
        final int firstNoiseZ,
        final int blockX,
        final int blockZ,
        final int y0,
        final int dy,
        final double[] out,
        final int n
    ) {
        if (!AVAILABLE || bankHandle == 0L || programHandle == 0L) {
            return ERR_INVALID_ARG;
        }
        if (n < 0 || (n > 0 && (out == null || out.length < n))) {
            return ERR_INVALID_ARG;
        }
        if (requiredScratchBytes < 0L || requiredScratchBytes > Integer.MAX_VALUE) {
            return ERR_TOO_LARGE;
        }
        final int flatCount = flatCaches == null ? 0 : flatCaches.length;
        if (flatCount < 0 || (flatCount > 0 && flatSize <= 0)) {
            return ERR_INVALID_ARG;
        }

        Scratch s = SCRATCH.get();
        long plane = (long) flatSize * (long) flatSize;
        if (flatCount > 0 && plane > Integer.MAX_VALUE) {
            return ERR_TOO_LARGE;
        }
        long neededFlat = plane * flatCount;
        if (flatCount > 0 && neededFlat / flatCount != plane) {
            return ERR_TOO_LARGE;
        }
        if (neededFlat > (Integer.MAX_VALUE / 8L)) {
            return ERR_TOO_LARGE;
        }

        boolean releaseFlat = false;
        boolean releaseOut = false;
        boolean releaseWork = false;
        final double[][] lastFlatOwner = s.flatOwner == null ? null : s.flatOwner.get();
        if (lastFlatOwner != flatCaches || s.packedFlatSize != flatSize || s.packedFlatCount != flatCount) {
            if (flatCount > 0) {
                if (neededFlat > s.flatCapacity) {
                    long newCapacity;
                    if (neededFlat > MAX_RETAINED_FLAT_ELEMENTS) {
                        newCapacity = neededFlat;
                        releaseFlat = true;
                    } else {
                        newCapacity = Math.max(neededFlat, Math.max(256L, s.flatCapacity * 2L));
                    }
                    if (newCapacity > (Integer.MAX_VALUE / 8L)) {
                        return ERR_TOO_LARGE;
                    }
                    // Each buffer uses its own auto arena with JAVA_DOUBLE layout for guaranteed 8-byte alignment.
                    s.flatCaches = Arena.ofAuto().allocate(ValueLayout.JAVA_DOUBLE, newCapacity);
                    s.flatCapacity = newCapacity;
                }
                int planeInt = (int) plane;
                for (int i = 0; i < flatCount; i++) {
                    double[] values = flatCaches[i];
                    if (values == null || values.length != planeInt) {
                        if (releaseFlat) {
                            s.flatCaches = MemorySegment.NULL;
                            s.flatCapacity = 0L;
                        }
                        return ERR_INVALID_ARG;
                    }
                    MemorySegment.copy(values, 0, s.flatCaches, ValueLayout.JAVA_DOUBLE, (long) i * plane * 8L, planeInt);
                }
            }
            s.flatOwner = flatCaches == null ? null : new WeakReference<>(flatCaches);
            s.packedFlatSize = flatSize;
            s.packedFlatCount = flatCount;
        }

        if (n > 0 && n > s.outCapacity) {
            long newCapacity;
            if (n > MAX_RETAINED_OUT_ELEMENTS) {
                newCapacity = n;
                releaseOut = true;
            } else {
                newCapacity = Math.max((long) n, Math.max(256L, s.outCapacity * 2L));
            }
            if (newCapacity > (Integer.MAX_VALUE / 8L)) {
                return ERR_TOO_LARGE;
            }
            s.out = Arena.ofAuto().allocate(ValueLayout.JAVA_DOUBLE, newCapacity);
            s.outCapacity = newCapacity;
        }

        if (requiredScratchBytes > s.workCapacity) {
            long newCapacity;
            if (requiredScratchBytes > MAX_RETAINED_WORK_BYTES) {
                newCapacity = requiredScratchBytes;
                releaseWork = true;
            } else {
                newCapacity = Math.max(requiredScratchBytes, Math.max(4096L, s.workCapacity * 2L));
            }
            if (newCapacity > Integer.MAX_VALUE) {
                return ERR_TOO_LARGE;
            }
            s.work = Arena.ofAuto().allocate(newCapacity);
            s.workCapacity = newCapacity;
        }

        final MemorySegment flatSegment = flatCount == 0 ? MemorySegment.NULL : s.flatCaches;
        final MemorySegment outSegment = n == 0 ? MemorySegment.NULL : s.out;
        final MemorySegment workSegment = requiredScratchBytes == 0L ? MemorySegment.NULL : s.work;

        int status;
        try {
            status = (int) SLICE_EVAL.invokeExact(
                bankHandle, programHandle,
                flatSegment, flatCount, flatSize,
                firstNoiseX, firstNoiseZ,
                blockX, blockZ,
                y0, dy,
                outSegment, n,
                workSegment, requiredScratchBytes
            );
        } catch (Throwable t) {
            status = ERR_INTERNAL;
        }

        if (status == OK && n > 0) {
            MemorySegment.copy(s.out, ValueLayout.JAVA_DOUBLE, 0L, out, 0, n);
        }
        if (releaseFlat) {
            s.flatCaches = MemorySegment.NULL;
            s.flatCapacity = 0L;
            s.flatOwner = null;
            s.packedFlatSize = -1;
            s.packedFlatCount = -1;
        }
        if (releaseOut) {
            s.out = MemorySegment.NULL;
            s.outCapacity = 0L;
        }
        if (releaseWork) {
            s.work = MemorySegment.NULL;
            s.workCapacity = 0L;
        }
        return status;
    }

    // Retained per-thread scratch caps; larger one-off buffers are transient (released after the call).
    private static final long MAX_RETAINED_FLAT_ELEMENTS = 262_144L;
    private static final long MAX_RETAINED_OUT_ELEMENTS = 65_536L;
    private static final long MAX_RETAINED_WORK_BYTES = 4_194_304L;

    private static final class Scratch {
        // Each segment is backed by its own Arena.ofAuto() so capacity growth frees old buffers
        // and terminated worker threads never leak native memory.
        MemorySegment out = MemorySegment.NULL;
        long outCapacity;
        MemorySegment flatCaches = MemorySegment.NULL;
        long flatCapacity;
        MemorySegment work = MemorySegment.NULL;
        long workCapacity;
        WeakReference<double[][]> flatOwner;
        int packedFlatSize = -1;
        int packedFlatCount = -1;
    }

    /**
     * Native bank/program lifetime holder. All programs created through a bank are
     * destroyed by the same cleaner action, so a collected {@code RandomState} releases
     * both the bank and its compiled tapes.
     */
    public static final class Bank implements AutoCloseable {
        private static final Cleaner CLEANER = Cleaner.create();

        private final Cleanup cleanup;
        private final Cleaner.Cleanable cleanable;

        private Bank(final long handle) {
            this.cleanup = new Cleanup(handle);
            this.cleanable = CLEANER.register(this, this.cleanup);
        }

        public static Bank create(final byte[] blob) {
            long handle = NoiseNative.createBank(blob);
            return handle == 0L ? null : new Bank(handle);
        }

        public long handle() {
            return this.cleanup.bankHandle.get();
        }

        public Program createProgram(final byte[] blob, final int flatCount) {
            if (this.handle() == 0L || blob == null) {
                return null;
            }
            long handle = NoiseNative.createProgram(blob);
            if (handle == 0L) {
                return null;
            }
            long scratch = NoiseNative.scratchBytes(handle);
            if (scratch <= 0L) {
                NoiseNative.destroyProgram(handle);
                return null;
            }
            if (!this.cleanup.addProgram(handle)) {
                NoiseNative.destroyProgram(handle);
                return null;
            }
            return new Program(this, handle, scratch, flatCount);
        }

        @Override
        public void close() {
            this.cleanable.clean();
        }

        private static final class Cleanup implements Runnable {
            final AtomicLong bankHandle;
            final ReentrantReadWriteLock lock = new ReentrantReadWriteLock();
            private final ArrayList<Long> programs = new ArrayList<>();

            private Cleanup(final long handle) {
                this.bankHandle = new AtomicLong(handle);
            }

            synchronized boolean addProgram(final long handle) {
                if (this.bankHandle.get() == 0L) {
                    return false;
                }
                this.programs.add(handle);
                return true;
            }

            @Override
            public void run() {
                final ReentrantReadWriteLock.WriteLock writeLock = this.lock.writeLock();
                writeLock.lock();
                try {
                    final Long[] pending;
                    synchronized (this) {
                        pending = this.programs.toArray(new Long[0]);
                        this.programs.clear();
                    }
                    long bank = this.bankHandle.getAndSet(0L);
                    for (Long program : pending) {
                        if (program != null && program != 0L) {
                            NoiseNative.destroyProgram(program);
                        }
                    }
                    if (bank != 0L) {
                        NoiseNative.destroyBank(bank);
                    }
                } finally {
                    writeLock.unlock();
                }
            }
        }
    }

    /** Immutable compiled tape program bound to its owning {@link Bank}. */
    public static final class Program {
        private final Bank bank;
        private final long handle;
        private final long scratchBytes;
        private final int flatCount;

        private Program(final Bank bank, final long handle, final long scratchBytes, final int flatCount) {
            this.bank = bank;
            this.handle = handle;
            this.scratchBytes = scratchBytes;
            this.flatCount = flatCount;
        }

        public long handle() {
            return this.handle;
        }

        public long scratchBytes() {
            return this.scratchBytes;
        }

        public int flatCount() {
            return this.flatCount;
        }

        public boolean isValid() {
            return this.handle != 0L && this.bank.handle() != 0L;
        }

        public int evalSlice(
            final double[][] flatCaches,
            final int flatSize,
            final int firstNoiseX,
            final int firstNoiseZ,
            final int blockX,
            final int blockZ,
            final int y0,
            final int dy,
            final double[] out,
            final int n
        ) {
            final ReentrantReadWriteLock.ReadLock readLock = this.bank.cleanup.lock.readLock();
            readLock.lock();
            try {
                final long bankHandle = this.bank.handle();
                if (bankHandle == 0L || this.handle == 0L) {
                    return ERR_INVALID_ARG;
                }
                return NoiseNative.evalSlice(
                    bankHandle, this.handle, this.scratchBytes,
                    flatCaches, flatSize,
                    firstNoiseX, firstNoiseZ,
                    blockX, blockZ, y0, dy,
                    out, n
                );
            } finally {
                readLock.unlock();
            }
        }
    }
}
