package io.canvasmc.canvas.stream;

import java.io.IOException;
import java.lang.foreign.Arena;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.SymbolLookup;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;
import java.lang.ref.Cleaner;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Objects;
import java.util.Optional;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Panama FFM bridge to the Rust-native B_LINEAR region engine in libcanvas_stream.
 * RegionFile delegates every read/write/clear/flush/close to this hardcoded backend;
 * Java never parses or writes region file contents directly.
 */
public final class RegionStreamNative {
    public static final int ABI_VERSION = 2;
    public static final String LIBRARY_PROPERTY = "canvas.stream.library";

    public static final int OK = 0;
    public static final int ERR_IO = -2;
    public static final int ERR_CORRUPT = -3;
    public static final int ERR_TOO_LARGE = -7;
    public static final int ERR_NOT_FOUND = -9;

    private static final Linker LINKER = Linker.nativeLinker();
    private static final boolean AVAILABLE;
    private static final String STATUS;
    private static final MethodHandle GET;
    private static final MethodHandle PUT;
    private static final MethodHandle CLEAR;
    private static final MethodHandle HAS;
    private static final MethodHandle EXISTS;
    private static final MethodHandle FLUSH;
    private static final MethodHandle CLOSE;
    private static final MethodHandle FILE_EXISTS;
    private static final MethodHandle OPEN_LINEAR;
    private static final MethodHandle RECOVER;
    private static final MethodHandle TRAP_CODE;
    private static final MethodHandle TRAP_MSG_COPY;
    private static final MethodHandle TRAP_MSG_LEGACY;

    private static final Cleaner CLEANER = Cleaner.create();
    private static final int INITIAL_READ_BUF_BYTES = 65536;
    private static final int INITIAL_WRITE_BUF_BYTES = 65536;
    private static final int MAX_POOLED_WRITE_BYTES = 262144;

    private static final ThreadLocal<Scratch> SCRATCH = ThreadLocal.withInitial(Scratch::new);

    public record ChunkData(byte[] payload, int versionId, boolean external) {
    }

    private static final class Scratch {
        // Off-heap GC-managed segments allow non-critical downcalls (preventing GC safepoint stalls
        // during disk I/O, Zstd decompression, or handle-busy sleeps) without leaking on thread exit.
        final MemorySegment length = Arena.ofAuto().allocate(ValueLayout.JAVA_LONG);
        final MemorySegment version = Arena.ofAuto().allocate(ValueLayout.JAVA_BYTE);
        final MemorySegment external = Arena.ofAuto().allocate(ValueLayout.JAVA_INT);
        final MemorySegment readSeg = Arena.ofAuto().allocate(INITIAL_READ_BUF_BYTES);
        MemorySegment writeSeg = Arena.ofAuto().allocate(INITIAL_WRITE_BUF_BYTES);
    }

