#[allow(unused_imports)]
use crate::{CS_OK, CS_ERR_CORRUPT, CS_ERR_INTERNAL,
    CS_ERR_INVALID_ARG, CS_ERR_IO, CS_ERR_NOT_FOUND, CS_ERR_TOO_LARGE};

pub(crate) const BANK_MAGIC: u32 = 0x424E_5343;
pub(crate) const BANK_VERSION: u32 = 1;
pub(crate) const PROGRAM_MAGIC: u32 = 0x4757_5343;
pub(crate) const PROGRAM_VERSION: u32 = 1;

pub(crate) const OP_CONST: u8 = 1;
pub(crate) const OP_Y_CLAMPED_GRADIENT: u8 = 2;
pub(crate) const OP_FLAT_CACHE: u8 = 3;
pub(crate) const OP_ADD: u8 = 4;
pub(crate) const OP_MUL: u8 = 5;
pub(crate) const OP_MIN: u8 = 6;
pub(crate) const OP_MAX: u8 = 7;
pub(crate) const OP_MUL_IMM: u8 = 8;
pub(crate) const OP_ADD_IMM: u8 = 9;
pub(crate) const OP_CLAMP: u8 = 10;
pub(crate) const OP_MAPPED: u8 = 11;
pub(crate) const OP_RANGE_CHOICE: u8 = 12;
pub(crate) const OP_NOISE: u8 = 13;
pub(crate) const OP_WEIRD_SCALED: u8 = 14;
pub(crate) const OP_BLENDED: u8 = 15;

// ------------------------------------------------------------------ data model

#[derive(Clone)]
pub(crate) struct Improved {
    pub(crate) xo: f64,
    pub(crate) yo: f64,
    pub(crate) zo: f64,
    pub(crate) p: [u8; 256],
}

pub(crate) struct Perlin {
    pub(crate) lowest_freq_input_factor: f64,
    pub(crate) lowest_freq_value_factor: f64,
    pub(crate) octaves: u32,
    pub(crate) amplitudes: Vec<f64>,
    pub(crate) levels: Vec<Option<Improved>>,
}

pub(crate) struct Normal {
    pub(crate) value_factor: f64,
    pub(crate) first: Perlin,
    pub(crate) second: Perlin,
}

pub(crate) struct Blended {
    pub(crate) xz_multiplier: f64,
    pub(crate) y_multiplier: f64,
    pub(crate) xz_factor: f64,
    pub(crate) y_factor: f64,
    pub(crate) smear_scale_multiplier: f64,
    pub(crate) min_limit: Perlin,
    pub(crate) max_limit: Perlin,
    pub(crate) main: Perlin,
}

#[allow(dead_code)] // improved/perlin are only read by the experimental batch exports
pub(crate) struct Bank {
    pub(crate) improved: Vec<Improved>,
    pub(crate) perlin: Vec<Perlin>,
    pub(crate) normal: Vec<Normal>,
    pub(crate) blended: Vec<Blended>,
}

#[derive(Clone, Copy)]
pub(crate) struct Node {
    pub(crate) op: u8,
    pub(crate) sub: u8,
    pub(crate) a: u32,
    pub(crate) b: u32,
    pub(crate) c: u32,
    pub(crate) i0: i32,
    pub(crate) i1: i32,
    pub(crate) d0: f64,
    pub(crate) d1: f64,
}

pub(crate) struct Program {
    pub(crate) nodes: Vec<Node>,
    pub(crate) output: u32,
    pub(crate) scratch_bytes: u64,
}

// ------------------------------------------------------------------ blob reader

pub(crate) struct Reader<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Reader { data, pos: 0 }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    pub(crate) fn rd_u8(&mut self) -> Option<u8> {
        if self.remaining() < 1 {
            return None;
        }
        let v = self.data[self.pos];
        self.pos += 1;
        Some(v)
    }

    pub(crate) fn rd_u32(&mut self) -> Option<u32> {
        if self.remaining() < 4 {
            return None;
        }
        let b = &self.data[self.pos..self.pos + 4];
        self.pos += 4;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(crate) fn rd_i32(&mut self) -> Option<i32> {
        Some(self.rd_u32()? as i32)
    }

    pub(crate) fn rd_f64(&mut self) -> Option<f64> {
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

pub(crate) fn parse_improved(r: &mut Reader) -> Option<Improved> {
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

pub(crate) fn parse_perlin(r: &mut Reader, min_octaves: u32) -> Option<Perlin> {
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

pub(crate) fn parse_normal(r: &mut Reader) -> Option<Normal> {
    let value_factor = r.rd_f64()?;
    let first = parse_perlin(r, 0)?;
    let second = parse_perlin(r, 0)?;
    Some(Normal { value_factor, first, second })
}

pub(crate) fn parse_blended(r: &mut Reader) -> Option<Blended> {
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

pub(crate) fn parse_bank(blob: &[u8]) -> Option<Bank> {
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

pub(crate) fn empty_node(op: u8) -> Node {
    Node { op, sub: 0, a: 0, b: 0, c: 0, i0: 0, i1: 0, d0: 0.0, d1: 0.0 }
}

pub(crate) fn parse_node(r: &mut Reader, i: u32) -> Option<Node> {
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

pub(crate) fn parse_program(blob: &[u8]) -> Option<Program> {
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

