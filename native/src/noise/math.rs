#[allow(unused_imports)]
use crate::{CS_OK, CS_ERR_CORRUPT, CS_ERR_INTERNAL,
    CS_ERR_INVALID_ARG, CS_ERR_IO, CS_ERR_NOT_FOUND, CS_ERR_TOO_LARGE};
use super::*;

pub(crate) const JAVA_INT_MAX: i32 = 2147483647;
pub(crate) const JAVA_INT_MIN: i32 = -2147483648;
pub(crate) const JAVA_LONG_MAX: i64 = 9223372036854775807;
pub(crate) const JAVA_LONG_MIN: i64 = -9223372036854775808;

// ------------------------------------------------------------------ Java math helpers

#[inline]
pub(crate) fn signbit(x: f64) -> bool {
    (x.to_bits() & 0x8000_0000_0000_0000) != 0
}

pub(crate) const NEG_ZERO: f64 = -0.0;

/// Java Math.min(double, double): NaN propagation and signed-zero ordering.
#[inline]
pub(crate) fn java_min(a: f64, b: f64) -> f64 {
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
pub(crate) fn java_max(a: f64, b: f64) -> f64 {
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
pub(crate) fn mth_clamp(value: f64, min: f64, max: f64) -> f64 {
    if value < min { min } else { java_min(value, max) }
}

/// Java Mth.lerp(double alpha, double p0, double p1).
#[inline]
pub(crate) fn mth_lerp(alpha: f64, p0: f64, p1: f64) -> f64 {
    p0 + alpha * (p1 - p0)
}

/// Java Mth.clampedLerp(double factor, double min, double max).
#[inline]
pub(crate) fn mth_clamped_lerp(factor: f64, min: f64, max: f64) -> f64 {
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
pub(crate) fn java_d2i(v: f64) -> i32 {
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
pub(crate) fn java_d2l(v: f64) -> i64 {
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
pub(crate) fn lfloor(v: f64) -> i64 {
    java_d2l(v.floor())
}

/// PerlinNoise.wrap(double).
#[inline]
pub(crate) fn wrap(x: f64) -> f64 {
    let scale: f64 = 3.3554432e7;
    x - lfloor(x / scale + 0.5) as f64 * scale
}

/// The C literal `(double)1.0E-7F`.
#[inline]
pub(crate) fn y_fudge_epsilon() -> f64 {
    let e: f32 = 1.0e-7;
    e as f64
}

pub(crate) const FLAT_SIMPLEX_GRAD: [f64; 64] = [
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
pub(crate) fn improved_p(imp: &Improved, idx: usize) -> u32 {
    imp.p[idx] as u32
}

pub(crate) fn sample_and_lerp(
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

pub(crate) fn improved_noise(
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

pub(crate) fn perlin_get_value(p: &Perlin, x: f64, y: f64, z: f64) -> f64 {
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
pub(crate) fn perlin_get_octave(p: &Perlin, i: usize) -> Option<&Improved> {
    let octaves = p.octaves as usize;
    if i >= octaves {
        return None;
    }
    let idx = octaves - 1 - i;
    p.levels[idx].as_ref()
}

pub(crate) fn normal_get_value(n: &Normal, x: f64, y: f64, z: f64) -> f64 {
    let x2 = x * 1.0181268882175227;
    let y2 = y * 1.0181268882175227;
    let z2 = z * 1.0181268882175227;
    let first = perlin_get_value(&n.first, x, y, z);
    let second = perlin_get_value(&n.second, x2, y2, z2);
    (first + second) * n.value_factor
}

pub(crate) fn blended_compute(b: &Blended, block_x: f64, block_y: f64, block_z: f64) -> f64 {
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

pub(crate) fn y_clamped_gradient(from_y: i32, to_y: i32, from_value: f64, to_value: f64, block_y: i32) -> f64 {
    let value = block_y as f64;
    let from_min = from_y as f64;
    let from_max = to_y as f64;
    let factor = (value - from_min) / (from_max - from_min);
    mth_clamped_lerp(factor, from_value, to_value)
}

pub(crate) fn mapped_transform(subtype: u8, input: f64) -> f64 {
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

pub(crate) fn rarity(rarity_type: u32, rarity_factor: f64) -> f64 {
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

