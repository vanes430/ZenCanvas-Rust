package io.canvasmc.canvas.stream;

import java.io.InputStream;
import java.lang.foreign.Arena;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.SymbolLookup;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.security.MessageDigest;
import java.util.HexFormat;
import java.util.Locale;
import java.util.Optional;

/**
 * Safe, zero-allocation Panama FFM bridge to the Rust-native NBT flat-slab codec ({@code cs_nbt_*}).
 *
 * <p>Uses heap-backed thread-local scratch segments to avoid contended shared-session counters
 * across chunk worker threads. Every native failure returns {@code null} / {@code -1} so callers
 * can fall back to standard Java {@code NbtIo} without crashing.</p>
 */
public final class NbtStreamNative {
    public static final int ABI_VERSION = 1;
    public static final String LIBRARY_PROPERTY = "canvas.stream.library";

    public static final int OK = 0;
    public static final int ERR_INVALID_ARG = -1;
    public static final int ERR_CORRUPT = -3;
    public static final int ERR_TOO_LARGE = -7;

    private static final Linker LINKER = Linker.nativeLinker();
    private static final Arena LIBRARY_ARENA = Arena.ofShared();
    private static final boolean AVAILABLE;
    private static final String STATUS;
    private static final MethodHandle DECODE;
    private static final MethodHandle ENCODE;

    static {
        boolean ok = false;
        String status = "not loaded";
        MethodHandle decode = null;
        MethodHandle encode = null;
        try {
            Path path = resolveLibrary();
            if (path == null) {
                status = "no bundled library for " + platform();
            } else {
                SymbolLookup lookup = SymbolLookup.libraryLookup(path, LIBRARY_ARENA);
                Optional<MemorySegment> abiSym = lookup.find("cs_nbt_abi_version");
                if (abiSym.isEmpty()) {
                    status = "library has no NBT ABI";
                } else {
                    MethodHandle abi = LINKER.downcallHandle(abiSym.get(), FunctionDescriptor.of(ValueLayout.JAVA_INT));
                    int version = (int) abi.invokeExact();
                    if (version != ABI_VERSION) {
                        status = "ABI mismatch: library=" + version + ", expected=" + ABI_VERSION;
                    } else {
                        decode = LINKER.downcallHandle(
                            lookup.find("cs_nbt_decode").orElseThrow(),
                            FunctionDescriptor.of(
                                ValueLayout.JAVA_INT,
                                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                                ValueLayout.JAVA_INT,
                                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                                ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS
                            )
                        );
                        encode = LINKER.downcallHandle(
                            lookup.find("cs_nbt_encode").orElseThrow(),
                            FunctionDescriptor.of(
                                ValueLayout.JAVA_INT,
                                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                                ValueLayout.ADDRESS
                            )
                        );
                        ok = true;
                        status = "enabled (" + path.getFileName() + ", abi=" + version + ")";
                    }
                }
            }
        } catch (Throwable t) {
            status = "load failed: " + t.getClass().getSimpleName() + ": " + t.getMessage();
            ok = false;
        }
        AVAILABLE = ok;
        STATUS = status;
        DECODE = decode;
        ENCODE = encode;
    }

    private NbtStreamNative() {
    }

    public static boolean isAvailable() {
        return AVAILABLE;
    }

    public static String status() {
        return STATUS;
    }

