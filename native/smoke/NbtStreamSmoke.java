import java.io.ByteArrayOutputStream;
import java.io.DataOutputStream;
import java.lang.foreign.Arena;
import java.lang.foreign.FunctionDescriptor;
import java.lang.foreign.Linker;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.SymbolLookup;
import java.lang.foreign.ValueLayout;
import java.lang.invoke.MethodHandle;
import java.nio.file.Path;
import java.util.Arrays;

/** Smoke test for the Rust-native NBT slab codec (`cs_nbt_*`). */
public final class NbtStreamSmoke {
    private static final int CS_OK = 0;
    private static final int CS_ERR_CORRUPT = -3;
    private static final int CS_ERR_TOO_LARGE = -7;

    public static void main(String[] args) throws Throwable {
        String libPath = System.getProperty("canvas.stream.library");
        if (libPath == null || libPath.isBlank()) {
            throw new IllegalArgumentException("Set -Dcanvas.stream.library=/path/to/libcanvas_stream.so");
        }
        Linker linker = Linker.nativeLinker();
        try (Arena arena = Arena.ofConfined()) {
            SymbolLookup lookup = SymbolLookup.libraryLookup(Path.of(libPath), arena);
            MethodHandle abi = linker.downcallHandle(
                lookup.find("cs_nbt_abi_version").orElseThrow(),
                FunctionDescriptor.of(ValueLayout.JAVA_INT)
            );
            int ver = (int) abi.invokeExact();
            if (ver != 1) throw new AssertionError("expected cs_nbt_abi_version=1, got " + ver);

            MethodHandle decode = linker.downcallHandle(
                lookup.find("cs_nbt_decode").orElseThrow(),
                FunctionDescriptor.of(
                    ValueLayout.JAVA_INT,
                    ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                    ValueLayout.JAVA_INT,
                    ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                    ValueLayout.ADDRESS, ValueLayout.ADDRESS, ValueLayout.ADDRESS
                )
            );
            MethodHandle encode = linker.downcallHandle(
                lookup.find("cs_nbt_encode").orElseThrow(),
                FunctionDescriptor.of(
                    ValueLayout.JAVA_INT,
                    ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                    ValueLayout.ADDRESS, ValueLayout.JAVA_LONG,
                    ValueLayout.ADDRESS
                )
            );

            // Build a sample unnamed root compound covering int, long[], byte[], string, list.
            ByteArrayOutputStream baos = new ByteArrayOutputStream();
            DataOutputStream out = new DataOutputStream(baos);
            out.writeByte(10); // TAG_COMPOUND
            out.writeUTF("");
            out.writeByte(3); out.writeUTF("DataVersion"); out.writeInt(4790);
            out.writeByte(8); out.writeUTF("Status"); out.writeUTF("minecraft:full");
            out.writeByte(7); out.writeUTF("BlockLight"); out.writeInt(4); out.write(new byte[]{1, 2, 3, 4});
            out.writeByte(12); out.writeUTF("data"); out.writeInt(2); out.writeLong(0x1122334455667788L); out.writeLong(-1L);
            out.writeByte(9); out.writeUTF("palette"); out.writeByte(8); out.writeInt(2);
            out.writeUTF("minecraft:air"); out.writeUTF("minecraft:stone");
            out.writeByte(0); // TAG_END
            byte[] wire = baos.toByteArray();

            MemorySegment wireSeg = arena.allocateFrom(ValueLayout.JAVA_BYTE, wire);
            MemorySegment slabLen = arena.allocate(ValueLayout.JAVA_LONG);
            MemorySegment rootType = arena.allocate(ValueLayout.JAVA_INT);
            MemorySegment tagCount = arena.allocate(ValueLayout.JAVA_INT);

            // Probe size
            int rc = (int) decode.invokeExact(wireSeg, (long) wire.length, 0, MemorySegment.NULL, 0L, slabLen, rootType, tagCount);
            if (rc != CS_ERR_TOO_LARGE) throw new AssertionError("probe rc=" + rc);
            long need = slabLen.get(ValueLayout.JAVA_LONG, 0L);
            int tags = tagCount.get(ValueLayout.JAVA_INT, 0L);
            if (tags != 8) throw new AssertionError("expected 8 tags, got " + tags);
            if (rootType.get(ValueLayout.JAVA_INT, 0L) != 10) throw new AssertionError("expected root=10");

            // Decode into slab
            MemorySegment slab = arena.allocate(need);
            rc = (int) decode.invokeExact(wireSeg, (long) wire.length, 0, slab, need, slabLen, rootType, tagCount);
            if (rc != CS_OK) throw new AssertionError("decode rc=" + rc);

            // Encode back to wire
            MemorySegment outWireLen = arena.allocate(ValueLayout.JAVA_LONG);
            MemorySegment outWire = arena.allocate(wire.length);
            rc = (int) encode.invokeExact(slab, need, outWire, (long) wire.length, outWireLen);
            if (rc != CS_OK) throw new AssertionError("encode rc=" + rc);
            byte[] roundTrip = outWire.toArray(ValueLayout.JAVA_BYTE);
            if (!Arrays.equals(wire, roundTrip)) throw new AssertionError("round-trip mismatch");

            // Truncated wire must be rejected
            rc = (int) decode.invokeExact(wireSeg, (long) (wire.length - 1), 0, slab, need, slabLen, rootType, tagCount);
            if (rc != CS_ERR_CORRUPT) throw new AssertionError("truncated expected CORRUPT, got " + rc);

            // Malformed modified UTF-8 string value (lone continuation byte 0x80) must be rejected
            byte[] badUtf = new byte[]{10, 0, 0, 8, 0, 1, 'k', 0, 1, (byte) 0x80, 0};
            MemorySegment badSeg = arena.allocateFrom(ValueLayout.JAVA_BYTE, badUtf);
            rc = (int) decode.invokeExact(badSeg, (long) badUtf.length, 0, MemorySegment.NULL, 0L, slabLen, rootType, tagCount);
            if (rc != CS_ERR_CORRUPT) throw new AssertionError("bad mutf8 value expected CORRUPT, got " + rc);

            // Exercise the Java bridge public API (validate, decode, encode)
            int bridgeTags = io.canvasmc.canvas.stream.NbtStreamNative.validate(wire);
            if (bridgeTags != tags) throw new AssertionError("bridge validate tags=" + bridgeTags + " expected=" + tags);
            byte[] bridgeSlab = io.canvasmc.canvas.stream.NbtStreamNative.decode(wire, 0);
            if (bridgeSlab == null || bridgeSlab.length != need) throw new AssertionError("bridge decode failed");
            byte[] bridgeWire = io.canvasmc.canvas.stream.NbtStreamNative.encode(bridgeSlab);
            if (bridgeWire == null || !Arrays.equals(wire, bridgeWire)) throw new AssertionError("bridge encode mismatch");
            if (io.canvasmc.canvas.stream.NbtStreamNative.validate(badUtf) != -1) {
                throw new AssertionError("bridge validate accepted bad mutf8");
            }

            System.out.println("NbtStreamSmoke OK (wire=" + wire.length + " bytes, slab=" + need + " bytes, tags=" + tags + ")");
        }
    }
}
