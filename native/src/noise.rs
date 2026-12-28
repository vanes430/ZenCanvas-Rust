//! MC 26.1.2 double-precision noise & density-slice tape evaluator and DivineMC
//! worldgen math, implemented in std-only Rust with bit-exact Java parity.
//!
//! Banks and programs are immutable and stored behind opaque u64 handles in global
//! registries. Evaluation uses caller-provided scratch and performs no allocation.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

const BANK_MAGIC: u32 = 0x424E_5343;
const BANK_VERSION: u32 = 1;
const PROGRAM_MAGIC: u32 = 0x4757_5343;
const PROGRAM_VERSION: u32 = 1;

const OP_CONST: u8 = 1;
const OP_Y_CLAMPED_GRADIENT: u8 = 2;
const OP_FLAT_CACHE: u8 = 3;
const OP_ADD: u8 = 4;
const OP_MUL: u8 = 5;
const OP_MIN: u8 = 6;
const OP_MAX: u8 = 7;
const OP_MUL_IMM: u8 = 8;
const OP_ADD_IMM: u8 = 9;
const OP_CLAMP: u8 = 10;
const OP_MAPPED: u8 = 11;
const OP_RANGE_CHOICE: u8 = 12;
const OP_NOISE: u8 = 13;
const OP_WEIRD_SCALED: u8 = 14;
const OP_BLENDED: u8 = 15;

const CS_OK: i32 = 0;
const CS_ERR_INVALID_ARG: i32 = -1;
const CS_ERR_CORRUPT: i32 = -3;
const CS_ERR_TOO_LARGE: i32 = -7;
const CS_ERR_NOT_FOUND: i32 = -9;
const CS_ERR_INTERNAL: i32 = -8;

const JAVA_INT_MAX: i32 = 2147483647;
const JAVA_INT_MIN: i32 = -2147483648;
const JAVA_LONG_MAX: i64 = 9223372036854775807;
const JAVA_LONG_MIN: i64 = -9223372036854775808;

// ------------------------------------------------------------------ data model

#[derive(Clone)]
struct Improved {
    xo: f64,
    yo: f64,
    zo: f64,
    p: [u8; 256],
}

struct Perlin {
    lowest_freq_input_factor: f64,
    lowest_freq_value_factor: f64,
    octaves: u32,
    amplitudes: Vec<f64>,
    levels: Vec<Option<Improved>>,
}

struct Normal {
    value_factor: f64,
    first: Perlin,
    second: Perlin,
}

struct Blended {
    xz_multiplier: f64,
    y_multiplier: f64,
    xz_factor: f64,
    y_factor: f64,
    smear_scale_multiplier: f64,
    min_limit: Perlin,
    max_limit: Perlin,
    main: Perlin,
}

struct Bank {
    improved: Vec<Improved>,
    perlin: Vec<Perlin>,
    normal: Vec<Normal>,
    blended: Vec<Blended>,
}

#[derive(Clone, Copy)]
struct Node {
    op: u8,
    sub: u8,
    a: u32,
    b: u32,
    c: u32,
    i0: i32,
    i1: i32,
    d0: f64,
    d1: f64,
}

struct Program {
    nodes: Vec<Node>,
    output: u32,
    scratch_bytes: u64,
}

// ------------------------------------------------------------------ handle registries

fn banks() -> &'static RwLock<HashMap<u64, Arc<Bank>>> {
    static BANKS: OnceLock<RwLock<HashMap<u64, Arc<Bank>>>> = OnceLock::new();
    BANKS.get_or_init(|| RwLock::new(HashMap::new()))
}

fn programs() -> &'static RwLock<HashMap<u64, Arc<Program>>> {
    static PROGRAMS: OnceLock<RwLock<HashMap<u64, Arc<Program>>>> = OnceLock::new();
    PROGRAMS.get_or_init(|| RwLock::new(HashMap::new()))
}

fn next_handle() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn store_bank(bank: Bank) -> u64 {
    let handle = next_handle();
    let mut map = banks().write().unwrap_or_else(|e| e.into_inner());
    map.insert(handle, Arc::new(bank));
    handle
}

fn lookup_bank(handle: u64) -> Option<Arc<Bank>> {
    if handle == 0 {
        return None;
    }
    let map = banks().read().unwrap_or_else(|e| e.into_inner());
    map.get(&handle).cloned()
}

fn destroy_bank(handle: u64) {
    if handle == 0 {
        return;
    }
    let removed = {
        let mut map = banks().write().unwrap_or_else(|e| e.into_inner());
        map.remove(&handle)
    };
    drop(removed);
}

fn store_program(program: Program) -> u64 {
    let handle = next_handle();
    let mut map = programs().write().unwrap_or_else(|e| e.into_inner());
    map.insert(handle, Arc::new(program));
    handle
}

fn lookup_program(handle: u64) -> Option<Arc<Program>> {
    if handle == 0 {
        return None;
    }
    let map = programs().read().unwrap_or_else(|e| e.into_inner());
    map.get(&handle).cloned()
}

fn destroy_program(handle: u64) {
    if handle == 0 {
        return;
    }
    let removed = {
        let mut map = programs().write().unwrap_or_else(|e| e.into_inner());
        map.remove(&handle)
    };
    drop(removed);
}

