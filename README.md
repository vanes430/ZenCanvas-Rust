# ZenCanvas-Rust

A fork of ZenCanvas (CanvasMC 26.1.2) whose **native stream layer is written in Rust** (built with
[Forge](https://github.com/0xtlt/forge)). The server JVM is format-blind: Rust owns region
storage, compression, the noise evaluator, and the CNBT codec.

## Project Info

- **Native Rust library** (`native/`, crate `canvas_stream`, cdylib `libcanvas_stream`):
  - **B_LINEAR** region backend (hardcoded; no Anvil/zlib fallback, `region-file-compression` ignored):
    512-byte `BLIN` v1 header, 16x64 buckets, Zstd (system `libzstd`), `.swp` crash journal, flush
    preflight for the 256 MiB bucket cap, compaction on close, ABI v2.
  - MC 26.1.2 noise and density-slice tape evaluator: bit-exact `f64` against Java (22,496 parity
    comparisons), zero-copy ImprovedNoise pointer math, plus DivineMC worldgen helpers.
  - CNBT flat-slab codec (`cs_nbt_*`) with safe Panama FFM bridge (`NbtStreamNative.java`).
- **Chunk-load optimizations**: single-pass block counting, palette remap cache, fast chunk-read
  stream, single-call 64 KiB thread-local FFM region reads, parallel region close.
- **Base: Minecraft 26.1.2** (do not port 26.4-only APIs or legacy formats).

### Build & Run

Requires **Rust** + **Forge** (`https://github.com/0xtlt/forge`, default `~/.forge/bin/forge` or
`FORGE_BIN`), a C linker (`clang`/`lld` recommended), and system `libzstd` at runtime.

```bash
curl --proto '=https' --tlsv1.2 -fsSL https://raw.githubusercontent.com/0xtlt/forge/main/install.sh | sh
export PATH="$HOME/.forge/bin:$PATH"
./gradlew applyAllPatches
./gradlew createPaperclipJar
# jar: canvas-server/build/libs/canvas-paperclip-26.1.2.local-SNAPSHOT.jar
```

Native build only: `bash native/build.sh /tmp/canvas-native`. See `native/README.md` and
`native/smoke/` (`RegionStreamSmoke`, `NoiseParitySmoke`, `NbtStreamSmoke`, `DivineWorldgenSmoke`).

**Storage note:** ZenCanvas-Rust hardcodes **B_LINEAR**; old `.mca` worlds are not converted or read
(back them up first). Existing B_LINEAR worlds remain directly compatible. A clean shutdown flushes
and compacts; an unclean crash replays the journaled `.swp` on next open.

**License:** follows upstream **GNU GPL-3.0**; provenance details are in `native/README.md`.

---

![title](./canvas_title.png)

[![License: GPL-3.0](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)  
[![GitHub stars](https://img.shields.io/github/stars/CraftCanvasMC/Canvas)](https://github.com/CraftCanvasMC/Canvas)  
[![GitHub forks](https://img.shields.io/github/forks/CraftCanvasMC/Canvas)](https://github.com/CraftCanvasMC/Canvas)  

CanvasMC is a high performance fork of Folia aiming to provide a stable and consistent region threading environment, alongside tons
of optimizations and performance features for large scale servers.

---
[![bStats Graph Data](https://bstats.org/signatures/server-implementation/Canvas.svg)](https://bstats.org/plugin/server-implementation/Canvas)
---

## Features & Highlights

### Alternative Scheduler
- Canvas provides a scheduler written by the team called the `AFFINITY` scheduler, which contains configurable features that increase performance immensely.

### Optimized Chunk Generation
- Canvas replaces a rewritten chunk system pool, providing further optimizations that help with scaling and single-threaded throughput

### Extensive Configuration
- Fine-tune aspects of your server with fully documented configuration options and performance settings.

### Proper Region Profiling
- Canvas introduces a full Spark profiler that is fully compatible with region threading, replacing the limited Folia profiling engine.

### Powerful and Optimized
- By fixing **numerous** Folia bugs and crashes, Canvas delivers a high-performance, stable, and reliable experience.

---

## Getting Started

### Downloading & Running

1. Download the latest server JAR from the **Downloads** page on [canvasmc.io](https://canvasmc.io/downloads/canvas).  
2. Launch using Java (Java 25+ required) with your preferred arguments and configuration.

### Building from Source

**Requirements:**

- Java 25
- Git (configured with name/email)

**Common build commands:**

```bash
./gradlew applyAllPatches # Applies all patches to construct the Canvas source
./gradlew createPaperclipJar # Creates the paperclip jar
./gradlew runDev # Starts a development server locally
```

## Documentation & Resources

* **Official Documentation**: [https://docs.canvasmc.io](https://docs.canvasmc.io)
* **Community & Support**: Join the Canvas [Discord](https://canvasmc.io/discord)
* **Issue Tracker / Contributing**: Use this GitHub repo for reporting bugs, proposing features, and submitting pull requests
* **Donations / Sponsorship**: Support development on [Ko-fi](https://ko-fi.com/dueris)

---

## Contributing

We welcome many forms of contributions:

* Code (bug fixes, features)
* Documentation improvements
* Testing & bug reporting
* Community help & support
* Donations to help support the developers

See the [Canvas Contributing Guide](https://docs.canvasmc.io/guides/developers/contributing/canvas/) for more detail.

---

## Compatibility & Notes

* Canvas is a fork of **Folia** and is *not* a drop-in replacement for Purpur, Paper, or other non-Folia forks. It is intended primarily for environments already using Folia or Folia-based forks.
* The project adheres strictly to Folia’s threading and safety rules and does *not* permit bypassing them.

---

## License

This project is licensed under the **GNU General Public License v3.0 (GPL-3.0)**.

---

## Acknowledgments & Inspiration

Canvas incorporates patches inspired by or derived from other high-performance projects (e.g. **Lithium**, **Leaf**), along with its own custom optimizations.
