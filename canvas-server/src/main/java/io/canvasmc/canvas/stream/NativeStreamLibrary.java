package io.canvasmc.canvas.stream;

import java.io.InputStream;
import java.lang.foreign.Arena;
import java.lang.foreign.MemorySegment;
import java.lang.foreign.SymbolLookup;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.security.MessageDigest;
import java.util.HexFormat;
import java.util.Locale;
import java.util.Optional;

/**
 * Shared process-lifetime loader for {@code libcanvas_stream} using {@link Arena#global()}.
 * Avoids duplicating library extraction and creating separate {@link Arena#ofShared()} instances
 * across the four Panama FFM bridges.
 */
public final class NativeStreamLibrary {
    static final String LIBRARY_PROPERTY = "canvas.stream.library";

    record Loaded(Path path, SymbolLookup lookup, String source, String sha256, long sizeBytes, String error) {
        boolean isLoaded() {
            return lookup != null;
        }
    }

    private static volatile Loaded cached;

    private NativeStreamLibrary() {
    }

    public static void logStartupDiagnostics(final org.slf4j.Logger logger, final String requestedCompression) {
        Loaded loaded = get();
        applyRegionTuningFromConfig();
        logger.info("================ [ZenCanvas-Rust Native Layer] ================");
        logger.info("  Platform       : {} (Java {}, Panama FFM Arena.global)", platform(), Runtime.version());
        if (loaded.isLoaded()) {
            logger.info("  Library        : {} ({} bytes, sha256={}...)", loaded.path(), loaded.sizeBytes(), loaded.sha256());
            logger.info("  Library Source : {}", loaded.source());
        } else {
            logger.error("  Library        : FAILED TO LOAD ({})", loaded.error());
        }
        logger.info("  Region Storage : {} (JVM format-blind; Rust owns .b_linear + .swp + Zstd; ignored server.properties={})",
            RegionStreamNative.status(), requestedCompression);
        logger.info("  Region Tuning  : {}", regionTuningSummary());
        logger.info("  Noise / Slice  : {} (verify={})", NoiseNative.statusDescription(), NoiseNative.VERIFY);
        logger.info("  CNBT Codec     : {}", NbtStreamNative.status());
        logger.info("  Divine Worldgen: {}", DivineWorldgenNative.isAvailable() ? "enabled (abi loaded)" : "unavailable");
        logger.info("===============================================================");
    }

    /**
     * Active region tuning as seen by this process (same env vars/defaults/clamps the native
     * library applies for Zstd level/window, bucket cache cap, and journal auto-flush).
     */
    // Effective tuning after config apply (env snapshot cannot observe libc setenv calls).
    private static volatile String appliedTuningSummary;

    static String regionTuningSummary() {
        String applied = appliedTuningSummary;
        if (applied != null) {
            return applied;
        }
        return "zstdLevel=" + clampedEnv("CANVAS_REGION_ZSTD_LEVEL", -1, -5, 9)
            + " zstdWindowLog=" + clampedEnv("CANVAS_REGION_ZSTD_WINDOW_LOG", 17, 15, 20)
            + " cacheBytes=" + clampedEnv("CANVAS_REGION_CACHE_BYTES", 1_048_576, 0, 16_777_216)
            + " swpFlushBytes=" + clampedEnv("CANVAS_REGION_SWP_FLUSH_BYTES", 4_194_304, 0, 268_435_456);
    }

    /**
     * Apply `native-stream` tuning from canvas-server.yml to the process environment
     * (env vars already set by the operator win). Must run before the first region open;
     * called at the top of startup diagnostics, which precedes region storage use.
     */
    static void applyRegionTuningFromConfig() {
        if (appliedTuningSummary != null) {
            return;
        }
        try {
            io.canvasmc.canvas.GlobalConfiguration config = io.canvasmc.canvas.GlobalConfiguration.getInstance();
            if (config == null || config.nativeStream == null) {
                return;
            }
            io.canvasmc.canvas.GlobalConfiguration.NativeStream tuning = config.nativeStream;
            long level = effective("CANVAS_REGION_ZSTD_LEVEL", tuning.zstdLevel, -5, 9);
            long windowLog = effective("CANVAS_REGION_ZSTD_WINDOW_LOG", tuning.zstdWindowLog, 15, 20);
            long cacheBytes = effective("CANVAS_REGION_CACHE_BYTES", tuning.cacheBytes, 0, 16_777_216);
            long swpFlushBytes = effective("CANVAS_REGION_SWP_FLUSH_BYTES", tuning.swpFlushBytes, 0, 268_435_456);
            appliedTuningSummary = "zstdLevel=" + level + " zstdWindowLog=" + windowLog
                + " cacheBytes=" + cacheBytes + " swpFlushBytes=" + swpFlushBytes;
            setenvIfAbsent("CANVAS_REGION_ZSTD_LEVEL", level);
            setenvIfAbsent("CANVAS_REGION_ZSTD_WINDOW_LOG", windowLog);
            setenvIfAbsent("CANVAS_REGION_CACHE_BYTES", cacheBytes);
            setenvIfAbsent("CANVAS_REGION_SWP_FLUSH_BYTES", swpFlushBytes);
        } catch (Throwable ignored) {
            // Diagnostics are best-effort; native defaults/env still apply.
        }
    }