// ------------------------------------------------------------------ blob reader

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Reader { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    fn rd_u8(&mut self) -> Option<u8> {
        if self.remaining() < 1 {
            return None;
        }
        let v = self.data[self.pos];
        self.pos += 1;
        Some(v)
    }

    fn rd_u32(&mut self) -> Option<u32> {
        if self.remaining() < 4 {
            return None;
        }
        let b = &self.data[self.pos..self.pos + 4];
        self.pos += 4;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn rd_i32(&mut self) -> Option<i32> {
        Some(self.rd_u32()? as i32)
    }

    fn rd_f64(&mut self) -> Option<f64> {
        if self.remaining() < 8 {
            return None;
        }
        let b = &self.data[self.pos..self.pos + 8];
        self.pos += 8;
        let mut buf = [0u8; 8];
        buf.copy_from_slice(b);
        Some(f64::from_bits(u64::from_le_bytes(buf)))
    }
}

// ------------------------------------------------------------------ bank parsing

fn parse_improved(r: &mut Reader) -> Option<Improved> {
    let xo = r.rd_f64()?;
    let yo = r.rd_f64()?;
    let zo = r.rd_f64()?;
    if r.remaining() < 256 {
        return None;
    }
    let mut p = [0u8; 256];
    p.copy_from_slice(&r.data[r.pos..r.pos + 256]);
    r.pos += 256;
    Some(Improved { xo, yo, zo, p })
}

fn parse_perlin(r: &mut Reader, min_octaves: u32) -> Option<Perlin> {
    let input_factor = r.rd_f64()?;
    let value_factor = r.rd_f64()?;
    let octaves = r.rd_u32()?;
    if octaves < min_octaves {
        return None;
    }
    let count = octaves as usize;
    if count > 0 && count > r.remaining() / 9 {
        return None;
    }
    let mut amplitudes: Vec<f64> = Vec::new();
    let mut levels: Vec<Option<Improved>> = Vec::new();
    if count > 0 {
        if amplitudes.try_reserve_exact(count).is_err() {
            return None;
        }
        if levels.try_reserve_exact(count).is_err() {
            return None;
        }
    }
    for _ in 0..count {
        let amplitude = r.rd_f64()?;
        let has = r.rd_u8()?;
        if has > 1 {
            return None;
        }
        amplitudes.push(amplitude);
        if has != 0 {
            let level = parse_improved(r)?;
            levels.push(Some(level));
        } else {
            levels.push(None);
        }
    }
    Some(Perlin {
        lowest_freq_input_factor: input_factor,
        lowest_freq_value_factor: value_factor,
        octaves,
        amplitudes,
        levels,
    })
}

fn parse_normal(r: &mut Reader) -> Option<Normal> {
    let value_factor = r.rd_f64()?;
    let first = parse_perlin(r, 0)?;
    let second = parse_perlin(r, 0)?;
    Some(Normal { value_factor, first, second })
}

fn parse_blended(r: &mut Reader) -> Option<Blended> {
    let xz_scale = r.rd_f64()?;
    let y_scale = r.rd_f64()?;
    let xz_factor = r.rd_f64()?;
    let y_factor = r.rd_f64()?;
    let smear_scale_multiplier = r.rd_f64()?;
    let xz_multiplier = 684.412 * xz_scale;
    let y_multiplier = 684.412 * y_scale;
    let min_limit = parse_perlin(r, 16)?;
    let max_limit = parse_perlin(r, 16)?;
    let main = parse_perlin(r, 8)?;
    Some(Blended {
        xz_multiplier,
        y_multiplier,
        xz_factor,
        y_factor,
        smear_scale_multiplier,
        min_limit,
        max_limit,
        main,
    })
}

fn parse_bank(blob: &[u8]) -> Option<Bank> {
    if blob.len() < 24 {
        return None;
    }
    let mut r = Reader::new(blob);
    let magic = r.rd_u32()?;
    let version = r.rd_u32()?;
    let ic = r.rd_u32()?;
    let pc = r.rd_u32()?;
    let nc = r.rd_u32()?;
    let bc = r.rd_u32()?;
    if magic != BANK_MAGIC || version != BANK_VERSION {
        return None;
    }

    let mut improved: Vec<Improved> = Vec::new();
    if ic > 0 {
        let count = ic as usize;
        if count > r.remaining() / 280 {
            return None;
        }
        if improved.try_reserve_exact(count).is_err() {
            return None;
        }
        for _ in 0..count {
            improved.push(parse_improved(&mut r)?);
        }
    }

    let mut perlin: Vec<Perlin> = Vec::new();
    if pc > 0 {
        let count = pc as usize;
        if count > r.remaining() / 20 {
            return None;
        }
        if perlin.try_reserve_exact(count).is_err() {
            return None;
        }
        for _ in 0..count {
            perlin.push(parse_perlin(&mut r, 0)?);
        }
    }

    let mut normal: Vec<Normal> = Vec::new();
    if nc > 0 {
        let count = nc as usize;
        if count > r.remaining() / 48 {
            return None;
        }
        if normal.try_reserve_exact(count).is_err() {
            return None;
        }
        for _ in 0..count {
            normal.push(parse_normal(&mut r)?);
        }
    }

    let mut blended: Vec<Blended> = Vec::new();
    if bc > 0 {
        let count = bc as usize;
        if count > r.remaining() / 100 {
            return None;
        }
        if blended.try_reserve_exact(count).is_err() {
            return None;
        }
        for _ in 0..count {
            blended.push(parse_blended(&mut r)?);
        }
    }

    if r.pos != blob.len() {
        return None;
    }
    Some(Bank { improved, perlin, normal, blended })
}

// ------------------------------------------------------------------ program parsing

fn empty_node(op: u8) -> Node {
    Node { op, sub: 0, a: 0, b: 0, c: 0, i0: 0, i1: 0, d0: 0.0, d1: 0.0 }
}

fn parse_node(r: &mut Reader, i: u32) -> Option<Node> {
    let op = r.rd_u8()?;
    let mut nd = empty_node(op);
    match op {
        OP_CONST => {
            nd.d0 = r.rd_f64()?;
        }
        OP_Y_CLAMPED_GRADIENT => {
            nd.i0 = r.rd_i32()?;
            nd.i1 = r.rd_i32()?;
            nd.d0 = r.rd_f64()?;
            nd.d1 = r.rd_f64()?;
        }
        OP_FLAT_CACHE => {
            nd.a = r.rd_u32()?;
        }
        OP_ADD | OP_MUL | OP_MIN | OP_MAX => {
            nd.a = r.rd_u32()?;
            nd.b = r.rd_u32()?;
            if nd.a >= i || nd.b >= i {
                return None;
            }
        }
        OP_MUL_IMM | OP_ADD_IMM => {
            nd.a = r.rd_u32()?;
            nd.d0 = r.rd_f64()?;
            if nd.a >= i {
                return None;
            }
        }
        OP_CLAMP => {
            nd.a = r.rd_u32()?;
            nd.d0 = r.rd_f64()?;
            nd.d1 = r.rd_f64()?;
            if nd.a >= i {
                return None;
            }
        }
        OP_MAPPED => {
            nd.a = r.rd_u32()?;
            nd.sub = r.rd_u8()?;
            if nd.a >= i || nd.sub > 6 {
                return None;
            }
        }
        OP_RANGE_CHOICE => {
            nd.a = r.rd_u32()?;
            nd.b = r.rd_u32()?;
            nd.c = r.rd_u32()?;
            nd.d0 = r.rd_f64()?;
            nd.d1 = r.rd_f64()?;
            if nd.a >= i || nd.b >= i || nd.c >= i {
                return None;
            }
        }
        OP_NOISE => {
            nd.a = r.rd_u32()?;
            nd.d0 = r.rd_f64()?;
            nd.d1 = r.rd_f64()?;
        }
        OP_WEIRD_SCALED => {
            nd.a = r.rd_u32()?;
            nd.b = r.rd_u32()?;
            nd.c = r.rd_u32()?;
            if nd.a >= i || nd.c > 1 {
                return None;
            }
        }
        OP_BLENDED => {
            nd.a = r.rd_u32()?;
        }
        _ => return None,
    }
    Some(nd)
}

fn parse_program(blob: &[u8]) -> Option<Program> {
    if blob.len() < 16 {
        return None;
    }
    let mut r = Reader::new(blob);
    let magic = r.rd_u32()?;
    let version = r.rd_u32()?;
    let node_count = r.rd_u32()?;
    let output = r.rd_u32()?;
    if magic != PROGRAM_MAGIC || version != PROGRAM_VERSION {
        return None;
    }
    if node_count == 0 || output >= node_count {
        return None;
    }
    let count = node_count as usize;
    if count > r.remaining() {
        return None;
    }
    let mut nodes: Vec<Node> = Vec::new();
    if nodes.try_reserve_exact(count).is_err() {
        return None;
    }
    for i in 0..node_count {
        let nd = parse_node(&mut r, i)?;
        nodes.push(nd);
    }
    if r.pos != blob.len() {
        return None;
    }
    let scratch_bytes = (node_count as u64) * 16 + 8;
    Some(Program { nodes, output, scratch_bytes })
}

// ------------------------------------------------------------------ Java math helpers

#[inline]
fn signbit(x: f64) -> bool {
    (x.to_bits() & 0x8000_0000_0000_0000) != 0
}

const NEG_ZERO: f64 = -0.0;

/// Java Math.min(double, double): NaN propagation and signed-zero ordering.
#[inline]
fn java_min(a: f64, b: f64) -> f64 {
    if a != a {
        return a;
    }
    if b != b {
        return b;
    }
    if a == 0.0 && b == 0.0 {
        return if signbit(a) || signbit(b) { NEG_ZERO } else { 0.0 };
    }
    if a < b { a } else { b }
}

/// Java Math.max(double, double): NaN propagation and signed-zero ordering.
#[inline]
fn java_max(a: f64, b: f64) -> f64 {
    if a != a {
        return a;
    }
    if b != b {
        return b;
    }
    if a == 0.0 && b == 0.0 {
        return if signbit(a) && signbit(b) { NEG_ZERO } else { 0.0 };
    }
    if a > b { a } else { b }
}

/// Java Mth.clamp(double value, double min, double max).
#[inline]
fn mth_clamp(value: f64, min: f64, max: f64) -> f64 {
    if value < min { min } else { java_min(value, max) }
}

/// Java Mth.lerp(double alpha, double p0, double p1).
#[inline]
fn mth_lerp(alpha: f64, p0: f64, p1: f64) -> f64 {
    p0 + alpha * (p1 - p0)
}

/// Java Mth.clampedLerp(double factor, double min, double max).
#[inline]
fn mth_clamped_lerp(factor: f64, min: f64, max: f64) -> f64 {
    if factor < 0.0 {
        return min;
    }
    if factor > 1.0 {
        return max;
    }
    mth_lerp(factor, min, max)
}

/// Java (int) double: NaN -> 0, saturating, else truncate.
#[inline]
fn java_d2i(v: f64) -> i32 {
    if v != v {
        return 0;
    }
    if v >= 2147483647.0 {
        return JAVA_INT_MAX;
    }
    if v <= -2147483648.0 {
        return JAVA_INT_MIN;
    }
    v as i32
}

/// Java (long) double: NaN -> 0, saturating, else truncate.
#[inline]
fn java_d2l(v: f64) -> i64 {
    if v != v {
        return 0;
    }
    if v >= 9223372036854775807.0 {
        return JAVA_LONG_MAX;
    }
    if v <= -9223372036854775808.0 {
        return JAVA_LONG_MIN;
    }
    v as i64
}

/// Java Mth.lfloor(double).
#[inline]
fn lfloor(v: f64) -> i64 {
    java_d2l(v.floor())
}

/// PerlinNoise.wrap(double).
#[inline]
fn wrap(x: f64) -> f64 {
    let scale: f64 = 3.3554432e7;
    x - lfloor(x / scale + 0.5) as f64 * scale
}

/// The C literal `(double)1.0E-7F`.
#[inline]
fn y_fudge_epsilon() -> f64 {
    let e: f32 = 1.0e-7;
    e as f64
}

const FLAT_SIMPLEX_GRAD: [f64; 64] = [
    1.0, 1.0, 0.0, 0.0,
    -1.0, 1.0, 0.0, 0.0,
    1.0, -1.0, 0.0, 0.0,
    -1.0, -1.0, 0.0, 0.0,
    1.0, 0.0, 1.0, 0.0,
    -1.0, 0.0, 1.0, 0.0,
    1.0, 0.0, -1.0, 0.0,
    -1.0, 0.0, -1.0, 0.0,
    0.0, 1.0, 1.0, 0.0,
    0.0, -1.0, 1.0, 0.0,
    0.0, 1.0, -1.0, 0.0,
    0.0, -1.0, -1.0, 0.0,
    1.0, 1.0, 0.0, 0.0,
    0.0, -1.0, 1.0, 0.0,
    -1.0, 1.0, 0.0, 0.0,
    0.0, -1.0, -1.0, 0.0,
];

#[inline]
fn improved_p(imp: &Improved, idx: usize) -> u32 {
    imp.p[idx] as u32
}

fn sample_and_lerp(
    imp: &Improved,
    x: i32,
    y: i32,
    z: i32,
    xr: f64,
    yr: f64,
    zr: f64,
    yr_original: f64,
) -> f64 {
    let ux = x as u32;
    let uy = y as u32;
    let uz = z as u32;

    let var0 = (ux & 0xFF) as usize;
    let var1 = (ux.wrapping_add(1) & 0xFF) as usize;
    let var2 = improved_p(imp, var0);
    let var3 = improved_p(imp, var1);
    let var4 = (var2.wrapping_add(uy) & 0xFF) as usize;
    let var5 = (var3.wrapping_add(uy) & 0xFF) as usize;
    let var6 = (var2.wrapping_add(uy).wrapping_add(1) & 0xFF) as usize;
    let var7 = (var3.wrapping_add(uy).wrapping_add(1) & 0xFF) as usize;
    let var8 = improved_p(imp, var4);
    let var9 = improved_p(imp, var5);
    let var10 = improved_p(imp, var6);
    let var11 = improved_p(imp, var7);

    let var12 = (var8.wrapping_add(uz) & 0xFF) as usize;
    let var13 = (var9.wrapping_add(uz) & 0xFF) as usize;
    let var14 = (var10.wrapping_add(uz) & 0xFF) as usize;
    let var15 = (var11.wrapping_add(uz) & 0xFF) as usize;
    let var16 = (var8.wrapping_add(uz).wrapping_add(1) & 0xFF) as usize;
    let var17 = (var9.wrapping_add(uz).wrapping_add(1) & 0xFF) as usize;
    let var18 = (var10.wrapping_add(uz).wrapping_add(1) & 0xFF) as usize;
    let var19 = (var11.wrapping_add(uz).wrapping_add(1) & 0xFF) as usize;
    let var20 = ((improved_p(imp, var12) & 15) << 2) as usize;
    let var21 = ((improved_p(imp, var13) & 15) << 2) as usize;
    let var22 = ((improved_p(imp, var14) & 15) << 2) as usize;
    let var23 = ((improved_p(imp, var15) & 15) << 2) as usize;
    let var24 = ((improved_p(imp, var16) & 15) << 2) as usize;
    let var25 = ((improved_p(imp, var17) & 15) << 2) as usize;
    let var26 = ((improved_p(imp, var18) & 15) << 2) as usize;
    let var27 = ((improved_p(imp, var19) & 15) << 2) as usize;

    let var60 = xr - 1.0;
    let var61 = yr - 1.0;
    let var62 = zr - 1.0;
    let g = &FLAT_SIMPLEX_GRAD;
    let var87 = g[var20] * xr + g[var20 + 1] * yr + g[var20 + 2] * zr;
    let var88 = g[var21] * var60 + g[var21 + 1] * yr + g[var21 + 2] * zr;
    let var89 = g[var22] * xr + g[var22 + 1] * var61 + g[var22 + 2] * zr;
    let var90 = g[var23] * var60 + g[var23 + 1] * var61 + g[var23 + 2] * zr;
    let var91 = g[var24] * xr + g[var24 + 1] * yr + g[var24 + 2] * var62;
    let var92 = g[var25] * var60 + g[var25 + 1] * yr + g[var25 + 2] * var62;
    let var93 = g[var26] * xr + g[var26 + 1] * var61 + g[var26 + 2] * var62;
    let var94 = g[var27] * var60 + g[var27 + 1] * var61 + g[var27 + 2] * var62;

    let var95 = xr * 6.0 - 15.0;
    let var96 = yr_original * 6.0 - 15.0;
    let var97 = zr * 6.0 - 15.0;
    let var98 = xr * var95 + 10.0;
    let var99 = yr_original * var96 + 10.0;
    let var100 = zr * var97 + 10.0;
    let var101 = xr * xr * xr * var98;
    let var102 = yr_original * yr_original * yr_original * var99;
    let var103 = zr * zr * zr * var100;

    let var113 = var87 + var101 * (var88 - var87);
    let var114 = var93 + var101 * (var94 - var93);
    let var115 = var91 + var101 * (var92 - var91);
    let var116 = var89 + var101 * (var90 - var89);
    let var117 = var114 - var115;
    let var118 = var102 * (var116 - var113);
    let var119 = var102 * var117;
    let var120 = var113 + var118;
    let var121 = var115 + var119;
    var120 + (var103 * (var121 - var120))
}

fn improved_noise(
    imp: &Improved,
    x_in: f64,
    y_in: f64,
    z_in: f64,
    y_scale: f64,
    y_fudge: f64,
) -> f64 {
    let x = x_in + imp.xo;
    let y = y_in + imp.yo;
    let z = z_in + imp.zo;
    let xf = x.floor();
    let yf = y.floor();
    let zf = z.floor();
    let xr = x - xf;
    let yr = y - yf;
    let zr = z - zf;
    let mut yr_fudge: f64 = 0.0;
    if y_scale != 0.0 {
        let mut fudge_limit: f64 = yr;
        if y_fudge >= 0.0 && y_fudge < yr {
            fudge_limit = y_fudge;
        }
        yr_fudge = (fudge_limit / y_scale + y_fudge_epsilon()).floor() * y_scale;
    }
    sample_and_lerp(
        imp,
        java_d2i(xf),
        java_d2i(yf),
        java_d2i(zf),
        xr,
        yr - yr_fudge,
        zr,
        yr,
    )
}

fn perlin_get_value(p: &Perlin, x: f64, y: f64, z: f64) -> f64 {
    let mut d: f64 = 0.0;
    let mut factor = p.lowest_freq_input_factor;
    let mut value_factor = p.lowest_freq_value_factor;
    let octaves = p.octaves as usize;
    for octave in 0..octaves {
        if let Some(level) = &p.levels[octave] {
            let g = improved_noise(
                level,
                wrap(x * factor),
                wrap(y * factor),
                wrap(z * factor),
                0.0,
                0.0,
            );
            d += p.amplitudes[octave] * g * value_factor;
        }
        factor *= 2.0;
        value_factor /= 2.0;
    }
    d
}

#[inline]
fn perlin_get_octave(p: &Perlin, i: usize) -> Option<&Improved> {
    let octaves = p.octaves as usize;
    if i >= octaves {
        return None;
    }
    let idx = octaves - 1 - i;
    p.levels[idx].as_ref()
}

fn normal_get_value(n: &Normal, x: f64, y: f64, z: f64) -> f64 {
    let x2 = x * 1.0181268882175227;
    let y2 = y * 1.0181268882175227;
    let z2 = z * 1.0181268882175227;
    let first = perlin_get_value(&n.first, x, y, z);
    let second = perlin_get_value(&n.second, x2, y2, z2);
    (first + second) * n.value_factor
}

fn blended_compute(b: &Blended, block_x: f64, block_y: f64, block_z: f64) -> f64 {
    let limit_x = block_x * b.xz_multiplier;
    let limit_y = block_y * b.y_multiplier;
    let limit_z = block_z * b.xz_multiplier;
    let main_x = limit_x / b.xz_factor;
    let main_y = limit_y / b.y_factor;
    let main_z = limit_z / b.xz_factor;
    let limit_smear = b.y_multiplier * b.smear_scale_multiplier;
    let main_smear = limit_smear / b.y_factor;
    let mut blend_min: f64 = 0.0;
    let mut blend_max: f64 = 0.0;
    let mut main_noise_value: f64 = 0.0;
    let mut pow: f64 = 1.0;

    for i in 0..8 {
        if let Some(noise) = perlin_get_octave(&b.main, i) {
            let value = improved_noise(
                noise,
                wrap(main_x * pow),
                wrap(main_y * pow),
                wrap(main_z * pow),
                main_smear * pow,
                main_y * pow,
            );
            main_noise_value += value / pow;
        }
        pow /= 2.0;
    }

    let factor = (main_noise_value / 10.0 + 1.0) / 2.0;
    let is_max = factor >= 1.0;
    let is_min = factor <= 0.0;
    pow = 1.0;

    for i in 0..16 {
        let wx = wrap(limit_x * pow);
        let wy = wrap(limit_y * pow);
        let wz = wrap(limit_z * pow);
        let y_scale_pow = limit_smear * pow;
        let y_fudge_pow = limit_y * pow;
        if !is_max {
            if let Some(noise) = perlin_get_octave(&b.min_limit, i) {
                let value = improved_noise(noise, wx, wy, wz, y_scale_pow, y_fudge_pow);
                blend_min += value / pow;
            }
        }
        if !is_min {
            if let Some(noise) = perlin_get_octave(&b.max_limit, i) {
                let value = improved_noise(noise, wx, wy, wz, y_scale_pow, y_fudge_pow);
                blend_max += value / pow;
            }
        }
        pow /= 2.0;
    }

    mth_clamped_lerp(factor, blend_min / 512.0, blend_max / 512.0) / 128.0
}

fn y_clamped_gradient(from_y: i32, to_y: i32, from_value: f64, to_value: f64, block_y: i32) -> f64 {
    let value = block_y as f64;
    let from_min = from_y as f64;
    let from_max = to_y as f64;
    let factor = (value - from_min) / (from_max - from_min);
    mth_clamped_lerp(factor, from_value, to_value)
}

fn mapped_transform(subtype: u8, input: f64) -> f64 {
    match subtype {
        0 => input.abs(),
        1 => input * input,
        2 => input * input * input,
        3 => {
            if input > 0.0 { input } else { input * 0.5 }
        }
        4 => {
            if input > 0.0 { input } else { input * 0.25 }
        }
        5 => 1.0 / input,
        6 => {
            let c = mth_clamp(input, -1.0, 1.0);
            c / 2.0 - c * c * c / 24.0
        }
        _ => 0.0,
    }
}

fn rarity(rarity_type: u32, rarity_factor: f64) -> f64 {
    if rarity_type == 0 {
        if rarity_factor < -0.5 {
            return 0.75;
        }
        if rarity_factor < 0.0 {
            return 1.0;
        }
        if rarity_factor < 0.5 { 1.5 } else { 2.0 }
    } else {
        if rarity_factor < -0.75 {
            return 0.5;
        }
        if rarity_factor < -0.5 {
            return 0.75;
        }
        if rarity_factor < 0.5 {
            return 1.0;
        }
        if rarity_factor < 0.75 { 2.0 } else { 3.0 }
    }
}

// ------------------------------------------------------------------ tape evaluation

struct EvalCtx<'a> {
    bank: &'a Bank,
    flat_caches: &'a [f64],
    flat_count: u32,
    flat_size: u32,
    local_x: i64,
    local_z: i64,
    block_x: i32,
    block_y: i32,
    block_z: i32,
    generation: u32,
    err: i32,
}

