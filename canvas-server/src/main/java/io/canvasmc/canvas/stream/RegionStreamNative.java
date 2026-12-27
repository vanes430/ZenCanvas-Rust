package io.canvasmc.canvas.stream;

import java.io.IOException;
import java.io.InputStream;
import java.lang.foreign.Arena;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.SymbolLookup;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;
import java.lang.ref.Cleaner;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.security.MessageDigest;
import java.util.HexFormat;
import java.util.Locale;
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
    private static final Arena LIBRARY_ARENA = Arena.ofShared();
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
    private static final MethodHandle TRAP_MSG;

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
        MethodHandle trapCode = null, trapMsg = null;
        try {
            Path path = resolveLibrary();
            if (path == null) {
                status = "no bundled library for " + platform();
            } else {
                SymbolLookup lookup = SymbolLookup.libraryLookup(path, LIBRARY_ARENA);
                var abiSymbol = lookup.find("cs_region_abi_version");
                if (abiSymbol.isEmpty()) {
                    status = "library has no region ABI";
                } else {
                    trapCode = LINKER.downcallHandle(find(lookup, "canvas_last_trap_code"), FunctionDescriptor.of(ValueLayout.JAVA_INT));
                    trapMsg = LINKER.downcallHandle(find(lookup, "canvas_last_trap_msg"), FunctionDescriptor.of(ValueLayout.ADDRESS));
                    MethodHandle abi = LINKER.downcallHandle(abiSymbol.get(), FunctionDescriptor.of(ValueLayout.JAVA_INT));
                    int version = (int) abi.invokeExact();
                    String abiTrap = trapDescription(trapCode, trapMsg, "cs_region_abi_version");
                    if (abiTrap != null) {
                        status = abiTrap;
                    } else if (version != ABI_VERSION) {
                        status = "ABI mismatch: library=" + version + ", expected=" + ABI_VERSION;
                    } else {
                        // Non-critical: cs_region_get/put perform disk I/O, Zstd decompression, and busy-sleeps;
                        // critical(true) would block JVM GC safepoints for the entire duration.
                        get = LINKER.downcallHandle(
                            find(lookup, "cs_region_get"),
                            FunctionDescriptor.of(
                                ValueLayout.JAVA_INT,
                                ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                                ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS
                            )
                        );
                        put = LINKER.downcallHandle(
                            find(lookup, "cs_region_put"),
                            FunctionDescriptor.of(
                                ValueLayout.JAVA_INT,
                                ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT,
                                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG
                            )
                        );
                        clear = LINKER.downcallHandle(
                            find(lookup, "cs_region_clear"),
                            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT)
                        );
                        has = LINKER.downcallHandle(
                            find(lookup, "cs_region_has"),
                            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT)
                        );
                        exists = LINKER.downcallHandle(
                            find(lookup, "cs_region_exists"),
                            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT)
                        );
                        flush = LINKER.downcallHandle(
                            find(lookup, "cs_region_flush"),
                            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG)
                        );
                        close = LINKER.downcallHandle(
                            find(lookup, "cs_region_close"),
                            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG)
                        );
                        fileExists = LINKER.downcallHandle(
                            find(lookup, "cs_region_file_exists"),
                            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.ADDRESS)
                        );
                        openLinear = LINKER.downcallHandle(
                            find(lookup, "cs_region_open_linear"),
                            FunctionDescriptor.of(ValueLayout.JAVA_LONG, ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT)
                        );
                        recover = LINKER.downcallHandle(
                            find(lookup, "cs_region_recover"),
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
        TRAP_MSG = trapMsg;
    }

    /**
     * Reads (and thereby clears semantics of) the thread-local Rust trap record immediately after
     * a native call. Native cdylib exports return their zero sentinel on a trap, so a zero status
     * or handle is only trustworthy once this record is zero too.
     */
    private static String trapDescription(final MethodHandle trapCode, final MethodHandle trapMsg, final String operation) {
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
        try {
            MemorySegment ptr = (MemorySegment) trapMsg.invokeExact();
            if (ptr != null && ptr.address() != 0L) {
                message = ptr.reinterpret(1024L).getString(0L);
            }
        } catch (Throwable ignored) {
        }
        if (message.isEmpty()) {
            message = "<no message>";
        }
        return operation + " trapped in Rust native code (code=" + code + "): " + message;
    }

    private static String trapDescription(final String operation) {
        if (TRAP_CODE == null || TRAP_MSG == null) {
            return null;
        }
        return trapDescription(TRAP_CODE, TRAP_MSG, operation);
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
        requireLinearHeader(path);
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

    /**
     * Reject non-empty region files that are not B_LINEAR before handing them to the native
     * engine. Older debug runs with the Java fallback could leave Anvil data under a
     * .b_linear name; fail with a clear upgrade error instead of a generic open failure.
     */
    private static void requireLinearHeader(final Path path) throws IOException {
        if (!Files.isRegularFile(path)) {
            return;
        }
        final long size = Files.size(path);
        if (size == 0L) {
            return;
        }
        if (size < 4L) {
            throw legacyRegionError(path);
        }
        final byte[] magic = new byte[4];
        try (InputStream in = Files.newInputStream(path)) {
            int read = in.readNBytes(magic, 0, 4);
            if (read == 4 && magic[0] == 'B' && magic[1] == 'L' && magic[2] == 'I' && magic[3] == 'N') {
                return;
            }
        }
        throw legacyRegionError(path);
    }

    private static IOException legacyRegionError(final Path path) {
        return new IOException("Region file " + path + " is not a Rust B_LINEAR file (missing BLIN header). "
            + "It may contain legacy Anvil data from an older Java-fallback run; this build does not convert region files. "
            + "Restore a B_LINEAR backup or regenerate the world/region before starting.");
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
        if (handle == 0L) {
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

    private static MemorySegment find(SymbolLookup lookup, String name) {
        Optional<MemorySegment> symbol = lookup.find(name);
        if (symbol.isEmpty()) {
            throw new LinkageError("missing native symbol " + name);
        }
        return symbol.get();
    }

    private static Path resolveLibrary() throws Exception {
        String override = System.getProperty(LIBRARY_PROPERTY, "").trim();
        if (!override.isEmpty()) {
            Path path = Path.of(override);
            if (!Files.isRegularFile(path)) {
                throw new IllegalArgumentException("library not found: " + path);
            }
            return path;
        }
        String platform = platform();
        String resource = "/native/" + platform + "/" + libraryName(platform);
        try (InputStream in = RegionStreamNative.class.getResourceAsStream(resource)) {
            if (in == null) {
                return null;
            }
            byte[] bytes = in.readAllBytes();
            String digest = HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest(bytes)).substring(0, 16);
            Path dir = Path.of(System.getProperty("java.io.tmpdir"), "canvas-stream-native");
            Files.createDirectories(dir);
            Path target = dir.resolve(digest + "-" + libraryName(platform));
            if (!Files.isRegularFile(target) || Files.size(target) != bytes.length) {
                Path temp = Files.createTempFile(dir, "libcanvas_stream-", ".tmp");
                try {
                    Files.write(temp, bytes);
                    try {
                        Files.move(temp, target, StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE);
                    } catch (java.nio.file.AtomicMoveNotSupportedException e) {
                        Files.move(temp, target, StandardCopyOption.REPLACE_EXISTING);
                    }
                } finally {
                    Files.deleteIfExists(temp);
                }
            }
            return target;
        }
    }

    private static String platform() {
        String os = System.getProperty("os.name", "").toLowerCase(Locale.ROOT);
        String arch = System.getProperty("os.arch", "").toLowerCase(Locale.ROOT);
        String osPart;
        if (os.contains("win")) {
            osPart = "windows";
        } else if (os.contains("mac") || os.contains("darwin")) {
            osPart = "macos";
        } else if (os.contains("linux")) {
            osPart = "linux";
        } else {
            osPart = os.replaceAll("[^a-z0-9]+", "");
        }
        String archPart;
        if (arch.contains("aarch64") || arch.contains("arm64")) {
            archPart = "arm64";
        } else if (arch.contains("amd64") || arch.contains("x86_64") || arch.contains("x64")) {
            archPart = "x64";
        } else {
            archPart = arch.replaceAll("[^a-z0-9]+", "");
        }
        return osPart + "-" + archPart;
    }

    private static String libraryName(String platform) {
        if (platform.startsWith("windows")) {
            return "canvas_stream.dll";
        }
        if (platform.startsWith("macos")) {
            return "libcanvas_stream.dylib";
        }
        return "libcanvas_stream.so";
    }
}
