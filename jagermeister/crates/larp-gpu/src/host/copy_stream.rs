//! Bypass the copy-span planner when uploads are already disjoint.

use super::{CopySpan, Reuse, copy_spans_into};

pub(super) struct Upload {
    pub(super) to: usize,
    pub(super) from: usize,
    pub(super) at: u64,
    pub(super) offset: u64,
    pub(super) len: u64,
    pub(super) class: usize,
}

pub(super) enum Plan {
    Direct(usize),
    Spans,
}

/// Accept uploads in any destination interleaving when every destination's
/// ranges are non-zero, non-overlapping, and in ascending offset order.
/// Keeps a 1-entry cache for grouped runs, an 8-entry stack table for small
/// destination counts, and spills to a reusable `FastMap` beyond 8 destinations.
fn direct(n: usize, upload: &impl Fn(usize) -> Upload) -> bool {
    thread_local! {
        static OVERFLOW: std::cell::RefCell<super::FastMap<usize, u64>> =
            std::cell::RefCell::new(super::FastMap::default());
    }
    OVERFLOW.with(|cell| {
        let mut overflow_buf = cell.borrow_mut();
        overflow_buf.reuse();
        let mut overflow_active = false;
        let mut prev: Option<(usize, u64)> = None;
        let mut inline = [(0usize, 0u64); 8];
        let mut used = 0usize;

        for index in 0..n {
            let c = upload(index);
            let Some(end) = c.at.checked_add(c.len) else { return false };
            if c.len == 0 {
                return false;
            }
            if let Some((pto, pend)) = prev {
                if pto == c.to {
                    if c.at < pend {
                        return false;
                    }
                    prev = Some((c.to, end));
                    continue;
                }
                if overflow_active {
                    overflow_buf.insert(pto, pend);
                } else if let Some((_, last)) = inline[..used].iter_mut().find(|(to, _)| *to == pto) {
                    *last = pend;
                } else if used < inline.len() {
                    inline[used] = (pto, pend);
                    used += 1;
                } else {
                    overflow_buf.reserve(used + 2);
                    for &(to, last) in &inline[..used] {
                        overflow_buf.insert(to, last);
                    }
                    overflow_buf.insert(pto, pend);
                    overflow_active = true;
                }
            }
            let prev_end = if overflow_active {
                overflow_buf.get(&c.to).copied()
            } else {
                inline[..used].iter().find(|(to, _)| *to == c.to).map(|&(_, last)| last)
            };
            if prev_end.is_some_and(|last| c.at < last) {
                return false;
            }
            prev = Some((c.to, end));
        }
        true
    })
}

pub(super) fn prepare_into(
    n: usize,
    upload: impl Fn(usize) -> Upload,
    spans: &mut Vec<CopySpan>,
) -> Plan {
    if direct(n, &upload) {
        spans.clear();
        Plan::Direct(n)
    } else {
        copy_spans_into(
            (0..n).map(|i| {
                let c = upload(i);
                (c.to, c.at, c.len)
            }),
            spans,
        );
        Plan::Spans
    }
}

#[cfg(test)]
fn prepare(n: usize, upload: impl Fn(usize) -> Upload, spans: &mut Vec<CopySpan>) -> Plan {
    prepare_into(n, upload, spans)
}

impl Plan {
    pub(super) fn is_empty(&self, spans: &[CopySpan]) -> bool {
        match self {
            Self::Direct(n) => *n == 0,
            Self::Spans => spans.is_empty(),
        }
    }

    /// Emit (upload index, destination offset, source offset, length).
    pub(super) fn emit(
        &self,
        spans: &[CopySpan],
        upload: impl Fn(usize) -> Upload,
        copy: impl FnMut(usize, u64, u64, u64),
    ) {
        match self {
            Self::Direct(n) => emit(
                (0..*n).map(|i| (i, upload(i))),
                copy,
            ),
            Self::Spans => emit(
                spans.iter().map(|span| {
                    let mut c = upload(span.copy);
                    c.offset += span.from - c.at;
                    c.at = span.from;
                    c.len = span.to - span.from;
                    (span.copy, c)
                }),
                copy,
            ),
        }
    }
}