fn eval_flat_cache(ctx: &mut EvalCtx, flat_idx: u32) -> f64 {
    if ctx.flat_caches.is_empty() || ctx.flat_count == 0 || ctx.flat_size == 0 {
        ctx.err = CS_ERR_INVALID_ARG;
        return 0.0;
    }
    if flat_idx >= ctx.flat_count {
        ctx.err = CS_ERR_INVALID_ARG;
        return 0.0;
    }
    let fsize_i = ctx.flat_size as i64;
    if ctx.local_x < 0
        || ctx.local_z < 0
        || ctx.local_x >= fsize_i
        || ctx.local_z >= fsize_i
    {
        ctx.err = CS_ERR_INVALID_ARG;
        return 0.0;
    }
    let fs = ctx.flat_size as u64;
    let Some(plane) = fs.checked_mul(fs) else {
        ctx.err = CS_ERR_TOO_LARGE;
        return 0.0;
    };
    let Some(base) = (flat_idx as u64).checked_mul(plane) else {
        ctx.err = CS_ERR_TOO_LARGE;
        return 0.0;
    };
    let zoff = (ctx.local_z as u64) * fs;
    let lx = ctx.local_x as u64;
    let Some(idx) = base.checked_add(zoff).and_then(|v| v.checked_add(lx)) else {
        ctx.err = CS_ERR_TOO_LARGE;
        return 0.0;
    };
    let Ok(idx_usize) = usize::try_from(idx) else {
        ctx.err = CS_ERR_TOO_LARGE;
        return 0.0;
    };
    match ctx.flat_caches.get(idx_usize) {
        Some(&v) => v,
        None => {
            ctx.err = CS_ERR_TOO_LARGE;
            0.0
        }
    }
}

