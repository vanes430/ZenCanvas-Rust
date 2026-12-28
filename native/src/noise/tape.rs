#[allow(unused_imports)]
use crate::{CS_OK, CS_ERR_CORRUPT, CS_ERR_INTERNAL,
    CS_ERR_INVALID_ARG, CS_ERR_IO, CS_ERR_NOT_FOUND, CS_ERR_TOO_LARGE};
use super::*;

// ------------------------------------------------------------------ tape evaluation

pub(crate) struct EvalCtx<'a> {
    pub(crate) bank: &'a Bank,
    pub(crate) flat_caches: &'a [f64],
    pub(crate) flat_count: u32,
    pub(crate) flat_size: u32,
    pub(crate) local_x: i64,
    pub(crate) local_z: i64,
    pub(crate) block_x: i32,
    pub(crate) block_y: i32,
    pub(crate) block_z: i32,
    pub(crate) generation: u32,
    pub(crate) err: i32,
}

pub(crate) fn eval_flat_cache(ctx: &mut EvalCtx, flat_idx: u32) -> f64 {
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

pub(crate) fn eval_noise_node(ctx: &mut EvalCtx, nd: &Node) -> f64 {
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

pub(crate) fn eval_weird_scaled(ctx: &mut EvalCtx, nd: &Node, input: f64) -> f64 {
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

pub(crate) fn eval_blended_node(ctx: &mut EvalCtx, nd: &Node) -> f64 {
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

pub(crate) fn eval_tape(
    prog: &Program,
    ctx: &mut EvalCtx,
    regs: &mut [std::mem::MaybeUninit<f64>],
    stamp: &mut [u32],
    stack: &mut [std::mem::MaybeUninit<u32>],
) -> f64 {
    let nodes = &prog.nodes;
    let generation = ctx.generation;
    stack[0].write(prog.output);
    let mut sp: usize = 1;

    while sp > 0 {
        // SAFETY: Stack slots below `sp` were written by `write` before being pushed.
        let i = unsafe { *stack[sp - 1].assume_init_ref() };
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
            regs[iu].write(nd.d0);
            stamp[iu] = generation;
            sp -= 1;
        } else if op == OP_Y_CLAMPED_GRADIENT {
            let v = y_clamped_gradient(nd.i0, nd.i1, nd.d0, nd.d1, ctx.block_y);
            regs[iu].write(v);
            stamp[iu] = generation;
            sp -= 1;
        } else if op == OP_FLAT_CACHE {
            let v = eval_flat_cache(ctx, nd.a);
            if ctx.err != CS_OK {
                return 0.0;
            }
            regs[iu].write(v);
            stamp[iu] = generation;
            sp -= 1;
        } else if op == OP_BLENDED {
            let v = eval_blended_node(ctx, &nd);
            if ctx.err != CS_OK {
                return 0.0;
            }
            regs[iu].write(v);
            stamp[iu] = generation;
            sp -= 1;
        } else if op == OP_NOISE {
            let v = eval_noise_node(ctx, &nd);
            if ctx.err != CS_OK {
                return 0.0;
            }
            regs[iu].write(v);
            stamp[iu] = generation;
            sp -= 1;
        } else if op == OP_ADD {
            let au = nd.a as usize;
            let bu = nd.b as usize;
            if stamp[au] != generation {
                stack[sp].write(nd.a);
                sp += 1;
            } else if stamp[bu] != generation {
                stack[sp].write(nd.b);
                sp += 1;
            } else {
                regs[iu].write(unsafe { *regs[au].assume_init_ref() } + unsafe { *regs[bu].assume_init_ref() });
                stamp[iu] = generation;
                sp -= 1;
            }
        } else if op == OP_MUL {
            let au = nd.a as usize;
            let bu = nd.b as usize;
            if stamp[au] != generation {
                stack[sp].write(nd.a);
                sp += 1;
            } else {
                let av = unsafe { *regs[au].assume_init_ref() };
                if av == 0.0 {
                    regs[iu].write(0.0);
                    stamp[iu] = generation;
                    sp -= 1;
                } else if stamp[bu] != generation {
                    stack[sp].write(nd.b);
                    sp += 1;
                } else {
                    regs[iu].write(av * unsafe { *regs[bu].assume_init_ref() });
                    stamp[iu] = generation;
                    sp -= 1;
                }
            }
        } else if op == OP_MIN {
            let au = nd.a as usize;
            let bu = nd.b as usize;
            if stamp[au] != generation {
                stack[sp].write(nd.a);
                sp += 1;
            } else if stamp[bu] != generation {
                stack[sp].write(nd.b);
                sp += 1;
            } else {
                regs[iu].write(java_min(unsafe { *regs[au].assume_init_ref() }, unsafe { *regs[bu].assume_init_ref() }));
                stamp[iu] = generation;
                sp -= 1;
            }
        } else if op == OP_MAX {
            let au = nd.a as usize;
            let bu = nd.b as usize;
            if stamp[au] != generation {
                stack[sp].write(nd.a);
                sp += 1;
            } else if stamp[bu] != generation {
                stack[sp].write(nd.b);
                sp += 1;
            } else {
                regs[iu].write(java_max(unsafe { *regs[au].assume_init_ref() }, unsafe { *regs[bu].assume_init_ref() }));
                stamp[iu] = generation;
                sp -= 1;
            }
        } else if op == OP_MUL_IMM {
            let au = nd.a as usize;
            if stamp[au] != generation {
                stack[sp].write(nd.a);
                sp += 1;
            } else {
                regs[iu].write(unsafe { *regs[au].assume_init_ref() } * nd.d0);
                stamp[iu] = generation;
                sp -= 1;
            }
        } else if op == OP_ADD_IMM {
            let au = nd.a as usize;
            if stamp[au] != generation {
                stack[sp].write(nd.a);
                sp += 1;
            } else {
                regs[iu].write(unsafe { *regs[au].assume_init_ref() } + nd.d0);
                stamp[iu] = generation;
                sp -= 1;
            }
        } else if op == OP_CLAMP {
            let au = nd.a as usize;
            if stamp[au] != generation {
                stack[sp].write(nd.a);
                sp += 1;
            } else {
                regs[iu].write(mth_clamp(unsafe { *regs[au].assume_init_ref() }, nd.d0, nd.d1));
                stamp[iu] = generation;
                sp -= 1;
            }
        } else if op == OP_MAPPED {
            let au = nd.a as usize;
            if stamp[au] != generation {
                stack[sp].write(nd.a);
                sp += 1;
            } else {
                regs[iu].write(mapped_transform(nd.sub, unsafe { *regs[au].assume_init_ref() }));
                stamp[iu] = generation;
                sp -= 1;
            }
        } else if op == OP_RANGE_CHOICE {
            let au = nd.a as usize;
            if stamp[au] != generation {
                stack[sp].write(nd.a);
                sp += 1;
            } else {
                let av = unsafe { *regs[au].assume_init_ref() };
                let branch = if av >= nd.d0 && av < nd.d1 { nd.b } else { nd.c };
                let bu = branch as usize;
                if stamp[bu] != generation {
                    stack[sp].write(branch);
                    sp += 1;
                } else {
                    regs[iu].write(unsafe { *regs[bu].assume_init_ref() });
                    stamp[iu] = generation;
                    sp -= 1;
                }
            }
        } else if op == OP_WEIRD_SCALED {
            let au = nd.a as usize;
            if stamp[au] != generation {
                stack[sp].write(nd.a);
                sp += 1;
            } else {
                let av = unsafe { *regs[au].assume_init_ref() };
                let v = eval_weird_scaled(ctx, &nd, av);
                if ctx.err != CS_OK {
                    return 0.0;
                }
                regs[iu].write(v);
                stamp[iu] = generation;
                sp -= 1;
            }
        } else {
            ctx.err = CS_ERR_CORRUPT;
            return 0.0;
        }
    }
    // SAFETY: The output node was stamped in this generation, so its reg was written.
    unsafe { *regs[prog.output as usize].assume_init_ref() }
}

