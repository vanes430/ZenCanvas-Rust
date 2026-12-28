package io.canvasmc.canvas.stream;

import java.lang.foreign.Arena;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.SymbolLookup;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;
import java.util.Optional;

/**
 * Safe Panama FFM bridge to the Rust-native NBT flat-slab codec ({@code cs_nbt_*}).
 *
 * <p>Every call allocates its segments (input copy, out-params, result) in a fresh confined
 * arena and copies the result back to a Java array, so this is a convenience bridge rather
 * than a zero-allocation hot path (the native codec itself does not allocate). Every native
 * failure returns {@code null} / {@code -1} so callers can fall back to standard Java
 * {@code NbtIo} without crashing.</p>
 */
public final class NbtStreamNative {
    public static final int ABI_VERSION = 1;
    public static final String LIBRARY_PROPERTY = "canvas.stream.library";

    public static final int OK = 0;
    public static final int ERR_INVALID_ARG = -1;
    public static final int ERR_CORRUPT = -3;
    public static final int ERR_TOO_LARGE = -7;

    private static final Linker LINKER = Linker.nativeLinker();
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
            NativeStreamLibrary.Loaded loaded = NativeStreamLibrary.get();
            if (!loaded.isLoaded()) {
                status = loaded.error();
            } else {
                SymbolLookup lookup = loaded.lookup();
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
                            NativeStreamLibrary.find(lookup, "cs_nbt_decode"),
                            FunctionDescriptor.of(
                                ValueLayout.JAVA_INT,
                                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                                ValueLayout.JAVA_INT,
                                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                                ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS
                            )
                        );
                        encode = LINKER.downcallHandle(
                            NativeStreamLibrary.find(lookup, "cs_nbt_encode"),
                            FunctionDescriptor.of(
                                ValueLayout.JAVA_INT,
                                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                                ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                                ValueLayout.ADDRESS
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
}