fn eval_noise_node(ctx: &mut EvalCtx, nd: &Node) -> f64 {
    if nd.a as usize >= ctx.bank.normal.len() {
        ctx.err = CS_ERR_NOT_FOUND;
        return 0.0;
    }
    let n = &ctx.bank.normal[nd.a as usize];
    normal_get_value(
        n,
        ctx.block_x as f64 * nd.d0,
        ctx.block_y as f64 * nd.d1,
        ctx.block_z as f64 * nd.d0,
    )
}

fn eval_weird_scaled(ctx: &mut EvalCtx, nd: &Node, input: f64) -> f64 {
    if nd.b as usize >= ctx.bank.normal.len() {
        ctx.err = CS_ERR_NOT_FOUND;
        return 0.0;
    }
    let n = &ctx.bank.normal[nd.b as usize];
    let r = rarity(nd.c, input);
    let v = normal_get_value(
        n,
        ctx.block_x as f64 / r,
        ctx.block_y as f64 / r,
        ctx.block_z as f64 / r,
    );
    r * v.abs()
}

fn eval_blended_node(ctx: &mut EvalCtx, nd: &Node) -> f64 {
    if nd.a as usize >= ctx.bank.blended.len() {
        ctx.err = CS_ERR_NOT_FOUND;
        return 0.0;
    }
    let b = &ctx.bank.blended[nd.a as usize];
    blended_compute(
        b,
        ctx.block_x as f64,
        ctx.block_y as f64,
        ctx.block_z as f64,
    )
}

fn eval_tape(
    prog: &Program,
    ctx: &mut EvalCtx,
    regs: &mut [f64],
    stamp: &mut [u32],
    stack: &mut [u32],
) -> f64 {
    let nodes = &prog.nodes;
    let generation = ctx.generation;
    stack[0] = prog.output;
    let mut sp: usize = 1;

    while sp > 0 {
        let i = stack[sp - 1];
        let iu = i as usize;
        if stamp[iu] == generation {
            sp -= 1;
            continue;
        }
        let nd = match nodes.get(iu) {
            Some(&n) => n,
            None => {
                ctx.err = CS_ERR_CORRUPT;
                return 0.0;
            }
        };
        let op = nd.op;
        if op == OP_CONST {
            regs[iu] = nd.d0;
            stamp[iu] = generation;
            sp -= 1;
        } else if op == OP_Y_CLAMPED_GRADIENT {
            let v = y_clamped_gradient(nd.i0, nd.i1, nd.d0, nd.d1, ctx.block_y);
            regs[iu] = v;
            stamp[iu] = generation;
            sp -= 1;
        } else if op == OP_FLAT_CACHE {
            let v = eval_flat_cache(ctx, nd.a);
            if ctx.err != CS_OK {
                return 0.0;
            }
            regs[iu] = v;
            stamp[iu] = generation;
            sp -= 1;
        } else if op == OP_BLENDED {
            let v = eval_blended_node(ctx, &nd);
            if ctx.err != CS_OK {
                return 0.0;
            }
            regs[iu] = v;
            stamp[iu] = generation;
            sp -= 1;
        } else if op == OP_NOISE {
            let v = eval_noise_node(ctx, &nd);
            if ctx.err != CS_OK {
                return 0.0;
            }
            regs[iu] = v;
            stamp[iu] = generation;
            sp -= 1;
        } else if op == OP_ADD {
            let au = nd.a as usize;
            let bu = nd.b as usize;
            if stamp[au] != generation {
                stack[sp] = nd.a;
                sp += 1;
            } else if stamp[bu] != generation {
                stack[sp] = nd.b;
                sp += 1;
            } else {
                regs[iu] = regs[au] + regs[bu];
                stamp[iu] = generation;
                sp -= 1;
            }
        } else if op == OP_MUL {
            let au = nd.a as usize;
            let bu = nd.b as usize;
            if stamp[au] != generation {
                stack[sp] = nd.a;
                sp += 1;
            } else {
                let av = regs[au];
                if av == 0.0 {
                    regs[iu] = 0.0;
                    stamp[iu] = generation;
                    sp -= 1;
                } else if stamp[bu] != generation {
                    stack[sp] = nd.b;
                    sp += 1;
                } else {
                    regs[iu] = av * regs[bu];
                    stamp[iu] = generation;
                    sp -= 1;
                }
            }
        } else if op == OP_MIN {
            let au = nd.a as usize;
            let bu = nd.b as usize;
            if stamp[au] != generation {
                stack[sp] = nd.a;
                sp += 1;
            } else if stamp[bu] != generation {
                stack[sp] = nd.b;
                sp += 1;
            } else {
                regs[iu] = java_min(regs[au], regs[bu]);
                stamp[iu] = generation;
                sp -= 1;
            }
        } else if op == OP_MAX {
            let au = nd.a as usize;
            let bu = nd.b as usize;
            if stamp[au] != generation {
                stack[sp] = nd.a;
                sp += 1;
            } else if stamp[bu] != generation {
                stack[sp] = nd.b;
                sp += 1;
            } else {
                regs[iu] = java_max(regs[au], regs[bu]);
                stamp[iu] = generation;
                sp -= 1;
            }
        } else if op == OP_MUL_IMM {
            let au = nd.a as usize;
            if stamp[au] != generation {
                stack[sp] = nd.a;
                sp += 1;
            } else {
                regs[iu] = regs[au] * nd.d0;
                stamp[iu] = generation;
                sp -= 1;
            }
        } else if op == OP_ADD_IMM {
            let au = nd.a as usize;
            if stamp[au] != generation {
                stack[sp] = nd.a;
                sp += 1;
            } else {
                regs[iu] = regs[au] + nd.d0;
                stamp[iu] = generation;
                sp -= 1;
            }
        } else if op == OP_CLAMP {
            let au = nd.a as usize;
            if stamp[au] != generation {
                stack[sp] = nd.a;
                sp += 1;
            } else {
                regs[iu] = mth_clamp(regs[au], nd.d0, nd.d1);
                stamp[iu] = generation;
                sp -= 1;
            }
        } else if op == OP_MAPPED {
            let au = nd.a as usize;
            if stamp[au] != generation {
                stack[sp] = nd.a;
                sp += 1;
            } else {
                regs[iu] = mapped_transform(nd.sub, regs[au]);
                stamp[iu] = generation;
                sp -= 1;
            }
        } else if op == OP_RANGE_CHOICE {
            let au = nd.a as usize;
            if stamp[au] != generation {
                stack[sp] = nd.a;
                sp += 1;
            } else {
                let av = regs[au];
                let branch = if av >= nd.d0 && av < nd.d1 { nd.b } else { nd.c };
                let bu = branch as usize;
                if stamp[bu] != generation {
                    stack[sp] = branch;
                    sp += 1;
                } else {
                    regs[iu] = regs[bu];
                    stamp[iu] = generation;
                    sp -= 1;
                }
            }
        } else if op == OP_WEIRD_SCALED {
            let au = nd.a as usize;
            if stamp[au] != generation {
                stack[sp] = nd.a;
                sp += 1;
            } else {
                let av = regs[au];
                let v = eval_weird_scaled(ctx, &nd, av);
                if ctx.err != CS_OK {
                    return 0.0;
                }
                regs[iu] = v;
                stamp[iu] = generation;
                sp -= 1;
            }
        } else {
            ctx.err = CS_ERR_CORRUPT;
            return 0.0;
        }
    }
    regs[prog.output as usize]
}

// ------------------------------------------------------------------ C ABI: noise/tape

#[unsafe(no_mangle)]
pub extern "C" fn cs_noise_abi_version() -> u32 {
    crate::ffi_guard(0, || cs_noise_abi_version_inner())
}