    private static long effective(final String name, final long configValue, final long min, final long max) {
        long value = clampedEnv(name, configValue, min, max);
        return value;
    }

    private static void setenvIfAbsent(final String name, final long value) {
        if (System.getenv(name) != null) {
            return;
        }
        try {
            var linker = java.lang.foreign.Linker.nativeLinker();
            var symbol = linker.defaultLookup().find("setenv").orElse(null);
            if (symbol == null) {
                return;
            }
            var handle = linker.downcallHandle(symbol, java.lang.foreign.FunctionDescriptor.of(
                java.lang.foreign.ValueLayout.JAVA_INT,
                java.lang.foreign.ValueLayout.ADDRESS,
                java.lang.foreign.ValueLayout.ADDRESS,
                java.lang.foreign.ValueLayout.JAVA_INT));
            try (var arena = java.lang.foreign.Arena.ofConfined()) {
                handle.invokeExact(arena.allocateFrom(name), arena.allocateFrom(Long.toString(value)), 1);
            }
        } catch (Throwable ignored) {
        }
    }

    private static long clampedEnv(final String name, final long fallback, final long min, final long max) {
        long value = fallback;
        String raw = System.getenv(name);
        if (raw != null) {
            try {
                value = Long.parseLong(raw.trim());
            } catch (NumberFormatException ignored) {
                value = fallback;
            }
        }
        return Math.max(min, Math.min(max, value));
    }

    static Loaded get() {
        Loaded existing = cached;
        if (existing != null) {
            return existing;
        }
        synchronized (NativeStreamLibrary.class) {
            if (cached != null) {
                return cached;
            }
            cached = loadOnce();
            return cached;
        }
    }

    static MemorySegment find(final SymbolLookup lookup, final String name) {
        Optional<MemorySegment> symbol = lookup.find(name);
        if (symbol.isEmpty()) {
            throw new LinkageError("missing native symbol " + name);
        }
        return symbol.get();
    }

    private static Loaded loadOnce() {
        if (platform().startsWith("windows")) {
            return new Loaded(null, null, "unsupported", "", 0L, "unsupported OS: windows (Unix-only native layer: Linux/macOS)");
        }
        try {
            String override = System.getProperty(LIBRARY_PROPERTY, "").trim();
            String source = override.isEmpty() ? "bundled (/native/" + platform() + "/" + libraryName(platform()) + ")" : "override (-D" + LIBRARY_PROPERTY + ")";
            Path path = resolveLibrary();
            if (path == null) {
                return new Loaded(null, null, source, "", 0L, "no bundled library for " + platform());
            }
            byte[] bytes = Files.readAllBytes(path);
            String sha256 = HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest(bytes)).substring(0, 16);
            // Global arena is the Panama FFM standard for process-lifetime shared libraries.
            SymbolLookup lookup = SymbolLookup.libraryLookup(path, Arena.global());
            return new Loaded(path, lookup, source, sha256, bytes.length, null);
        } catch (Throwable t) {
            return new Loaded(null, null, "unknown", "", 0L, "load failed: " + t.getClass().getSimpleName() + ": " + t.getMessage());
        }
    }

    private static Path resolveLibrary() throws Exception {
        String override = System.getProperty(LIBRARY_PROPERTY, "").trim();
        if (!override.isEmpty()) {
            Path path = Path.of(override).toAbsolutePath();
            if (!Files.isRegularFile(path)) {
                throw new IllegalArgumentException("library not found: " + path);
            }
            return path;
        }
        String platform = platform();
        String resource = "/native/" + platform + "/" + libraryName(platform);
        try (InputStream in = NativeStreamLibrary.class.getResourceAsStream(resource)) {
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

    static String platform() {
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

    private static String libraryName(final String platform) {
        // Unix-only native layer (see loadOnce); no Windows library is ever produced.
        if (platform.startsWith("macos")) {
            return "libcanvas_stream.dylib";
        }
        return "libcanvas_stream.so";
    }
}