    /**
     * Validates a raw NBT wire compound and returns its tag count, or {@code -1} if unavailable or invalid.
     */
    public static int validate(final byte[] wire) {
        if (!AVAILABLE || wire == null || wire.length < 3) {
            return -1;
        }
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment wireSeg = arena.allocateFrom(ValueLayout.JAVA_BYTE, wire);
            MemorySegment slabLen = arena.allocate(ValueLayout.JAVA_LONG);
            MemorySegment rootType = arena.allocate(ValueLayout.JAVA_INT);
            MemorySegment tagCount = arena.allocate(ValueLayout.JAVA_INT);
            int rc = (int) DECODE.invokeExact(
                wireSeg, (long) wire.length, 0,
                MemorySegment.NULL, 0L, slabLen, rootType, tagCount
            );
            if (rc == ERR_TOO_LARGE || rc == OK) {
                return tagCount.get(ValueLayout.JAVA_INT, 0L);
            }
            return -1;
        } catch (Throwable t) {
            return -1;
        }
    }

    /**
     * Decodes a raw NBT wire compound into a CNBT flat slab, or returns {@code null} on error/unavailable.
     */
    public static byte[] decode(final byte[] wire, final int flags) {
        if (!AVAILABLE || wire == null || wire.length < 3) {
            return null;
        }
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment wireSeg = arena.allocateFrom(ValueLayout.JAVA_BYTE, wire);
            MemorySegment slabLen = arena.allocate(ValueLayout.JAVA_LONG);
            MemorySegment rootType = arena.allocate(ValueLayout.JAVA_INT);
            MemorySegment tagCount = arena.allocate(ValueLayout.JAVA_INT);
            int rc = (int) DECODE.invokeExact(
                wireSeg, (long) wire.length, flags,
                MemorySegment.NULL, 0L, slabLen, rootType, tagCount
            );
            if (rc != ERR_TOO_LARGE && rc != OK) {
                return null;
            }
            long need = slabLen.get(ValueLayout.JAVA_LONG, 0L);
            if (need <= 0L || need > Integer.MAX_VALUE) {
                return null;
            }
            MemorySegment slabSeg = arena.allocate(need);
            rc = (int) DECODE.invokeExact(
                wireSeg, (long) wire.length, flags,
                slabSeg, need, slabLen, rootType, tagCount
            );
            return rc == OK ? slabSeg.toArray(ValueLayout.JAVA_BYTE) : null;
        } catch (Throwable t) {
            return null;
        }
    }

    /**
     * Encodes a CNBT flat slab back into raw NBT wire bytes, or returns {@code null} on error/unavailable.
     */
    public static byte[] encode(final byte[] slab) {
        if (!AVAILABLE || slab == null || slab.length < 32) {
            return null;
        }
        try (Arena arena = Arena.ofConfined()) {
            MemorySegment slabSeg = arena.allocateFrom(ValueLayout.JAVA_BYTE, slab);
            MemorySegment wireLen = arena.allocate(ValueLayout.JAVA_LONG);
            int rc = (int) ENCODE.invokeExact(
                slabSeg, (long) slab.length,
                MemorySegment.NULL, 0L, wireLen
            );
            if (rc != ERR_TOO_LARGE && rc != OK) {
                return null;
            }
            long need = wireLen.get(ValueLayout.JAVA_LONG, 0L);
            if (need <= 0L || need > Integer.MAX_VALUE) {
                return null;
            }
            MemorySegment wireSeg = arena.allocate(need);
            rc = (int) ENCODE.invokeExact(
                slabSeg, (long) slab.length,
                wireSeg, need, wireLen
            );
            return rc == OK ? wireSeg.toArray(ValueLayout.JAVA_BYTE) : null;
        } catch (Throwable t) {
            return null;
        }
    }

    private static Path resolveLibrary() throws Exception {
        String override = System.getProperty(LIBRARY_PROPERTY);
        if (override != null && !override.isBlank()) {
            Path p = Path.of(override.trim());
            return Files.isRegularFile(p) ? p.toAbsolutePath() : null;
        }
        String resource = "/native/" + platform() + "/" + libraryName(platform());
        try (InputStream in = NbtStreamNative.class.getResourceAsStream(resource)) {
            if (in == null) {
                return null;
            }
            byte[] bytes = in.readAllBytes();
            String digest = HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest(bytes)).substring(0, 16);
            Path dir = Path.of(System.getProperty("java.io.tmpdir"), "canvas-stream-native");
            Files.createDirectories(dir);
            Path target = dir.resolve(digest + "-" + libraryName(platform()));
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
        String osPart = os.contains("win") ? "windows" : (os.contains("mac") || os.contains("darwin")) ? "macos" : "linux";
        String archPart = (arch.contains("aarch64") || arch.contains("arm64")) ? "arm64" : "x64";
        return osPart + "-" + archPart;
    }

    private static String libraryName(final String platform) {
        if (platform.startsWith("windows")) return "canvas_stream.dll";
        if (platform.startsWith("macos")) return "libcanvas_stream.dylib";
        return "libcanvas_stream.so";
    }
}