fn cs_noise_abi_version_inner() -> u32 {
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_noise_bank_create(blob: *const u8, blob_len: usize) -> u64 {
    crate::ffi_guard(0, || cs_noise_bank_create_inner(blob, blob_len))
}

fn cs_noise_bank_create_inner(blob: *const u8, blob_len: usize) -> u64 {
    if blob.is_null() || blob_len == 0 || blob_len > isize::MAX as usize {
        return 0;
    }
    let data = unsafe { std::slice::from_raw_parts(blob, blob_len) };
    match parse_bank(data) {
        Some(bank) => store_bank(bank),
        None => 0,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_noise_bank_destroy(bank: u64) {
    crate::ffi_guard((), || cs_noise_bank_destroy_inner(bank))
}

fn cs_noise_bank_destroy_inner(bank: u64) {
    destroy_bank(bank);
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_program_create(blob: *const u8, blob_len: usize) -> u64 {
    crate::ffi_guard(0, || cs_wg_program_create_inner(blob, blob_len))
}

fn cs_wg_program_create_inner(blob: *const u8, blob_len: usize) -> u64 {
    if blob.is_null() || blob_len == 0 || blob_len > isize::MAX as usize {
        return 0;
    }
    let data = unsafe { std::slice::from_raw_parts(blob, blob_len) };
    match parse_program(data) {
        Some(program) => store_program(program),
        None => 0,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_program_destroy(program: u64) {
    crate::ffi_guard((), || cs_wg_program_destroy_inner(program))
}

fn cs_wg_program_destroy_inner(program: u64) {
    destroy_program(program);
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_program_scratch_bytes(program: u64) -> usize {
    crate::ffi_guard(0, || cs_wg_program_scratch_bytes_inner(program))
}

fn cs_wg_program_scratch_bytes_inner(program: u64) -> usize {
    match lookup_program(program) {
        Some(p) => p.scratch_bytes as usize,
        None => 0,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_slice_eval(
    bank: u64,
    program: u64,
    flat_caches: *const f64,
    flat_count: u32,
    flat_size: u32,
    first_noise_x: i32,
    first_noise_z: i32,
    block_x: i32,
    block_z: i32,
    y0: i32,
    dy: i32,
    out: *mut f64,
    n: u32,
    scratch: *mut u8,
    scratch_bytes: usize,
) -> i32 {
    crate::ffi_guard(CS_ERR_INTERNAL, || cs_wg_slice_eval_inner(bank, program, flat_caches, flat_count, flat_size, first_noise_x, first_noise_z, block_x, block_z, y0, dy, out, n, scratch, scratch_bytes))
}

fn cs_wg_slice_eval_inner(
    bank: u64,
    program: u64,
    flat_caches: *const f64,
    flat_count: u32,
    flat_size: u32,
    first_noise_x: i32,
    first_noise_z: i32,
    block_x: i32,
    block_z: i32,
    y0: i32,
    dy: i32,
    out: *mut f64,
    n: u32,
    scratch: *mut u8,
    scratch_bytes: usize,
) -> i32 {
    if bank == 0 || program == 0 {
        return CS_ERR_INVALID_ARG;
    }
    let bank_arc = match lookup_bank(bank) {
        Some(b) => b,
        None => return CS_ERR_INVALID_ARG,
    };
    let prog_arc = match lookup_program(program) {
        Some(p) => p,
        None => return CS_ERR_INVALID_ARG,
    };
    if n == 0 {
        return CS_OK;
    }
    let n_usize = n as usize;
    if out.is_null() || n_usize > isize::MAX as usize / std::mem::size_of::<f64>() {
        return CS_ERR_INVALID_ARG;
    }
    let flat_slice: &[f64] = if flat_count > 0 {
        if flat_caches.is_null() || flat_size == 0 {
            return CS_ERR_INVALID_ARG;
        }
        let Some(total) = (flat_count as usize)
            .checked_mul(flat_size as usize)
            .and_then(|v| v.checked_mul(flat_size as usize))
        else {
            return CS_ERR_TOO_LARGE;
        };
        if total > isize::MAX as usize / std::mem::size_of::<f64>() {
            return CS_ERR_TOO_LARGE;
        }
        // SAFETY: Caller guarantees `flat_caches` is valid and aligned for `total` f64 elements.
        unsafe { std::slice::from_raw_parts(flat_caches, total) }
    } else {
        &[]
    };

    let need_scratch = prog_arc.scratch_bytes as usize;
    if scratch.is_null() || scratch_bytes < need_scratch {
        return CS_ERR_TOO_LARGE;
    }

    let pad = scratch.align_offset(std::mem::align_of::<f64>());
    let count = prog_arc.nodes.len();
    let Some(need) = count.checked_mul(16) else {
        return CS_ERR_TOO_LARGE;
    };
    if pad == usize::MAX || pad > scratch_bytes || scratch_bytes - pad < need {
        return CS_ERR_TOO_LARGE;
    }

    // SAFETY: `aligned_ptr` is 8-byte aligned within `scratch` with at least `count * 16` bytes
    // available, partitioned into three disjoint regions: `regs` (count * 8), `stamp` (count * 4),
    // and `stack` (count * 4). Only `stamp` is zeroed: `eval_tape` reads a `regs`/`stack` slot
    // only after writing it in the same generation (`stamp[iu] == generation`, generation >= 1),
    // and a zeroed stamp can never match a live generation, so stale scratch bytes are never read.
    let (regs, stamp, stack) = unsafe {
        let aligned_ptr = scratch.add(pad);
        std::ptr::write_bytes(aligned_ptr.add(count * 8), 0, count * 4);
        let regs = std::slice::from_raw_parts_mut(aligned_ptr as *mut f64, count);
        let stamp = std::slice::from_raw_parts_mut(aligned_ptr.add(count * 8) as *mut u32, count);
        let stack = std::slice::from_raw_parts_mut(aligned_ptr.add(count * 12) as *mut u32, count);
        (regs, stamp, stack)
    };

    let quart_x = block_x >> 2;
    let quart_z = block_z >> 2;
    let mut ctx = EvalCtx {
        bank: &bank_arc,
        flat_caches: flat_slice,
        flat_count,
        flat_size,
        local_x: quart_x as i64 - first_noise_x as i64,
        local_z: quart_z as i64 - first_noise_z as i64,
        block_x,
        block_y: 0,
        block_z,
        generation: 0,
        err: CS_OK,
    };

    for yi in 0..n_usize {
        ctx.block_y = (y0 as u32).wrapping_add((yi as u32).wrapping_mul(dy as u32)) as i32;
        ctx.generation = (yi as u32) + 1;
        ctx.err = CS_OK;
        let v = eval_tape(&prog_arc, &mut ctx, regs, stamp, stack);
        if ctx.err != CS_OK {
            return ctx.err;
        }
        // SAFETY: `out` is valid for `n_usize` f64 writes and may be uninitialized.
        unsafe { out.add(yi).write(v) };
    }
    CS_OK
}

// ------------------------------------------------------------------ C ABI: batches

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_improved_batch(
    bank: u64,
    id: u32,
    x: *const f64,
    y: *const f64,
    z: *const f64,
    y_scale: *const f64,
    y_fudge: *const f64,
    out: *mut f64,
    n: usize,
) -> i32 {
    crate::ffi_guard(CS_ERR_INTERNAL, || cs_wg_improved_batch_inner(bank, id, x, y, z, y_scale, y_fudge, out, n))
}

fn cs_wg_improved_batch_inner(
    bank: u64,
    id: u32,
    x: *const f64,
    y: *const f64,
    z: *const f64,
    y_scale: *const f64,
    y_fudge: *const f64,
    out: *mut f64,
    n: usize,
) -> i32 {
    if bank == 0 {
        return CS_ERR_INVALID_ARG;
    }
    let bank_arc = match lookup_bank(bank) {
        Some(b) => b,
        None => return CS_ERR_INVALID_ARG,
    };
    if id as usize >= bank_arc.improved.len() {
        return CS_ERR_NOT_FOUND;
    }
    if n == 0 {
        return CS_OK;
    }
    if x.is_null()
        || y.is_null()
        || z.is_null()
        || y_scale.is_null()
        || y_fudge.is_null()
        || out.is_null()
        || n > isize::MAX as usize / std::mem::size_of::<f64>()
    {
        return CS_ERR_INVALID_ARG;
    }
    // SAFETY: Caller guarantees each input buffer is valid and aligned for `n` f64 values.
    let (xs, ys, zs, y_scales, y_fudges) = unsafe {
        (
            std::slice::from_raw_parts(x, n),
            std::slice::from_raw_parts(y, n),
            std::slice::from_raw_parts(z, n),
            std::slice::from_raw_parts(y_scale, n),
            std::slice::from_raw_parts(y_fudge, n),
        )
    };
    let imp = &bank_arc.improved[id as usize];
    for i in 0..n {
        let v = improved_noise(imp, xs[i], ys[i], zs[i], y_scales[i], y_fudges[i]);
        // SAFETY: Caller guarantees `out` is valid and aligned for `n` f64 writes; the
        // buffer may be uninitialized, so write through the raw pointer.
        unsafe { out.add(i).write(v) };
    }
    CS_OK
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_perlin_batch(
    bank: u64,
    id: u32,
    x: *const f64,
    y: *const f64,
    z: *const f64,
    out: *mut f64,
    n: usize,
) -> i32 {
    crate::ffi_guard(CS_ERR_INTERNAL, || cs_wg_perlin_batch_inner(bank, id, x, y, z, out, n))
}

fn cs_wg_perlin_batch_inner(
    bank: u64,
    id: u32,
    x: *const f64,
    y: *const f64,
    z: *const f64,
    out: *mut f64,
    n: usize,
) -> i32 {
    if bank == 0 {
        return CS_ERR_INVALID_ARG;
    }
    let bank_arc = match lookup_bank(bank) {
        Some(b) => b,
        None => return CS_ERR_INVALID_ARG,
    };
    if id as usize >= bank_arc.perlin.len() {
        return CS_ERR_NOT_FOUND;
    }
    if n == 0 {
        return CS_OK;
    }
    if x.is_null()
        || y.is_null()
        || z.is_null()
        || out.is_null()
        || n > isize::MAX as usize / std::mem::size_of::<f64>()
    {
        return CS_ERR_INVALID_ARG;
    }
    // SAFETY: Caller guarantees each input buffer is valid and aligned for `n` f64 values.
    let (xs, ys, zs) = unsafe {
        (
            std::slice::from_raw_parts(x, n),
            std::slice::from_raw_parts(y, n),
            std::slice::from_raw_parts(z, n),
        )
    };
    let p = &bank_arc.perlin[id as usize];
    for i in 0..n {
        let v = perlin_get_value(p, xs[i], ys[i], zs[i]);
        // SAFETY: Caller guarantees `out` is valid and aligned for `n` f64 writes; the
        // buffer may be uninitialized, so write through the raw pointer.
        unsafe { out.add(i).write(v) };
    }
    CS_OK
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_normal_batch(
    bank: u64,
    id: u32,
    x: *const f64,
    y: *const f64,
    z: *const f64,
    out: *mut f64,
    n: usize,
) -> i32 {
    crate::ffi_guard(CS_ERR_INTERNAL, || cs_wg_normal_batch_inner(bank, id, x, y, z, out, n))
}

fn cs_wg_normal_batch_inner(
    bank: u64,
    id: u32,
    x: *const f64,
    y: *const f64,
    z: *const f64,
    out: *mut f64,
    n: usize,
) -> i32 {
    if bank == 0 {
        return CS_ERR_INVALID_ARG;
    }
    let bank_arc = match lookup_bank(bank) {
        Some(b) => b,
        None => return CS_ERR_INVALID_ARG,
    };
    if id as usize >= bank_arc.normal.len() {
        return CS_ERR_NOT_FOUND;
    }
    if n == 0 {
        return CS_OK;
    }
    if x.is_null()
        || y.is_null()
        || z.is_null()
        || out.is_null()
        || n > isize::MAX as usize / std::mem::size_of::<f64>()
    {
        return CS_ERR_INVALID_ARG;
    }
    // SAFETY: Caller guarantees each input buffer is valid and aligned for `n` f64 values.
    let (xs, ys, zs) = unsafe {
        (
            std::slice::from_raw_parts(x, n),
            std::slice::from_raw_parts(y, n),
            std::slice::from_raw_parts(z, n),
        )
    };
    let normal = &bank_arc.normal[id as usize];
    for i in 0..n {
        let v = normal_get_value(normal, xs[i], ys[i], zs[i]);
        // SAFETY: Caller guarantees `out` is valid and aligned for `n` f64 writes; the
        // buffer may be uninitialized, so write through the raw pointer.
        unsafe { out.add(i).write(v) };
    }
    CS_OK
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_blended_batch(
    bank: u64,
    id: u32,
    block_x: *const f64,
    block_y: *const f64,
    block_z: *const f64,
    out: *mut f64,
    n: usize,
) -> i32 {
    crate::ffi_guard(CS_ERR_INTERNAL, || cs_wg_blended_batch_inner(bank, id, block_x, block_y, block_z, out, n))
}

fn cs_wg_blended_batch_inner(
    bank: u64,
    id: u32,
    block_x: *const f64,
    block_y: *const f64,
    block_z: *const f64,
    out: *mut f64,
    n: usize,
) -> i32 {
    if bank == 0 {
        return CS_ERR_INVALID_ARG;
    }
    let bank_arc = match lookup_bank(bank) {
        Some(b) => b,
        None => return CS_ERR_INVALID_ARG,
    };
    if id as usize >= bank_arc.blended.len() {
        return CS_ERR_NOT_FOUND;
    }
    if n == 0 {
        return CS_OK;
    }
    if block_x.is_null()
        || block_y.is_null()
        || block_z.is_null()
        || out.is_null()
        || n > isize::MAX as usize / std::mem::size_of::<f64>()
    {
        return CS_ERR_INVALID_ARG;
    }
    // SAFETY: Caller guarantees each input buffer is valid and aligned for `n` f64 values.
    let (xs, ys, zs) = unsafe {
        (
            std::slice::from_raw_parts(block_x, n),
            std::slice::from_raw_parts(block_y, n),
            std::slice::from_raw_parts(block_z, n),
        )
    };
    let b = &bank_arc.blended[id as usize];
    for i in 0..n {
        let v = blended_compute(b, xs[i], ys[i], zs[i]);
        // SAFETY: Caller guarantees `out` is valid and aligned for `n` f64 writes; the
        // buffer may be uninitialized, so write through the raw pointer.
        unsafe { out.add(i).write(v) };
    }
    CS_OK
}

// ------------------------------------------------------------------ DivineMC worldgen math

#[inline]
fn lcg_next(seed: i64, salt: i64) -> i64 {
    let mul: i64 = 6364136223846793005;
    let inc: i64 = 1442695040888963407;
    let s: i64 = seed.wrapping_mul(seed.wrapping_mul(mul).wrapping_add(inc));
    s.wrapping_add(salt)
}

#[inline]
fn fiddle(r: i64) -> f64 {
    let bits: i64 = (r >> 24) & 1023;
    let d: f64 = bits as f64 / 1024.0;
    (d - 0.5) * 0.9
}

#[inline]
fn floor_div_12(v: i32) -> i32 {
    let q: i32 = v / 12;
    let rem: i32 = v % 12;
    if rem < 0 { q.wrapping_sub(1) } else { q }
}

/// # Safety
/// Caller must ensure `ptr` points to a readable buffer containing at least `index + 1`
/// little-endian `u16` elements (2 bytes each).
#[inline]
unsafe fn load_u16_le(ptr: *const u16, index: u64) -> u16 {
    // SAFETY: Guaranteed by caller's precondition.
    unsafe {
        let p = (ptr as *const u8).add((index as usize) * 2);
        u16::from_le_bytes([*p, *p.add(1)])
    }
}

fn biome_access_sample(seed: i64, x: i32, y: i32, z: i32) -> u32 {
    let vx: i32 = x.wrapping_sub(2);
    let vy: i32 = y.wrapping_sub(2);
    let vz: i32 = z.wrapping_sub(2);
    let qx: i32 = vx >> 2;
    let qy: i32 = vy >> 2;
    let qz: i32 = vz >> 2;
    let fx: f64 = (vx & 3) as f64 / 4.0;
    let fy: f64 = (vy & 3) as f64 / 4.0;
    let fz: f64 = (vz & 3) as f64 / 4.0;

    let mut best_idx: u32 = 0;
    let mut best_dist: f64 = 1.7976931348623157e308;
    let mut i: u32 = 0;
    while i < 8 {
        let bx: bool = (i & 4) != 0;
        let by: bool = (i & 2) != 0;
        let bz: bool = (i & 1) != 0;
        let sx: i64 = if bx { qx.wrapping_add(1) } else { qx } as i64;
        let sy: i64 = if by { qy.wrapping_add(1) } else { qy } as i64;
        let sz: i64 = if bz { qz.wrapping_add(1) } else { qz } as i64;
        let dx: f64 = if bx { fx - 1.0 } else { fx };
        let dy: f64 = if by { fy - 1.0 } else { fy };
        let dz: f64 = if bz { fz - 1.0 } else { fz };

        let mut r: i64 = lcg_next(seed, sx);
        r = lcg_next(r, sy);
        r = lcg_next(r, sz);
        r = lcg_next(r, sx);
        r = lcg_next(r, sy);
        r = lcg_next(r, sz);
        let f0: f64 = fiddle(r);
        r = lcg_next(r, seed);
        let f1: f64 = fiddle(r);
        r = lcg_next(r, seed);
        let f2: f64 = fiddle(r);

        let ex: f64 = dx + f0;
        let ey: f64 = dy + f1;
        let ez: f64 = dz + f2;
        let d: f64 = ez * ez + ey * ey + ex * ex;
        if d < best_dist {
            best_dist = d;
            best_idx = i;
        }
        i += 1;
    }
    best_idx
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_biome_access_sample(seed: i64, x: i32, y: i32, z: i32) -> u32 {
    crate::ffi_guard(0, || cs_wg_biome_access_sample_inner(seed, x, y, z))
}

fn cs_wg_biome_access_sample_inner(seed: i64, x: i32, y: i32, z: i32) -> u32 {
    biome_access_sample(seed, x, y, z)
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_biome_access_batch(
    seed: i64,
    xs: *const i32,
    ys: *const i32,
    zs: *const i32,
    out: *mut u32,
    n: u64,
) -> i32 {
    crate::ffi_guard(CS_ERR_INTERNAL, || cs_wg_biome_access_batch_inner(seed, xs, ys, zs, out, n))
}

fn cs_wg_biome_access_batch_inner(
    seed: i64,
    xs: *const i32,
    ys: *const i32,
    zs: *const i32,
    out: *mut u32,
    n: u64,
) -> i32 {
    if xs.is_null() || ys.is_null() || zs.is_null() || out.is_null() {
        return -1;
    }
    if n == 0 {
        return 0;
    }
    let Some(byte_len) = usize::try_from(n).ok().and_then(|v| v.checked_mul(4)) else {
        return -1;
    };
    if byte_len > isize::MAX as usize {
        return -1;
    }
    // SAFETY: Using byte slices avoids alignment assumptions on caller buffers; caller
    // guarantees each buffer has at least `n * 4` valid bytes.
    let (xb, yb, zb) = unsafe {
        (
            std::slice::from_raw_parts(xs as *const u8, byte_len),
            std::slice::from_raw_parts(ys as *const u8, byte_len),
            std::slice::from_raw_parts(zs as *const u8, byte_len),
        )
    };
    for (i, ((xc, yc), zc)) in xb
        .chunks_exact(4)
        .zip(yb.chunks_exact(4))
        .zip(zb.chunks_exact(4))
        .enumerate()
    {
        let x = i32::from_ne_bytes([xc[0], xc[1], xc[2], xc[3]]);
        let y = i32::from_ne_bytes([yc[0], yc[1], yc[2], yc[3]]);
        let z = i32::from_ne_bytes([zc[0], zc[1], zc[2], zc[3]]);
        let res = biome_access_sample(seed, x, y, z);
        // SAFETY: Caller guarantees `out` has `n * 4` writable bytes; it may be unaligned
        // and uninitialized, so write through the raw pointer.
        unsafe { out.add(i).write_unaligned(res) };
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_aquifer_refresh_dist(
    packed_pos: *const u16,
    res: *mut u32,
    start_x: i32,
    start_y: i32,
    start_z: i32,
    size_x: i32,
    size_z: i32,
    x: i32,
    y: i32,
    z: i32,
    packed_pos_len: usize,
) -> i32 {
    crate::ffi_guard(CS_ERR_INTERNAL, || cs_wg_aquifer_refresh_dist_inner(packed_pos, res, start_x, start_y, start_z, size_x, size_z, x, y, z, packed_pos_len))
}

fn cs_wg_aquifer_refresh_dist_inner(
    packed_pos: *const u16,
    res: *mut u32,
    start_x: i32,
    start_y: i32,
    start_z: i32,
    size_x: i32,
    size_z: i32,
    x: i32,
    y: i32,
    z: i32,
    packed_pos_len: usize,
) -> i32 {
    if packed_pos.is_null() || res.is_null() || size_x <= 0 || size_z <= 0 || packed_pos_len == 0 {
        return -1;
    }
    let gx: i32 = x.wrapping_sub(5) >> 4;
    let gy: i32 = floor_div_12(y.wrapping_add(1)).wrapping_sub(1);
    let gz: i32 = z.wrapping_sub(5) >> 4;

    let mut ps: [u32; 12] = [0; 12];
    let mut index: u32 = 12;
    let mut off_y: i32 = 0;
    while off_y <= 2 {
        let gymul: i32 = gy
            .wrapping_mul(12)
            .wrapping_add(off_y.wrapping_mul(12));
        let mut off_z: i32 = 0;
        while off_z <= 1 {
            let gzmul: i32 = (gz.wrapping_add(off_z)) << 4;
            let idx0: u32 = index.wrapping_sub(1);
            let lx: i64 = gx as i64 - start_x as i64;
            let ly: i64 = gy as i64 + off_y as i64 - start_y as i64;
            let lz: i64 = gz as i64 + off_z as i64 - start_z as i64;
            if lx < 0 || ly < 0 || lz < 0 || lx >= size_x as i64 || lz >= size_z as i64 {
                return -1;
            }
            let pos_idx0: u64 = match (ly as u64)
                .checked_mul(size_z as u64)
                .and_then(|v| v.checked_add(lz as u64))
                .and_then(|v| v.checked_mul(size_x as u64))
                .and_then(|v| v.checked_add(lx as u64))
            {
                Some(v) => v,
                None => return -1,
            };
            let pos_idx1: u64 = match pos_idx0.checked_add(1) {
                Some(v) => v,
                None => return -1,
            };
            if pos_idx1 >= packed_pos_len as u64 {
                return -1;
            }
            // SAFETY: `pos_idx0`/`pos_idx1` are bounds-checked against `packed_pos_len` above.
            let p0: u32 = unsafe { load_u16_le(packed_pos, pos_idx0) } as u32;
            let dx0: i32 = (gx << 4)
                .wrapping_add((p0 >> 8) as i32)
                .wrapping_sub(x);
            let dy0: i32 = gymul
                .wrapping_add(((p0 >> 4) & 15) as i32)
                .wrapping_sub(y);
            let dz0: i32 = gzmul.wrapping_add((p0 & 15) as i32).wrapping_sub(z);
            let d0: u32 = dx0
                .wrapping_mul(dx0)
                .wrapping_add(dy0.wrapping_mul(dy0))
                .wrapping_add(dz0.wrapping_mul(dz0)) as u32;

            let idx1: u32 = index.wrapping_sub(2);
            // SAFETY: Same bounds check as `pos_idx0` above.
            let p1: u32 = unsafe { load_u16_le(packed_pos, pos_idx1) } as u32;
            let dx1: i32 = (gx.wrapping_add(1) << 4)
                .wrapping_add((p1 >> 8) as i32)
                .wrapping_sub(x);
            let dy1: i32 = gymul
                .wrapping_add(((p1 >> 4) & 15) as i32)
                .wrapping_sub(y);
            let dz1: i32 = gzmul.wrapping_add((p1 & 15) as i32).wrapping_sub(z);
            let d1: u32 = dx1
                .wrapping_mul(dx1)
                .wrapping_add(dy1.wrapping_mul(dy1))
                .wrapping_add(dz1.wrapping_mul(dz1)) as u32;

            let slot: usize = 12u32.wrapping_sub(index) as usize;
            ps[slot] = (d0 << 20) | (idx0 << 16) | (pos_idx0 as u32);
            ps[slot + 1] = (d1 << 20) | (idx1 << 16) | (pos_idx1 as u32);
            index = index.wrapping_sub(2);
            off_z += 1;
        }
        off_y += 1;
    }

    let mut a: u32 = ps[0];
    let mut b: u32 = 0xFFFF_FFFF;
    let mut c: u32 = 0xFFFF_FFFF;
    let mut d: u32 = 0xFFFF_FFFF;
    let mut i: usize = 1;
    while i < 12 {
        let v: u32 = ps[i];
        if v <= d {
            let n1: u32 = if a > v { a } else { v };
            a = if a < v { a } else { v };
            let n2: u32 = if b > n1 { b } else { n1 };
            b = if b < n1 { b } else { n1 };
            let n3: u32 = if c > n2 { c } else { n2 };
            c = if c < n2 { c } else { n2 };
            d = if d < n3 { d } else { n3 };
        }
        i += 1;
    }

    // SAFETY: Caller guarantees `res` points to at least 4 writable `u32` elements (16 bytes);
    // it may be unaligned and uninitialized, so write through the raw pointer.
    unsafe {
        res.write_unaligned(a);
        res.add(1).write_unaligned(b);
        res.add(2).write_unaligned(c);
        res.add(3).write_unaligned(d);
    }
    0
}

#[inline]
fn load_u32_native(base: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes([
        base[offset],
        base[offset + 1],
        base[offset + 2],
        base[offset + 3],
    ])
}

#[inline]
fn load_i16_native(base: &[u8], offset: usize) -> i16 {
    i16::from_ne_bytes([base[offset], base[offset + 1]])
}

#[inline]
fn biome_node_dist(
    base: &[u8],
    node_index: u32,
    p: &[i64; 7],
) -> u64 {
    let node_off = (node_index as usize) * 32;
    let mut res: u64 = 0;
    let mut i: usize = 0;
    while i < 7 {
        let maxv: i64 = load_i16_native(base, node_off + 4 + i * 2) as i64;
        let minv: i64 = load_i16_native(base, node_off + 18 + i * 2) as i64;
        let t: i64 = p[i];
        let above: i64 = t - maxv;
        let below: i64 = minv - t;
        let d: i64 = if above > 0 {
            above
        } else if below > 0 {
            below
        } else {
            0
        };
        res += (d * d) as u64;
        i += 1;
    }
    res
}

#[unsafe(no_mangle)]
pub extern "C" fn cs_wg_biome_search_tree_calc_args(
    nodes: *const u8,
    nodes_c: u32,
    tree_depth: u32,
    p0: i16,
    p1: i16,
    p2: i16,
    p3: i16,
    p4: i16,
    p5: i16,
    p6: i16,
) -> u32 {
    crate::ffi_guard(0, || cs_wg_biome_search_tree_calc_args_inner(nodes, nodes_c, tree_depth, p0, p1, p2, p3, p4, p5, p6))
}

fn cs_wg_biome_search_tree_calc_args_inner(
    nodes: *const u8,
    nodes_c: u32,
    tree_depth: u32,
    p0: i16,
    p1: i16,
    p2: i16,
    p3: i16,
    p4: i16,
    p5: i16,
    p6: i16,
) -> u32 {
    if nodes.is_null() || nodes_c <= 1 || tree_depth == 0 {
        return 0;
    }
    let Some(total_bytes) = (nodes_c as usize).checked_mul(32) else {
        return 0;
    };
    if total_bytes > isize::MAX as usize {
        return 0;
    }
    // SAFETY: Caller guarantees `nodes` points to `nodes_c` 32-byte node records.
    let nodes = unsafe { std::slice::from_raw_parts(nodes, total_bytes) };
    let max_depth: usize = if tree_depth > 64 { 64 } else { tree_depth as usize };
    let root_state: u32 = load_u32_native(nodes, 32);
    if (root_state & 0x8000_0000) == 0 {
        return root_state & 0x3FFF_FFFF;
    }

    let p: [i64; 7] = [
        p0 as i64,
        p1 as i64,
        p2 as i64,
        p3 as i64,
        p4 as i64,
        p5 as i64,
        p6 as i64,
    ];

    let mut stack_node: [u32; 64] = [0; 64];
    let mut stack_iter: [u8; 64] = [0; 64];
    let mut top: usize = 1;
    stack_node[0] = 1;
    stack_iter[0] = 0;

    let mut best_node: u32 = 1;
    let mut best_dist: u64 = 0xFFFF_FFFF_FFFF_FFFF;

    while top > 0 {
        let cur_idx: usize = top - 1;
        let cur_node: u32 = stack_node[cur_idx];
        let iter_i: usize = stack_iter[cur_idx] as usize;
        if iter_i >= 7 {
            top -= 1;
            continue;
        }
        let child_slot: u32 = cur_node.wrapping_add(1);
        if child_slot >= nodes_c {
            top -= 1;
            continue;
        }
        let child_node: u32 = load_u32_native(
            nodes,
            (child_slot as usize) * 32 + 4 + iter_i * 4,
        );
        if child_node == 0 || child_node >= nodes_c {
            top -= 1;
            continue;
        }
        stack_iter[cur_idx] = (iter_i + 1) as u8;

        let d: u64 = biome_node_dist(nodes, child_node, &p);
        if d >= best_dist {
            continue;
        }
        let child_state: u32 = load_u32_native(nodes, (child_node as usize) * 32);
        if (child_state & 0x8000_0000) != 0 {
            if top < max_depth {
                stack_node[top] = child_node;
                stack_iter[top] = 0;
                top += 1;
            }
        } else {
            best_dist = d;
            best_node = child_node;
        }
    }
    load_u32_native(nodes, (best_node as usize) * 32) & 0x3FFF_FFFF
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_bank_blob() -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&BANK_MAGIC.to_le_bytes());
        b.extend_from_slice(&BANK_VERSION.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes()); // improved
        b.extend_from_slice(&0u32.to_le_bytes()); // perlin
        b.extend_from_slice(&0u32.to_le_bytes()); // normal
        b.extend_from_slice(&0u32.to_le_bytes()); // blended
        b
    }

    #[test]
    fn slice_eval_with_unaligned_scratch_and_flat_cache() {
        let bank_blob = empty_bank_blob();
        let bank = cs_noise_bank_create(bank_blob.as_ptr(), bank_blob.len());
        assert_ne!(bank, 0);

        // Program:
        // node 0: CONST 2.5
        // node 1: FLAT_CACHE idx=0
        // node 2: Y_CLAMPED_GRADIENT fromY=0, toY=10, fromVal=0.0, toVal=10.0
        // node 3: ADD(node 1, node 2)
        // node 4: MUL(node 0, node 3)
        let mut prog_blob = Vec::new();
        prog_blob.extend_from_slice(&PROGRAM_MAGIC.to_le_bytes());
        prog_blob.extend_from_slice(&PROGRAM_VERSION.to_le_bytes());
        prog_blob.extend_from_slice(&5u32.to_le_bytes()); // node_count
        prog_blob.extend_from_slice(&4u32.to_le_bytes()); // output
        // node 0
        prog_blob.push(OP_CONST);
        prog_blob.extend_from_slice(&2.5f64.to_le_bytes());
        // node 1
        prog_blob.push(OP_FLAT_CACHE);
        prog_blob.extend_from_slice(&0u32.to_le_bytes());
        // node 2
        prog_blob.push(OP_Y_CLAMPED_GRADIENT);
        prog_blob.extend_from_slice(&0i32.to_le_bytes());
        prog_blob.extend_from_slice(&10i32.to_le_bytes());
        prog_blob.extend_from_slice(&0.0f64.to_le_bytes());
        prog_blob.extend_from_slice(&10.0f64.to_le_bytes());
        // node 3
        prog_blob.push(OP_ADD);
        prog_blob.extend_from_slice(&1u32.to_le_bytes());
        prog_blob.extend_from_slice(&2u32.to_le_bytes());
        // node 4
        prog_blob.push(OP_MUL);
        prog_blob.extend_from_slice(&0u32.to_le_bytes());
        prog_blob.extend_from_slice(&3u32.to_le_bytes());

        let prog = cs_wg_program_create(prog_blob.as_ptr(), prog_blob.len());
        assert_ne!(prog, 0);

        let scratch_len = cs_wg_program_scratch_bytes(prog);
        assert!(scratch_len >= 5 * 16 + 8);
        // Deliberately pass a 1-byte-unaligned, uninitialized scratch pointer to exercise
        // alignment padding; output is uninitialized as well.
        let mut scratch_backing: Vec<u8> = Vec::with_capacity(scratch_len + 1);
        let flat_caches = [1.0f64, 3.0, 5.0, 7.0]; // 2x2 flat cache
        let mut out = [std::mem::MaybeUninit::<f64>::uninit(); 3];

        // block_x=4 -> quart_x=1, block_z=4 -> quart_z=1, first_noise=0 -> idx = 1*2 + 1 = 3 -> 7.0
        let rc = cs_wg_slice_eval(
            bank,
            prog,
            flat_caches.as_ptr(),
            1,
            2,
            0,
            0,
            4,
            4,
            0,
            5,
            out.as_mut_ptr().cast::<f64>(),
            3,
            scratch_backing.as_mut_ptr().wrapping_add(1),
            scratch_len,
        );
        assert_eq!(rc, CS_OK);
        // SAFETY: slice_eval wrote all 3 outputs.
        let out = out.map(|v| unsafe { v.assume_init() });
        // y=0 -> 2.5 * (7 + 0) = 17.5; y=5 -> 2.5 * (7 + 5) = 30.0; y=10 -> 2.5 * (7 + 10) = 42.5
        assert_eq!(out, [17.5, 30.0, 42.5]);

        cs_wg_program_destroy(prog);
        cs_noise_bank_destroy(bank);
    }

    #[test]
    fn aquifer_refresh_dist_bounds_checked() {
        let packed = [0u16; 12];
        let mut res = [0u32; 4];
        // Grid origin far from the sample cell: local coords go negative -> -1, no OOB read.
        let rc = cs_wg_aquifer_refresh_dist(
            packed.as_ptr(), res.as_mut_ptr(), 10, 0, 0, 2, 2, 0, 0, 0, packed.len(),
        );
        assert_eq!(rc, -1);
        // Origin matching the first cell (gx=gy=gz=-1 for x=y=z=0): in bounds -> 0.
        let rc = cs_wg_aquifer_refresh_dist(
            packed.as_ptr(), res.as_mut_ptr(), -1, -1, -1, 2, 2, 0, 0, 0, packed.len(),
        );
        assert_eq!(rc, 0);
        // Buffer too short for the far corner cell -> -1.
        let rc = cs_wg_aquifer_refresh_dist(
            packed.as_ptr(), res.as_mut_ptr(), -1, -1, -1, 2, 2, 0, 0, 0, 4,
        );
        assert_eq!(rc, -1);
    }

    #[test]
    fn biome_access_batch_matches_single() {
        let seed = 0x1234_5678_9ABC_DEF0i64;
        let xs = [0i32, -5, 17, 1024];
        let ys = [64i32, -32, 128, 0];
        let zs = [0i32, 99, -400, 77];
        let mut out = [std::mem::MaybeUninit::<u32>::uninit(); 4];
        let rc = cs_wg_biome_access_batch(
            seed,
            xs.as_ptr(),
            ys.as_ptr(),
            zs.as_ptr(),
            out.as_mut_ptr().cast::<u32>(),
            4,
        );
        assert_eq!(rc, 0);
        // SAFETY: the batch wrote all 4 outputs.
        let out = out.map(|v| unsafe { v.assume_init() });
        for i in 0..4 {
            assert_eq!(out[i], cs_wg_biome_access_sample(seed, xs[i], ys[i], zs[i]));
        }
    }

    #[test]
    fn biome_search_tree_picks_closer_leaf() {
        // 5 records of 32 bytes:
        // 0: unused
        // 1: root (branch, bit 31 set)
        // 2: root children list -> [3, 4, 0, ...]
        // 3: leaf with biome_id=10, bounds [0..10] on all 7 axes
        // 4: leaf with biome_id=20, bounds [100..110] on all 7 axes
        let mut nodes = vec![0u8; 5 * 32];
        // node 1: branch
        nodes[32..36].copy_from_slice(&0x8000_0000u32.to_ne_bytes());
        // node 2: child pointers at offset 4 and 8
        nodes[64 + 4..64 + 8].copy_from_slice(&3u32.to_ne_bytes());
        nodes[64 + 8..64 + 12].copy_from_slice(&4u32.to_ne_bytes());
        // node 3: leaf id 10, max=10, min=0
        nodes[96..100].copy_from_slice(&10u32.to_ne_bytes());
        for i in 0..7 {
            nodes[96 + 4 + i * 2..96 + 6 + i * 2].copy_from_slice(&10i16.to_ne_bytes());
            nodes[96 + 18 + i * 2..96 + 20 + i * 2].copy_from_slice(&0i16.to_ne_bytes());
        }
        // node 4: leaf id 20, max=110, min=100
        nodes[128..132].copy_from_slice(&20u32.to_ne_bytes());
        for i in 0..7 {
            nodes[128 + 4 + i * 2..128 + 6 + i * 2].copy_from_slice(&110i16.to_ne_bytes());
            nodes[128 + 18 + i * 2..128 + 20 + i * 2].copy_from_slice(&100i16.to_ne_bytes());
        }

        assert_eq!(
            cs_wg_biome_search_tree_calc_args(nodes.as_ptr(), 5, 4, 5, 5, 5, 5, 5, 5, 5),
            10
        );
        assert_eq!(
            cs_wg_biome_search_tree_calc_args(nodes.as_ptr(), 5, 4, 105, 105, 105, 105, 105, 105, 105),
            20
        );
    }
}