fn emit(
    mut uploads: impl Iterator<Item = (usize, Upload)>,
    mut copy: impl FnMut(usize, u64, u64, u64),
) {
    let Some((mut first, mut current)) = uploads.next() else { return };
    for (index, next) in uploads {
        if (current.to, current.from, current.class) == (next.to, next.from, next.class)
            && current.at.checked_add(current.len) == Some(next.at)
            && current.offset.checked_add(current.len) == Some(next.offset)
            && let Some(length) = current.len.checked_add(next.len)
        {
            current.len = length;
        } else {
            copy(first, current.at, current.offset, current.len);
            first = index;
            current = next;
        }
    }
    copy(first, current.at, current.offset, current.len);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_uploads_fold_only_matching_adjacent_ranges() {
        let info = |index| Upload {
            to: 0,
            from: 1,
            at: (index * 4) as u64,
            offset: (index * 4) as u64,
            len: 4,
            class: usize::from(index == 2),
        };
        let mut spans = Vec::new();
        let plan = prepare(3, info, &mut spans);
        assert!(matches!(plan, Plan::Direct(3)));
        let mut sent = Vec::new();
        plan.emit(&spans, info, |index, at, offset, len| sent.push((index, at, offset, len)));
        assert_eq!(sent, [(0, 0, 0, 8), (2, 8, 8, 4)]);
    }

    #[test]
    fn interleaved_uploads_need_disjoint_preordered_destinations() {
        let info = |index: usize| Upload {
            to: index % 2,
            from: 2,
            at: (index / 2 * 4) as u64,
            offset: (index * 4) as u64,
            len: 4,
            class: 0,
        };
        let mut spans = Vec::new();
        assert!(matches!(prepare(16, info, &mut spans), Plan::Direct(16)));
        let overlapping = |index| {
            let mut c = info(index);
            if index == 14 {
                c.at -= 2;
            }
            c
        };
        let plan = prepare(16, overlapping, &mut spans);
        assert!(matches!(plan, Plan::Spans));
        let mut sent = Vec::new();
        plan.emit(&spans, overlapping, |index, at, offset, len| {
            if index == 12 || index == 14 {
                sent.push((index, at, offset, len));
            }
        });
        assert_eq!(sent, [(12, 24, 48, 2), (14, 26, 56, 4)]);
    }

    #[test]
    fn many_destinations_without_overlaps_use_direct_plan() {
        // 16 distinct destinations interleaved, two ascending ranges each (32 uploads total).
        let uploads: Vec<Upload> = (0..32)
            .map(|i| Upload {
                to: 100 + (i % 16),
                from: 1,
                at: (i / 16 * 16) as u64,
                offset: (i * 8) as u64,
                len: 8,
                class: 0,
            })
            .collect();
        let info = |index: usize| Upload {
            to: uploads[index].to,
            from: uploads[index].from,
            at: uploads[index].at,
            offset: uploads[index].offset,
            len: uploads[index].len,
            class: uploads[index].class,
        };
        let mut spans = Vec::new();
        let plan = prepare(uploads.len(), info, &mut spans);
        assert!(matches!(plan, Plan::Direct(32)));
        let mut sent = Vec::new();
        plan.emit(&spans, info, |index, at, offset, len| sent.push((index, at, offset, len)));
        assert_eq!(sent.len(), 32);
        for (i, &(index, at, offset, len)) in sent.iter().enumerate() {
            assert_eq!((index, at, offset, len), (i, uploads[i].at, uploads[i].offset, uploads[i].len));
        }

        // 12 distinct destinations in descending destination order (1 copy each).
        let desc = |index: usize| Upload {
            to: 200 - index,
            from: 1,
            at: 0,
            offset: (index * 16) as u64,
            len: 16,
            class: 0,
        };
        assert!(matches!(prepare(12, desc, &mut spans), Plan::Direct(12)));
    }

    #[test]
    fn many_destinations_with_overlap_or_out_of_order_fall_back_to_spans() {
        // 12 distinct destinations interleaved; destination 11 overlaps its first copy.
        let overlapping = |index: usize| {
            let dst = index % 12;
            let round = index / 12;
            let at = if dst == 11 && round == 1 { 4 } else { (round * 16) as u64 };
            Upload {
                to: dst,
                from: 1,
                at,
                offset: (index * 16) as u64,
                len: 16,
                class: 0,
            }
        };
        let mut spans = Vec::new();
        let plan = prepare(24, overlapping, &mut spans);
        assert!(matches!(plan, Plan::Spans));
        let mut dst11 = Vec::new();
        plan.emit(&spans, overlapping, |index, at, offset, len| {
            if overlapping(index).to == 11 {
                dst11.push((index, at, offset, len));
            }
        });
        // Copy 11 wrote [0, 16) at offset 11*16=176; copy 23 overwrote [4, 20) at offset 23*16=368.
        assert_eq!(dst11, [(11, 0, 176, 4), (23, 4, 368, 16)]);

        // 12 distinct destinations where destination 10 has descending offsets (out-of-order, non-overlapping).
        let out_of_order = |index: usize| {
            let dst = index % 12;
            let round = index / 12;
            let at = if dst == 10 {
                if round == 0 { 32 } else { 0 }
            } else {
                (round * 32) as u64
            };
            Upload {
                to: dst,
                from: 1,
                at,
                offset: (index * 16) as u64,
                len: 16,
                class: 0,
            }
        };
        let plan = prepare(24, out_of_order, &mut spans);
        assert!(matches!(plan, Plan::Spans));
        let mut dst10 = Vec::new();
        plan.emit(&spans, out_of_order, |index, at, offset, len| {
            if out_of_order(index).to == 10 {
                dst10.push((index, at, offset, len));
            }
        });
        assert_eq!(dst10, [(22, 0, 22 * 16, 16), (10, 32, 10 * 16, 16)]);
    }
}
