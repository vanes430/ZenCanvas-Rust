import io.canvasmc.canvas.stream.RegionStreamNative;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.Random;

/** CI smoke test for the native Rust B_LINEAR region engine. */
public final class RegionStreamSmoke {
    public static void main(String[] args) throws Exception {
        if (!RegionStreamNative.isEnabled()) {
            throw new AssertionError("native region streaming not available: " + RegionStreamNative.status());
        }
        Path dir = Files.createTempDirectory("canvas-region-smoke");
        Path path = dir.resolve("r.0.0.b_linear");
        byte[] payload = new byte[50_000];
        new Random(7).nextBytes(payload);
        byte[] record = new byte[5 + payload.length];
        record[0] = 0; record[1] = 0; record[2] = (byte) ((payload.length + 1) >> 8); record[3] = (byte) (payload.length + 1);
        record[4] = 2; // deflate id; smoke treats payload as opaque bytes
        System.arraycopy(payload, 0, record, 5, payload.length);

        long handle = RegionStreamNative.open(path, dir, true, 2);
        try {
            RegionStreamNative.write(handle, 3, -4, record);
            if (!RegionStreamNative.hasChunk(handle, 3, -4)) throw new AssertionError("hasChunk false");
            if (!RegionStreamNative.chunkExists(handle, 3, -4)) throw new AssertionError("chunkExists false");
            RegionStreamNative.ChunkData got = RegionStreamNative.read(handle, 3, -4);
            if (got == null) throw new AssertionError("read null");
            if (got.versionId() != 2 || got.external()) throw new AssertionError("bad version/external");
            if (!Arrays.equals(got.payload(), payload)) throw new AssertionError("payload mismatch");
            RegionStreamNative.flush(handle);

            // large payload stored inline in the B_LINEAR bucket (no .mcc sidecar)
            byte[] big = new byte[1_100_000];
            new Random(9).nextBytes(big);
            byte[] bigRecord = new byte[5 + big.length];
            int sl = big.length + 1;
            bigRecord[0] = (byte) (sl >> 24); bigRecord[1] = (byte) (sl >> 16); bigRecord[2] = (byte) (sl >> 8); bigRecord[3] = (byte) sl;
            bigRecord[4] = 4;
            System.arraycopy(big, 0, bigRecord, 5, big.length);
            RegionStreamNative.write(handle, 5, 6, bigRecord);
            RegionStreamNative.ChunkData bigGot = RegionStreamNative.read(handle, 5, 6);
            if (bigGot == null || bigGot.external() || bigGot.versionId() != 4 || !Arrays.equals(bigGot.payload(), big)) {
                throw new AssertionError("large linear read mismatch");
            }
            RegionStreamNative.clear(handle, 5, 6);
            RegionStreamNative.clear(handle, 3, -4);
            if (RegionStreamNative.hasChunk(handle, 3, -4)) throw new AssertionError("still present after clear");
        } finally {
            RegionStreamNative.close(handle);
        }
        // reopen and verify empty header survives
        long handle2 = RegionStreamNative.open(path, dir, false, 2);
        if (RegionStreamNative.hasChunk(handle2, 3, -4) || RegionStreamNative.hasChunk(handle2, 5, 6)) {
            throw new AssertionError("data present after reopen");
        }
        RegionStreamNative.close(handle2);

        // Crash-recovery regression test:
        // Save chunks A (0,0) and B (1,0) in bucket 0, flush (truncating .swp), update A in .swp,
        // simulate an unclean crash by snapshotting master + .swp, reopen and close WITHOUT reading
        // bucket 0, then reopen again and verify both updated A and untouched B survive.
        Path livePath = dir.resolve("r.1.0.b_linear");
        Path liveSwap = dir.resolve("r.1.0.b_linear.swp");
        Path crashPath = dir.resolve("r.2.0.b_linear");
        Path crashSwap = dir.resolve("r.2.0.b_linear.swp");
        byte[] chunkA1 = new byte[1024];
        byte[] chunkB = new byte[1024];
        byte[] chunkA2 = new byte[1536];
        new Random(11).nextBytes(chunkA1);
        new Random(12).nextBytes(chunkB);
        new Random(13).nextBytes(chunkA2);

        long hCrash = RegionStreamNative.open(livePath, dir, false, 2);
        try {
            RegionStreamNative.write(hCrash, 0, 0, wrapRecord(chunkA1, 2));
            RegionStreamNative.write(hCrash, 1, 0, wrapRecord(chunkB, 2));
            RegionStreamNative.flush(hCrash);
            if (Files.size(liveSwap) != 0L) {
                throw new AssertionError("swap journal not truncated after flush: " + Files.size(liveSwap));
            }
            RegionStreamNative.write(hCrash, 0, 0, wrapRecord(chunkA2, 2));
            Files.copy(livePath, crashPath);
            Files.copy(liveSwap, crashSwap);
        } finally {
            RegionStreamNative.close(hCrash);
        }

        // Reopen crashed files and immediately close without reading bucket 0
        long hRecovered = RegionStreamNative.open(crashPath, dir, false, 2);
        RegionStreamNative.close(hRecovered);

        // Reopen after recovery flush and verify both A' and B are intact
        long hVerify = RegionStreamNative.open(crashPath, dir, false, 2);
        try {
            RegionStreamNative.ChunkData gotA = RegionStreamNative.read(hVerify, 0, 0);
            RegionStreamNative.ChunkData gotB = RegionStreamNative.read(hVerify, 1, 0);
            if (gotA == null || !Arrays.equals(gotA.payload(), chunkA2)) {
                throw new AssertionError("updated chunk A lost during crash recovery");
            }
            if (gotB == null || !Arrays.equals(gotB.payload(), chunkB)) {
                throw new AssertionError("untouched chunk B lost during crash recovery");
            }
        } finally {
            RegionStreamNative.close(hVerify);
        }

        // Complete-journal recovery test with an unreadable/corrupt master bucket blob:
        // Write all 64 slots of bucket 0 into .swp, snapshot, corrupt the master bucket blob,
        // reopen, flush/close, and verify all 64 chunks survive recovery.
        Path fullLivePath = dir.resolve("r.3.0.b_linear");
        Path fullLiveSwap = dir.resolve("r.3.0.b_linear.swp");
        Path corruptPath = dir.resolve("r.4.0.b_linear");
        Path corruptSwap = dir.resolve("r.4.0.b_linear.swp");
        byte[][] all64 = new byte[64][];
        Random rng64 = new Random(99);
        long hFull = RegionStreamNative.open(fullLivePath, dir, false, 2);
        try {
            // Seed a valid master bucket first, then overwrite all 64 slots in the journal.
            byte[] seedChunk = new byte[512];
            rng64.nextBytes(seedChunk);
            RegionStreamNative.write(hFull, 0, 0, wrapRecord(seedChunk, 2));
            RegionStreamNative.flush(hFull);
            for (int idx = 0; idx < 64; idx++) {
                all64[idx] = new byte[256 + idx];
                rng64.nextBytes(all64[idx]);
                RegionStreamNative.write(hFull, idx & 31, idx >> 5, wrapRecord(all64[idx], 2));
            }
            byte[] masterBytes = Files.readAllBytes(fullLivePath);
            // Corrupt compressed payload bytes after the 512-byte BLIN header.
            for (int off = 512; off < masterBytes.length; off++) {
                masterBytes[off] = (byte) 0xFF;
            }
            Files.write(corruptPath, masterBytes);
            Files.copy(fullLiveSwap, corruptSwap);
        } finally {
            RegionStreamNative.close(hFull);
        }

        long hRecoverFull = RegionStreamNative.open(corruptPath, dir, false, 2);
        RegionStreamNative.close(hRecoverFull);

        long hVerifyFull = RegionStreamNative.open(corruptPath, dir, false, 2);
        try {
            for (int idx = 0; idx < 64; idx++) {
                RegionStreamNative.ChunkData got = RegionStreamNative.read(hVerifyFull, idx & 31, idx >> 5);
                if (got == null || !Arrays.equals(got.payload(), all64[idx])) {
                    throw new AssertionError("complete-journal recovery failed at slot " + idx);
                }
            }
        } finally {
            RegionStreamNative.close(hVerifyFull);
        }

        // Corrupt bucket data must surface as an error, never as "chunk missing" (which would let
        // Java silently regenerate and overwrite the chunk).
        Path corruptReadPath = dir.resolve("r.5.0.b_linear");
        byte[] corruptPayload = new byte[1024];
        new Random(17).nextBytes(corruptPayload);
        long hCorruptRead = RegionStreamNative.open(corruptReadPath, dir, false, 2);
        try {
            RegionStreamNative.write(hCorruptRead, 0, 0, wrapRecord(corruptPayload, 2));
            RegionStreamNative.flush(hCorruptRead);
        } finally {
            RegionStreamNative.close(hCorruptRead);
        }
        byte[] corruptReadBytes = Files.readAllBytes(corruptReadPath);
        for (int off = 512; off < corruptReadBytes.length; off++) {
            corruptReadBytes[off] = (byte) 0xFF;
        }
        Files.write(corruptReadPath, corruptReadBytes);
        long hCorruptRead2 = RegionStreamNative.open(corruptReadPath, dir, false, 2);
        try {
            boolean threw = false;
            try {
                RegionStreamNative.ChunkData got = RegionStreamNative.read(hCorruptRead2, 0, 0);
                if (got != null) {
                    throw new AssertionError("corrupt bucket unexpectedly returned data");
                }
            } catch (java.io.IOException expected) {
                threw = true;
            }
            if (!threw) {
                throw new AssertionError("corrupt bucket was silently treated as a missing chunk");
            }
        } finally {
            RegionStreamNative.close(hCorruptRead2);
        }

        // A bucket whose uncompressed size exceeds the 256 MiB read cap must be rejected at flush,
        // not committed and then rejected on read after the swap journal is truncated. Note the
        // native layer auto-flushes once the .swp journal passes ~4 MiB during the writes below,
        // so early (still in-cap) bucket states may legitimately commit; the invariant checked
        // here is that explicit failed flushes afterwards do not grow the master further and do
        // not truncate the journal tail that carries the oversized bucket.
        Path oversizePath = dir.resolve("r.6.0.b_linear");
        Path oversizeSwap = dir.resolve("r.6.0.b_linear.swp");
        byte[] validPayload = new byte[64 * 1024];
        new Random(23).nextBytes(validPayload);
        byte[] fourMiB = new byte[4 * 1024 * 1024];
        byte[] oversizeRecord = wrapRecord(fourMiB, 2);
        long hOversize = RegionStreamNative.open(oversizePath, dir, false, 2);
        long masterBefore = -1L;
        boolean flushRejected = false;
        try {
            RegionStreamNative.write(hOversize, 0, 0, wrapRecord(validPayload, 2)); // dirty bucket 0
            for (int idx = 0; idx < 64; idx++) {
                // index 64..127 -> bucket 1 (z=2..3), so it sorts after the valid dirty bucket 0
                RegionStreamNative.write(hOversize, idx & 31, 2 + (idx >> 5), oversizeRecord);
            }
            masterBefore = Files.size(oversizePath);
            for (int attempt = 0; attempt < 2; attempt++) {
                try {
                    RegionStreamNative.flush(hOversize);
                } catch (java.io.IOException expected) {
                    flushRejected = true;
                }
                if (!flushRejected) {
                    throw new AssertionError("flush accepted an oversized (>256 MiB) bucket");
                }
                if (Files.size(oversizePath) != masterBefore) {
                    throw new AssertionError("failed flush grew master from " + masterBefore
                        + " to " + Files.size(oversizePath) + " bytes");
                }
                if (!Files.exists(oversizeSwap) || Files.size(oversizeSwap) == 0L) {
                    throw new AssertionError("oversized flush failure truncated the swap journal");
                }
            }
        } finally {
            try {
                RegionStreamNative.close(hOversize);
            } catch (java.io.IOException expected) {
                // close retries the same flush and preserves the swap journal on failure
            }
            // Master may be >512 bytes here because auto-flush committed in-cap bucket states
            // during the writes; the failed close must not have grown it past the size captured
            // after the writes (masterBefore covers the two explicit attempts and close's retry
            // of the same rejected flush).
            if (masterBefore >= 0L && Files.exists(oversizePath) && Files.size(oversizePath) != masterBefore) {
                throw new AssertionError("failed close changed oversized master size from " + masterBefore
                    + " to " + Files.size(oversizePath) + " bytes");
            }
            Files.deleteIfExists(oversizePath);
            Files.deleteIfExists(oversizeSwap);
        }
        System.out.println("RegionStreamSmoke OK (b_linear=" + Files.size(path) + " bytes)");
    }

    private static byte[] wrapRecord(byte[] payload, int versionId) {
        byte[] rec = new byte[5 + payload.length];
        int sl = payload.length + 1;
        rec[0] = (byte) (sl >> 24);
        rec[1] = (byte) (sl >> 16);
        rec[2] = (byte) (sl >> 8);
        rec[3] = (byte) sl;
        rec[4] = (byte) versionId;
        System.arraycopy(payload, 0, rec, 5, payload.length);
        return rec;
    }
}
