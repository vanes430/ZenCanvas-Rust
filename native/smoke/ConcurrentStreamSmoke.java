import io.canvasmc.canvas.stream.RegionStreamNative;
import java.lang.ref.Cleaner;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.Random;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.atomic.AtomicLong;

/** Multi-threaded FFM smoke: concurrent region writes/reads plus Cleaner handle lifecycle. */
public final class ConcurrentStreamSmoke {
    public static void main(String[] args) throws Exception {
        if (!RegionStreamNative.isEnabled()) {
            throw new AssertionError("native region streaming not available: " + RegionStreamNative.status());
        }
        Path dir = Files.createTempDirectory("canvas-concurrent-smoke");
        Path path = dir.resolve("r.0.0.b_linear");
        long handle = RegionStreamNative.open(path, dir, true, 2);
        try {
            int threads = 8;
            int perThread = 16;
            ExecutorService pool = Executors.newFixedThreadPool(threads);
            try {
                Future<?>[] futures = new Future<?>[threads];
                for (int t = 0; t < threads; t++) {
                    final int thread = t;
                    futures[t] = pool.submit(() -> {
                        try {
                            for (int i = 0; i < perThread; i++) {
                                byte[] payload = pseudoRandom(512 + i * 37, 10_000L + thread * 100L + i);
                                RegionStreamNative.write(handle, thread, i, wrapRecord(payload, 2));
                                RegionStreamNative.ChunkData got = RegionStreamNative.read(handle, thread, i);
                                if (got == null || !Arrays.equals(got.payload(), payload)) {
                                    throw new AssertionError("concurrent read mismatch t=" + thread + " i=" + i);
                                }
                            }
                            return null;
                        } catch (Exception e) {
                            throw new RuntimeException(e);
                        }
                    });
                }
                for (Future<?> f : futures) {
                    f.get();
                }
            } finally {
                pool.shutdown();
            }
            RegionStreamNative.flush(handle);
            for (int t = 0; t < threads; t++) {
                for (int i = 0; i < perThread; i++) {
                    byte[] payload = pseudoRandom(512 + i * 37, 10_000L + t * 100L + i);
                    RegionStreamNative.ChunkData got = RegionStreamNative.read(handle, t, i);
                    if (got == null || !Arrays.equals(got.payload(), payload)) {
                        throw new AssertionError("post-flush mismatch t=" + t + " i=" + i);
                    }
                }
            }
        } finally {
            RegionStreamNative.close(handle);
        }

        // Cleaner lifecycle: clean() must close the handle exactly once (idempotent second clean).
        Path path2 = dir.resolve("r.1.0.b_linear");
        long h2 = RegionStreamNative.open(path2, dir, false, 2);
        AtomicLong ref = new AtomicLong(h2);
        Object owner = new Object();
        Cleaner.Cleanable cleanable = RegionStreamNative.registerCleaner(owner, ref);
        byte[] payload = pseudoRandom(256, 42L);
        RegionStreamNative.write(h2, 0, 0, wrapRecord(payload, 2));
        cleanable.clean();
        if (ref.get() != 0L) {
            throw new AssertionError("cleaner did not clear handle ref");
        }
        cleanable.clean(); // idempotent
        try {
            RegionStreamNative.read(h2, 0, 0);
            throw new AssertionError("read on cleaner-closed handle unexpectedly succeeded");
        } catch (java.io.IOException expected) {
            // stale handle rejected cleanly
        }
        System.out.println("ConcurrentStreamSmoke OK (threads=8, chunks/thread=16)");
    }

    private static byte[] pseudoRandom(int len, long seed) {
        byte[] out = new byte[len];
        new Random(seed).nextBytes(out);
        return out;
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