    static {
        boolean ok = false;
        String status = "not loaded";
        MethodHandle get = null, put = null, clear = null, has = null, exists = null, flush = null, close = null, fileExists = null, openLinear = null, recover = null;
        MethodHandle trapCode = null, trapMsgCopy = null, trapMsgLegacy = null;
        try {
            NativeStreamLibrary.Loaded loaded = NativeStreamLibrary.get();
            if (!loaded.isLoaded()) {
                status = loaded.error();
            } else {
                Path path = loaded.path();
                SymbolLookup lookup = loaded.lookup();
                var abiSymbol = lookup.find("cs_region_abi_version");
                if (abiSymbol.isEmpty()) {
                    status = "library has no region ABI";
                } else {
                    trapCode = LINKER.downcallHandle(NativeStreamLibrary.find(lookup, "canvas_last_trap_code"), FunctionDescriptor.of(ValueLayout.JAVA_INT));
                    // Prefer the copy export; v2 library overrides built before it existed only export
                    // the pointer-returning accessor.
                    var copySymbol = lookup.find("canvas_last_trap_msg_copy");
                    if (copySymbol.isPresent()) {
                        trapMsgCopy = LINKER.downcallHandle(
                            copySymbol.get(),
                            FunctionDescriptor.of(ValueLayout.JAVA_LONG, ValueLayout.ADDRESS, ValueLayout.JAVA_LONG)
                        );
                    } else {
                        trapMsgLegacy = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "canvas_last_trap_msg"),
                            FunctionDescriptor.of(ValueLayout.ADDRESS)
                        );
                    }
                    MethodHandle abi = LINKER.downcallHandle(abiSymbol.get(), FunctionDescriptor.of(ValueLayout.JAVA_INT));
                    int version = (int) abi.invokeExact();
                    String abiTrap = trapDescription(trapCode, trapMsgCopy, trapMsgLegacy, "cs_region_abi_version");
                    if (abiTrap != null) {
                        status = abiTrap;
                    } else if (version != ABI_VERSION) {
                        status = "ABI mismatch: library=" + version + ", expected=" + ABI_VERSION;
                    } else {
                        // Non-critical: cs_region_get/put perform disk I/O, Zstd decompression, and busy-sleeps;
                        // critical(true) would block JVM GC safepoints for the entire duration.
                        get = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_region_get"),
                            FunctionDescriptor.of(
                                ValueLayout.JAVA_INT,
                                ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                                ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS
                            )
                        );
                        put = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_region_put"),
                            FunctionDescriptor.of(
                                ValueLayout.JAVA_INT,
                                ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG
                            )
                        );
                        clear = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_region_clear"),
                            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT)
                        );
                        has = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_region_has"),
                            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT)
                        );
                        exists = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_region_exists"),
                            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT)
                        );
                        flush = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_region_flush"),
                            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG)
                        );
                        close = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_region_close"),
                            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG)
                        );
                        fileExists = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_region_file_exists"),
                            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.ADDRESS)
                        );
                        openLinear = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_region_open_linear"),
                            FunctionDescriptor.of(ValueLayout.JAVA_LONG, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT)
                        );
                        recover = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_region_recover"),
                            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT)
                        );
                        ok = true;
                        status = "enabled (" + path.getFileName() + ", abi=" + version + ", format=b_linear)";
                    }
                }
            }
        } catch (Throwable t) {
            status = "load failed: " + t.getClass().getSimpleName() + ": " + t.getMessage();
            ok = false;
        }
        AVAILABLE = ok;
        STATUS = status;
        GET = get;
        PUT = put;
        CLEAR = clear;
        HAS = has;
        EXISTS = exists;
        FLUSH = flush;
        CLOSE = close;
        FILE_EXISTS = fileExists;
        OPEN_LINEAR = openLinear;
        RECOVER = recover;
        TRAP_CODE = trapCode;
        TRAP_MSG_COPY = trapMsgCopy;
        TRAP_MSG_LEGACY = trapMsgLegacy;
    }

    /**
     * Reads the thread-local Rust trap record immediately after a native call into a Java-owned
     * buffer (avoiding {@code MemorySegment.reinterpret} on raw native pointers). Falls back to the
     * legacy pointer accessor for older v2 libraries that lack {@code canvas_last_trap_msg_copy}.
     */
    private static String trapDescription(final MethodHandle trapCode, final MethodHandle trapMsgCopy, final MethodHandle trapMsgLegacy, final String operation) {
        int code;
        try {
            code = (int) trapCode.invokeExact();
        } catch (Throwable t) {
            return operation + ": failed to query native trap state: " + t;
        }
        if (code == 0) {
            return null;
        }
        String message = "<unavailable>";
        if (trapMsgCopy == null) {
            try {
                MemorySegment ptr = (MemorySegment) trapMsgLegacy.invokeExact();
                message = MemorySegment.NULL.equals(ptr) ? "" : ptr.reinterpret(1024L).getString(0L);
            } catch (Throwable ignored) {
            }
        } else {
            try (Arena arena = Arena.ofConfined()) {
                MemorySegment buf = arena.allocate(1024L);
                long written = (long) trapMsgCopy.invokeExact(buf, buf.byteSize());
                if (written > 0L && written <= buf.byteSize()) {
                    byte[] bytes = new byte[(int) written];
                    MemorySegment.copy(buf, ValueLayout.JAVA_BYTE, 0L, bytes, 0, (int) written);
                    message = new String(bytes, StandardCharsets.UTF_8);
                } else {
                    message = "";
                }
            } catch (Throwable ignored) {
            }
        }
        if (message.isEmpty()) {
            message = "<no message>";
        }
        return operation + " trapped in Rust native code (code=" + code + "): " + message;
    }

    private static String trapDescription(final String operation) {
        if (TRAP_CODE == null || (TRAP_MSG_COPY == null && TRAP_MSG_LEGACY == null)) {
            return null;
        }
        return trapDescription(TRAP_CODE, TRAP_MSG_COPY, TRAP_MSG_LEGACY, operation);
    }

    /**
     * Reads the trap record (while the current thread still owns any TAKEN slot), then recovers
     * that slot on this same native thread before returning the error. Cross-thread close workers
     * can then claim the poison IDLE slot and retire it; a live BUSY box is left untouched.
     */
    private static String trapDescription(final String operation, final long handle, final boolean retire) {
        String trap = trapDescription(operation);
        if (trap != null && handle != 0L && RECOVER != null) {
            try {
                int rc = (int) RECOVER.invokeExact(handle, retire ? 1 : 0);
                if (rc != OK) {
                    trap += " [native trap recovery failed: " + rc + "]";
                }
            } catch (Throwable t) {
                trap += " [native trap recovery threw: " + t + "]";
            }
        }
        return trap;
    }

    private static void checkTrap(final String operation) throws IOException {
        String trap = trapDescription(operation);
        if (trap != null) {
            throw new IOException(trap);
        }
    }

    private static void checkTrap(final String operation, final long handle, final boolean retire) throws IOException {
        String trap = trapDescription(operation, handle, retire);
        if (trap != null) {
            throw new IOException(trap);
        }
    }

    private static void checkTrapUnchecked(final String operation, final long handle) {
        String trap = trapDescription(operation, handle, false);
        if (trap != null) {
            throw new IllegalStateException(trap);
        }
    }

    private RegionStreamNative() {
    }

    public static boolean isEnabled() {
        return AVAILABLE;
    }

    public static String status() {
        return STATUS;
    }

    public static boolean fileExists(final Path path) {
        if (!AVAILABLE) {
            return Files.exists(path);
        }
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment p = arena.allocateFrom(path.toAbsolutePath().toString());
            int result = (int) FILE_EXISTS.invokeExact(p);
            checkTrapUnchecked("cs_region_file_exists", 0L);
            return result != 0;
        } catch (Throwable t) {
            if (t instanceof IllegalStateException ise) {
                throw ise;
            }
            throw new IllegalStateException("cs_region_file_exists failed", t);
        }
    }

    public static long open(final Path path, final Path folder, final boolean sync, final int versionId) throws IOException {
        if (!AVAILABLE) {
            throw new IOException("Rust B_LINEAR native region backend is unavailable: " + STATUS);
        }
        Objects.requireNonNull(path, "path");
        Objects.requireNonNull(folder, "folder");
        // Rust owns all on-disk format validation (BLIN header, version, journal replay).
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment p = arena.allocateFrom(path.toAbsolutePath().toString());
            MemorySegment f = arena.allocateFrom(folder.toAbsolutePath().toString());
            long handle = (long) OPEN_LINEAR.invokeExact(p, f, sync ? 1 : 0, versionId);
            checkTrap("cs_region_open_linear");
            if (handle == 0L) {
                throw new IOException("native region open failed for " + path);
            }
            return handle;
        } catch (Throwable t) {
            if (t instanceof IOException io) {
                throw io;
            }
            throw new IOException("native region open failed for " + path, t);
        }
    }

    public static Cleaner.Cleanable registerCleaner(final Object owner, final AtomicLong handleRef) {
        return CLEANER.register(owner, () -> {
            final long h = handleRef.getAndSet(0L);
            if (h != 0L) {
                try {
                    close(h);
                } catch (Throwable ignored) {
                }
            }
        });
    }

    public static ChunkData read(final long handle, final int chunkX, final int chunkZ) throws IOException {
        if (!AVAILABLE || handle == 0L) {
            throw new IOException("invalid native region handle");
        }
        Scratch s = SCRATCH.get();
        // Single-call fast path into a reusable 64 KiB off-heap buffer (avoids a second FFI downcall
        // and hot-box lease claim/restore for typical chunks). Falls back to a confined exact-size
        // allocation when the payload exceeds the scratch buffer.
        s.length.set(ValueLayout.JAVA_LONG, 0L, 0L);
        int status;
        try {
            status = (int) GET.invokeExact(handle, chunkX, chunkZ, s.readSeg, s.readSeg.byteSize(), s.length, s.version, s.external);
        } catch (Throwable t) {
            throw new IOException("cs_region_get failed", t);
        }
        checkTrap("cs_region_get", handle, false);
        if (status == ERR_NOT_FOUND) {
            return null;
        }
        if (status == ERR_CORRUPT) {
            throw new IOException("native region read failed: corrupt bucket or record (chunk " + chunkX + "," + chunkZ + ")");
        }
        if (status == OK) {
            long got = s.length.get(ValueLayout.JAVA_LONG, 0L);
            if (got < 0 || got > s.readSeg.byteSize()) {
                throw new IOException("native region read returned invalid size " + got);
            }
            byte[] payload;
            if (got == 0L) {
                payload = new byte[0];
            } else {
                payload = new byte[(int) got];
                MemorySegment.copy(s.readSeg, ValueLayout.JAVA_BYTE, 0L, payload, 0, (int) got);
            }
            int version = s.version.get(ValueLayout.JAVA_BYTE, 0L) & 0xFF;
            boolean external = s.external.get(ValueLayout.JAVA_INT, 0L) != 0;
            return new ChunkData(payload, version, external);
        }
        if (status != ERR_TOO_LARGE) {
            throw new IOException("native region read failed (" + status + ")");
        }
        long actual = s.length.get(ValueLayout.JAVA_LONG, 0L);
        if (actual < 0 || actual > Integer.MAX_VALUE) {
            return null;
        }
        byte[] payload;
        if (actual == 0L) {
            payload = new byte[0];
        } else {
            try (Arena tmp = Arena.ofConfined()) {
                MemorySegment seg = tmp.allocate(actual);
                try {
                    status = (int) GET.invokeExact(handle, chunkX, chunkZ,
                        seg, actual, s.length, s.version, s.external);
                } catch (Throwable t) {
                    throw new IOException("cs_region_get failed", t);
                }
                checkTrap("cs_region_get", handle, false);
                if (status == ERR_NOT_FOUND) {
                    return null;
                }
                if (status == ERR_CORRUPT) {
                    throw new IOException("native region read failed: corrupt bucket or record (chunk " + chunkX + "," + chunkZ + ")");
                }
                if (status != OK) {
                    throw new IOException("native region read failed (" + status + ")");
                }
                long got = s.length.get(ValueLayout.JAVA_LONG, 0L);
                if (got < 0 || got > actual) {
                    throw new IOException("native region read returned invalid size " + got);
                }
                payload = new byte[(int) got];
                if (got > 0L) {
                    MemorySegment.copy(seg, ValueLayout.JAVA_BYTE, 0L, payload, 0, (int) got);
                }
            }
        }
        int version = s.version.get(ValueLayout.JAVA_BYTE, 0L) & 0xFF;
        boolean external = s.external.get(ValueLayout.JAVA_INT, 0L) != 0;
        return new ChunkData(payload, version, external);
    }

    public static void write(final long handle, final int chunkX, final int chunkZ, final byte[] data) throws IOException {
        write(handle, chunkX, chunkZ, data, 0, data.length);
    }

    public static void write(final long handle, final int chunkX, final int chunkZ,
                             final byte[] data, final int offset, final int length) throws IOException {
        if (!AVAILABLE || handle == 0L) {
            throw new IOException("invalid native region handle");
        }
        Objects.requireNonNull(data, "data");
        Objects.checkFromIndexSize(offset, length, data.length);
        int status;
        if (length <= MAX_POOLED_WRITE_BYTES) {
            Scratch s = SCRATCH.get();
            if (length > s.writeSeg.byteSize()) {
                long newCap = Math.min((long) MAX_POOLED_WRITE_BYTES, Math.max((long) length, s.writeSeg.byteSize() * 2L));
                s.writeSeg = Arena.ofAuto().allocate(newCap);
            }
            if (length > 0) {
                MemorySegment.copy(data, offset, s.writeSeg, ValueLayout.JAVA_BYTE, 0L, length);
            }
            try {
                status = (int) PUT.invokeExact(handle, chunkX, chunkZ, s.writeSeg, (long) length);
            } catch (Throwable t) {
                throw new IOException("cs_region_put failed", t);
            }
            checkTrap("cs_region_put", handle, false);
        } else {
            try (Arena tmp = Arena.ofConfined()) {
                MemorySegment seg = tmp.allocate(length);
                MemorySegment.copy(data, offset, seg, ValueLayout.JAVA_BYTE, 0L, length);
                try {
                    status = (int) PUT.invokeExact(handle, chunkX, chunkZ, seg, (long) length);
                } catch (Throwable t) {
                    throw new IOException("cs_region_put failed", t);
                }
                checkTrap("cs_region_put", handle, false);
            }
        }
        if (status != OK) {
            throw new IOException("native region write failed (" + status + ")");
        }
    }

    public static void clear(final long handle, final int chunkX, final int chunkZ) throws IOException {
        if (!AVAILABLE || handle == 0L) {
            throw new IOException("invalid native region handle");
        }
        int status;
        try {
            status = (int) CLEAR.invokeExact(handle, chunkX, chunkZ);
        } catch (Throwable t) {
            throw new IOException("cs_region_clear failed", t);
        }
        checkTrap("cs_region_clear", handle, false);
        if (status != OK) {
            throw new IOException("native region clear failed (" + status + ")");
        }
    }

    public static boolean hasChunk(final long handle, final int chunkX, final int chunkZ) {
        if (!AVAILABLE || handle == 0L) {
            return false;
        }
        int result;
        try {
            result = (int) HAS.invokeExact(handle, chunkX, chunkZ);
        } catch (Throwable t) {
            throw new IllegalStateException("cs_region_has failed", t);
        }
        checkTrapUnchecked("cs_region_has", handle);
        return result != 0;
    }

    public static boolean chunkExists(final long handle, final int chunkX, final int chunkZ) {
        if (!AVAILABLE || handle == 0L) {
            return false;
        }
        int result;
        try {
            result = (int) EXISTS.invokeExact(handle, chunkX, chunkZ);
        } catch (Throwable t) {
            throw new IllegalStateException("cs_region_exists failed", t);
        }
        checkTrapUnchecked("cs_region_exists", handle);
        return result != 0;
    }

    public static void flush(final long handle) throws IOException {
        if (!AVAILABLE || handle == 0L) {
            throw new IOException("invalid native region handle");
        }
        int status;
        try {
            status = (int) FLUSH.invokeExact(handle);
        } catch (Throwable t) {
            throw new IOException("cs_region_flush failed", t);
        }
        checkTrap("cs_region_flush", handle, false);
        if (status != OK) {
            throw new IOException("native region flush failed (" + status + ")");
        }
    }

    public static void close(final long handle) throws IOException {
        if (!AVAILABLE || handle == 0L) {
            return;
        }
        int status;
        try {
            status = (int) CLOSE.invokeExact(handle);
        } catch (Throwable t) {
            throw new IOException("cs_region_close failed", t);
        }
        checkTrap("cs_region_close", handle, true);
        if (status != OK) {
            throw new IOException("native region close failed (" + status + ")");
        }
    }
}
