import io.canvasmc.canvas.stream.DivineWorldgenNative;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.util.Random;

/**
 * Parity smoke test for DivineMC-inspired Rust worldgen math exports.
 */
public final class DivineWorldgenSmoke {

    private static long lcgNext(long seed, long salt) {
        long s = seed * (seed * 6364136223846793005L + 1442695040888963407L);
        return s + salt;
    }

    private static double fiddle(long r) {
        return (((double) ((r >> 24) & 1023L) / 1024.0) - 0.5) * 0.9;
    }

    private static int refBiomeAccess(long seed, int x, int y, int z) {
        int vx = x - 2, vy = y - 2, vz = z - 2;
        int qx = vx >> 2, qy = vy >> 2, qz = vz >> 2;
        double fx = (vx & 3) / 4.0, fy = (vy & 3) / 4.0, fz = (vz & 3) / 4.0;
        int bestIdx = 0;
        double bestDist = Double.MAX_VALUE;
        for (int i = 0; i < 8; i++) {
            boolean bx = (i & 4) != 0, by = (i & 2) != 0, bz = (i & 1) != 0;
            long sx = bx ? qx + 1 : qx, sy = by ? qy + 1 : qy, sz = bz ? qz + 1 : qz;
            double dx = bx ? fx - 1.0 : fx, dy = by ? fy - 1.0 : fy, dz = bz ? fz - 1.0 : fz;
            long r = lcgNext(seed, sx);
            r = lcgNext(r, sy); r = lcgNext(r, sz);
            r = lcgNext(r, sx); r = lcgNext(r, sy); r = lcgNext(r, sz);
            double f0 = fiddle(r); r = lcgNext(r, seed);
            double f1 = fiddle(r); r = lcgNext(r, seed);
            double f2 = fiddle(r);
            double ex = dx + f0, ey = dy + f1, ez = dz + f2;
            double d = ez * ez + ey * ey + ex * ex;
            if (d < bestDist) { bestDist = d; bestIdx = i; }
        }
        return bestIdx;
    }

    private static void writeLeaf(ByteBuffer buf, int slot, int biomeId, short[] maxs, short[] mins) {
        int off = slot * 32;
        buf.putInt(off, biomeId & 0x3FFFFFFF);
        for (int i = 0; i < 7; i++) {
            buf.putShort(off + 4 + i * 2, maxs[i]);
            buf.putShort(off + 18 + i * 2, mins[i]);
        }
    }

    private static void writeBranch(ByteBuffer buf, int slot, short[] maxs, short[] mins, int[] children) {
        int off = slot * 32;
        buf.putInt(off, 0x80000000);
        for (int i = 0; i < 7; i++) {
            buf.putShort(off + 4 + i * 2, maxs[i]);
            buf.putShort(off + 18 + i * 2, mins[i]);
        }
        int coff = (slot + 1) * 32;
        buf.putInt(coff, 0xC0000000);
        for (int i = 0; i < 7; i++) {
            buf.putInt(coff + 4 + i * 4, children[i]);
        }
    }

    public static void main(String[] args) {
        if (!DivineWorldgenNative.isAvailable()) {
            throw new AssertionError("DivineWorldgenNative unavailable");
        }
        Random rng = new Random(42L);
        int n = 128;
        int[] xs = new int[n], ys = new int[n], zs = new int[n], out = new int[n];
        long seed = 0x1234_5678_9ABC_DEF0L;
        for (int i = 0; i < n; i++) {
            xs[i] = rng.nextInt(4096) - 2048;
            ys[i] = rng.nextInt(384) - 64;
            zs[i] = rng.nextInt(4096) - 2048;
            int expected = refBiomeAccess(seed, xs[i], ys[i], zs[i]);
            int actual = DivineWorldgenNative.biomeAccessSample(seed, xs[i], ys[i], zs[i]);
            if (actual != expected) {
                throw new AssertionError("biomeAccessSample mismatch at " + i + ": expected " + expected + " got " + actual);
            }
        }
        if (DivineWorldgenNative.biomeAccessBatch(seed, xs, ys, zs, out) != 0) {
            throw new AssertionError("biomeAccessBatch rc != 0");
        }
        for (int i = 0; i < n; i++) {
            int expected = refBiomeAccess(seed, xs[i], ys[i], zs[i]);
            if (out[i] != expected) {
                throw new AssertionError("biomeAccessBatch mismatch at " + i);
            }
        }

        // Aquifer test: 4x4x4 grid covering gx in [0..3], gy in [0..3], gz in [0..3]
        short[] packed = new short[64];
        for (int i = 0; i < 64; i++) {
            packed[i] = (short) ((rng.nextInt(10) << 8) | (rng.nextInt(9) << 4) | rng.nextInt(10));
        }
        int[] res = new int[4];
        int arc = DivineWorldgenNative.aquiferRefreshDist(packed, res, 0, 0, 0, 4, 4, 24, 20, 24);
        if (arc != 0) {
            throw new AssertionError("aquiferRefreshDist rc != 0: " + arc);
        }
        for (int i = 0; i < 3; i++) {
            if (Integer.compareUnsigned(res[i], res[i + 1]) > 0) {
                throw new AssertionError("aquiferRefreshDist not sorted: " + res[i] + " > " + res[i + 1]);
            }
        }

        // Biome RTree test: slot 1 = root branch (children: leaf 3, leaf 4)
        ByteBuffer buf = ByteBuffer.allocate(5 * 32).order(ByteOrder.LITTLE_ENDIAN);
        short[] rMax = {100, 100, 100, 100, 100, 100, 100};
        short[] rMin = {-100, -100, -100, -100, -100, -100, -100};
        writeBranch(buf, 1, rMax, rMin, new int[]{3, 4, 0, 0, 0, 0, 0});
        writeLeaf(buf, 3, 7, new short[]{-10, 0, 0, 0, 0, 0, 0}, new short[]{-100, 0, 0, 0, 0, 0, 0});
        writeLeaf(buf, 4, 42, new short[]{100, 0, 0, 0, 0, 0, 0}, new short[]{10, 0, 0, 0, 0, 0, 0});
        int b1 = DivineWorldgenNative.biomeSearchTreeCalcArgs(buf.array(), 5, 8, (short) -50, (short) 0, (short) 0, (short) 0, (short) 0, (short) 0, (short) 0);
        int b2 = DivineWorldgenNative.biomeSearchTreeCalcArgs(buf.array(), 5, 8, (short) 50, (short) 0, (short) 0, (short) 0, (short) 0, (short) 0, (short) 0);
        if (b1 != 7 || b2 != 42) {
            throw new AssertionError("biomeSearchTreeCalcArgs mismatch: b1=" + b1 + " b2=" + b2);
        }

        System.out.println("PASS DivineWorldgenSmoke (biome_access=" + n + ", batch=" + n + ", aquifer=ok, rtree=ok)");
    }
}
