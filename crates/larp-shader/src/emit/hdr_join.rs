//! Composite shader sanitization sites (`finite_composite`: HDR bloom / grading inputs).

use crate::gfx10::{Fields, NULL, Operand};
use crate::ir::{Inst, Program, Reg, Value};
use std::collections::HashMap;

type Place = (usize, usize);

#[derive(Clone, Copy, Default)]
pub(super) struct Sites {
    pub bloom: Option<Place>,
    pub finite_adds: Option<[Place; 3]>,
}

pub(super) fn finite_composite(hash: u64) -> bool {
    matches!(hash, 0x6318_f669_e4f1_7d65 | 0x7c64_9c42_2f62_08e4)
}

pub(super) fn sites(p: &Program, hash: u64) -> Sites {
    if !finite_composite(hash) {
        return Sites::default();
    }

    let code = Code::new(p);
    let mut sites = Sites::default();
    if let Ok(adds) = find_finite_adds(&code) {
        sites.finite_adds = Some(adds);
    }
    sites.bloom = unique(code.insts().filter_map(|(b, i, inst, _)| {
        let Fields::Image {
            rsrc,
            dim: 1,
            dmask,
            ..
        } = inst.fields
        else {
            return None;
        };
        (inst.name() == "image_sample"
            && dmask & 7 == 7
            && descriptor(&code, inst, scalar(rsrc)?, 0x4e0).is_some())
        .then_some((b, i))
    }));
    sites
}

struct Code<'a> {
    p: &'a Program,
    text: Vec<Vec<String>>,
    defs: HashMap<Value, Place>,
    idoms: Vec<usize>,
}

impl<'a> Code<'a> {
    fn new(p: &'a Program) -> Self {
        let order = crate::ir::reverse_postorder(&p.blocks);
        let mut index = vec![usize::MAX; p.blocks.len()];
        for (i, &b) in order.iter().enumerate() {
            index[b] = i;
        }
        let text = p
            .blocks
            .iter()
            .map(|b| b.insts.iter().map(|i| i.machine.text(p.wave64)).collect())
            .collect();
        let defs = p
            .blocks
            .iter()
            .enumerate()
            .flat_map(|(b, block)| {
                block.insts.iter().enumerate().flat_map(move |(i, inst)| {
                    inst.writes.iter().map(move |&(_, value)| (value, (b, i)))
                })
            })
            .collect();
        Self {
            p,
            text,
            defs,
            idoms: crate::ir::idoms(&p.blocks, &order, &index),
        }
    }

    fn insts(&self) -> impl Iterator<Item = (usize, usize, &'a Inst, &str)> {
        self.p
            .blocks
            .iter()
            .zip(&self.text)
            .enumerate()
            .flat_map(|(b, (block, text))| {
                block
                    .insts
                    .iter()
                    .zip(text)
                    .enumerate()
                    .map(move |(i, (inst, t))| (b, i, inst, t.as_str()))
            })
    }
}

fn unique<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let first = items.next()?;
    items.next().is_none().then_some(first)
}

fn scalar(op: Operand) -> Option<u8> {
    match op {
        Operand::Scalar { code, .. } => Some(code),
        _ => None,
    }
}

fn s_load(inst: &Inst, name: &str, byte: i32) -> Option<(u8, u8)> {
    let Fields::Smem {
        base,
        data: Some(data),
        offset,
        soffset,
        ..
    } = inst.fields
    else {
        return None;
    };
    if inst.name() == name && offset == byte && scalar(soffset) == Some(NULL) {
        Some((scalar(base)?, scalar(data)?))
    } else {
        None
    }
}

/// All four descriptor dwords must come from the same table load.
fn descriptor(code: &Code, inst: &Inst, base: u8, byte: i32) -> Option<[Value; 2]> {
    let &(b, i) = code.defs.get(&inst.read(Reg::S(base))?)?;
    let load = &code.p.blocks[b].insts[i];
    let (table, dest) =
        s_load(load, "s_load_dwordx4", byte).or_else(|| s_load(load, "s_load_dwordx8", byte))?;
    for n in 0..4 {
        if inst.read(Reg::S(base + n))? != load.write(Reg::S(dest + n))? {
            return None;
        }
    }
    Some([load.read(Reg::S(table))?, load.read(Reg::S(table + 1))?])
}

fn operands(text: &str) -> Vec<&str> {
    text.split_once(' ').map_or_else(Vec::new, |(_, o)| {
        o.split(", ")
            .map(|x| x.split(' ').next().unwrap_or(""))
            .collect()
    })
}

fn vreg(x: &str) -> Option<u8> {
    x.strip_prefix('v').and_then(|n| n.parse().ok())
}

/// The value `inst` reads from VGPR `r`.
fn read(inst: &Inst, r: u8) -> Option<Value> {
    inst.read(Reg::V(r))
}

/// Find the three dominating `v_add_f32 d, lit(0x3b4b7e21), s` instructions feeding the
/// composite grading LUT sample (`image_sample_lz` 3-D preceded by three `v_mul_legacy_f32`
/// by 14.0).
fn find_finite_adds(code: &Code) -> Result<[Place; 3], &'static str> {
    let p = code.p;
    let mut found = None;
    let mut scaled = Vec::with_capacity(3);
    for (b, texts) in code.text.iter().enumerate() {
        scaled.clear();
        for (i, t) in texts.iter().enumerate() {
            let inst = &p.blocks[b].insts[i];
            if inst.name() == "v_mul_legacy_f32" {
                let a = operands(t);
                if a.len() == 3 && a[1] == "lit(0x41600000)" {
                    let d = vreg(a[0]).ok_or("grading scale destination is not a register")?;
                    scaled.push(
                        inst.write(Reg::V(d))
                            .ok_or("grading scale is not written")?,
                    );
                }
            }
            if let Fields::Image { dim, .. } = inst.fields {
                if inst.name() == "image_sample_lz" && dim == 2 && scaled.len() == 3 {
                    if found.is_some() {
                        return Err("expected one grading LUT sample");
                    }
                    found = Some((b, i));
                }
                scaled.clear();
            }
        }
    }
    let (sb, si) = found.ok_or("no sample of the grading LUT's shape")?;
    let mut adds = Vec::with_capacity(3);
    let mut dominators = vec![sb];
    while let Some(&last) = dominators.last() {
        let parent = code.idoms[last];
        if parent == last || parent == usize::MAX {
            break;
        }
        dominators.push(parent);
    }
    for b in dominators.into_iter().rev() {
        let end = if b == sb { si } else { code.text[b].len() };
        for (i, t) in code.text[b][..end].iter().enumerate() {
            let a = operands(t);
            if t.starts_with("v_add_f32 ") && a.len() == 3 && a[1] == "lit(0x3b4b7e21)" {
                let inst = &p.blocks[b].insts[i];
                if vreg(a[2]).and_then(|r| read(inst, r)).is_some() {
                    adds.push((b, i));
                }
            }
        }
    }
    let [r, b, g] = adds[..] else {
        return Err("expected three dominating ungraded inputs");
    };
    Ok([r, g, b])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finite_composite_hashes_match() {
        assert!(finite_composite(0x6318_f669_e4f1_7d65));
        assert!(finite_composite(0x7c64_9c42_2f62_08e4));
        assert!(!finite_composite(0x0416_2eae_d327_d750));
    }
}
