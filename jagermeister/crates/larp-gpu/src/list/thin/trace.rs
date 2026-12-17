//! Optional LARP_THIN_TRACE_MS diagnostics. Only the last recording to finish
//! is summarized. Its lifetime can begin well before the submission.

use super::{Recording, held};
use smallvec::SmallVec;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

const CAPACITY: usize = 64;
const TOP_OPS: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct OpCost {
    pub code: u64,
    pub calls: u32,
    pub total_ns: u64,
    pub max_ns: u32,
    pub over_1ms: u32,
}

#[derive(Clone, Default)]
pub(super) struct OpProfile {
    ops: SmallVec<[OpCost; 16]>,
}

impl OpProfile {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn record(&mut self, code: u64, elapsed: Duration) {
        let ns = elapsed.as_nanos().min(u64::MAX as u128) as u64;
        let max_ns = ns.min(u32::MAX as u64) as u32;
        let over_1ms = u32::from(ns >= 1_000_000);
        if let Some(entry) = self.ops.iter_mut().find(|entry| entry.code == code) {
            entry.calls = entry.calls.saturating_add(1);
            entry.total_ns = entry.total_ns.saturating_add(ns);
            entry.max_ns = entry.max_ns.max(max_ns);
            entry.over_1ms = entry.over_1ms.saturating_add(over_1ms);
        } else {
            self.ops.push(OpCost {
                code,
                calls: 1,
                total_ns: ns,
                max_ns,
                over_1ms,
            });
        }
    }
}

#[cfg(windows)]
fn thread_cycles() -> Option<u64> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Threading::GetCurrentThread;

    // The windows-sys binding needs the separate WindowsProgramming feature.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryThreadCycleTime(thread: HANDLE, cycles: *mut u64) -> i32;
    }
    let mut cycles = 0;
    // SAFETY: the pseudo-handle is valid on this thread and the output is
    // writable for the duration of the synchronous query.
    let ok = unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut cycles) };
    (ok != 0).then_some(cycles)
}

#[cfg(not(windows))]
fn thread_cycles() -> Option<u64> {
    None
}

pub(super) struct Start {
    at: Instant,
    cycles: Option<u64>,
}

impl Start {
    pub(super) fn now() -> Self {
        let cycles = thread_cycles();
        Self { at: Instant::now(), cycles }
    }

    pub(super) fn finish(self, calls: u64, closed: bool, worker: bool, ops: OpProfile) -> ChunkSample {
        let duration = self.at.elapsed();
        let cycles = self.cycles.and_then(|before| thread_cycles()?.checked_sub(before));
        ChunkSample {
            chunk: Chunk { start: self.at, duration, calls, closed, worker, tid: crate::host::thread_id(), cycles },
            ops,
        }
    }
}

pub(super) struct ChunkSample {
    pub(super) chunk: Chunk,
    pub(super) ops: OpProfile,
}

#[derive(Clone, Copy)]
pub(super) struct Chunk {
    start: Instant,
    duration: Duration,
    calls: u64,
    closed: bool,
    worker: bool,
    tid: u32,
    cycles: Option<u64>,
}

#[derive(Clone, Default)]
pub(super) struct RecordingTrace {
    pub(super) queued: Option<Instant>,
    pub(super) handoffs: usize,
    kind: u32,
    finished: Option<Instant>,
    queue_us: u64,
    translate_us: u64,
    longest_chunk_us: u64,
    longest_chunk_index: usize,
    ops: SmallVec<[OpCost; TOP_OPS]>,
    // Inline in the optional Arc. Overwrite the oldest entry so CLOSE and
    // the tail of a long recording are always available.
    history: SmallVec<[Chunk; CAPACITY]>,
    overflow: usize,
    dropped_until: Option<Instant>,
}

pub(super) fn last_done(slots: &[Option<Arc<Recording>>], submit: Instant) -> Option<Arc<RecordingTrace>> {
    slots.iter().flatten().filter_map(|r| {
        let inner = held(&r.inner);
        let t = inner.trace.as_ref()?;
        (t.finished? >= submit).then(|| Arc::clone(t))
    }).max_by_key(|t| t.finished)
}

impl RecordingTrace {
    pub(super) fn new(kind: u32) -> Self {
        Self { kind, ..Self::default() }
    }

    pub(super) fn resume(&mut self, now: Instant) {
        if let Some(queued) = self.queued.take() {
            self.queue_us += now.saturating_duration_since(queued).as_micros() as u64;
        }
    }

    fn merge_ops(&mut self, ops: &[OpCost]) {
        for &op in ops {
            if let Some(existing) = self.ops.iter_mut().find(|entry| entry.code == op.code) {
                existing.calls = existing.calls.saturating_add(op.calls);
                existing.total_ns = existing.total_ns.saturating_add(op.total_ns);
                existing.max_ns = existing.max_ns.max(op.max_ns);
                existing.over_1ms = existing.over_1ms.saturating_add(op.over_1ms);
            } else if self.ops.len() < TOP_OPS {
                self.ops.push(op);
            } else if let Some((min_idx, min_entry)) = self
                .ops
                .iter()
                .enumerate()
                .min_by_key(|(_, entry)| (entry.total_ns, entry.max_ns))
                && (op.total_ns, op.max_ns) > (min_entry.total_ns, min_entry.max_ns)
            {
                self.ops[min_idx] = op;
            }
        }
        self.ops.sort_by(|a, b| {
            (b.total_ns, b.max_ns)
                .cmp(&(a.total_ns, a.max_ns))
                .then_with(|| a.code.cmp(&b.code))
        });
    }

    pub(super) fn chunk(&mut self, sample: ChunkSample) {
        let chunk = sample.chunk;
        let chunk_index = self.overflow + self.history.len();
        let us = chunk.duration.as_micros() as u64;
        self.translate_us += us;
        if chunk_index == 0 || us > self.longest_chunk_us {
            self.longest_chunk_us = us;
            self.longest_chunk_index = chunk_index;
        }
        self.merge_ops(&sample.ops.ops);
        if self.history.len() < CAPACITY {
            self.history.push(chunk);
        } else {
            let old = std::mem::replace(&mut self.history[self.overflow % CAPACITY], chunk);
            self.dropped_until = Some(old.start + old.duration);
            self.overflow += 1;
        }
        if chunk.closed {
            // Includes the return to the recording lock after translating CLOSE.
            self.finished = Some(Instant::now());
        }
    }

    fn chunks(&self) -> impl Iterator<Item = &Chunk> {
        let (newer, older) = self.history.split_at(self.overflow % CAPACITY);
        older.iter().chain(newer)
    }

    fn window(&self, submit: Instant, finished: Instant) -> Window {
        // Only one translator owns this recording at a time. Its intervals
        // are ordered and disjoint. Clip before rounding to microseconds.
        let mut cursor = self.dropped_until.unwrap_or(submit).clamp(submit, finished);
        let mut w = Window { unknown: cursor - submit, ..Window::default() };
        for c in self.chunks() {
            let start = c.start.max(cursor);
            let end = (c.start + c.duration).min(finished);
            if start >= end {
                continue;
            }
            let overlap = end - start;
            if w.translate.is_zero() {
                w.leading = start - cursor;
            } else {
                w.inter_chunk += start - cursor;
            }
            w.translate += overlap;
            if c.closed {
                // This chunk can contain earlier calls in addition to CLOSE.
                w.close_chunk += overlap;
            }
            // Thread cycles are counts, not elapsed time. There is no way
            // to assign them or individual calls to a fraction of a chunk.
            if overlap == c.duration {
                w.full_chunks += 1;
                w.full_calls += c.calls;
                if let Some(cycles) = c.cycles {
                    w.cycle_samples += 1;
                    w.full_cycles += cycles;
                }
            } else {
                w.partial_chunks += 1;
            }
            cursor = end;
        }
        w.trailing = finished - cursor;
        w
    }

    pub(super) fn report(&self, submit: Instant) {
        let Some(finished) = self.finished else { return };
        let w = self.window(submit, finished);
        tracing::info!(
            finished_after_submit_us = (finished - submit).as_micros() as u64,
            queue_us = self.queue_us,
            translate_us = self.translate_us,
            longest_chunk_us = self.longest_chunk_us,
            chunk_index = self.longest_chunk_index,
            kind = self.kind,
            top_ops = %TopOps(&self.ops),
            handoffs = self.handoffs,
            chunks = self.overflow + self.history.len(),
            "deferred lists: lifetime of the last recording to finish in this batch"
        );
        tracing::info!(
            translate_overlap_us = w.translate.as_micros() as u64,
            close_chunk_overlap_us = w.close_chunk.as_micros() as u64,
            uncovered_us = (w.leading + w.inter_chunk + w.trailing).as_micros() as u64,
            leading_us = w.leading.as_micros() as u64,
            inter_chunk_us = w.inter_chunk.as_micros() as u64,
            trailing_us = w.trailing.as_micros() as u64,
            overflow_chunks = self.overflow,
            unknown_us = w.unknown.as_micros() as u64,
            full_chunks = w.full_chunks,
            partial_chunks = w.partial_chunks,
            full_calls = w.full_calls,
            full_cycles = w.full_cycles,
            cycle_samples = w.cycle_samples,
            timeline = %Timeline(self, submit),
            "deferred lists: last recording during submission (start_ns,duration_ns,calls,close,tid,worker,whole_chunk_cycles)"
        );
    }
}

#[derive(Default)]
struct Window {
    translate: Duration,
    close_chunk: Duration,
    leading: Duration,
    inter_chunk: Duration,
    trailing: Duration,
    unknown: Duration,
    full_chunks: usize,
    partial_chunks: usize,
    full_calls: u64,
    full_cycles: u64,
    cycle_samples: usize,
}

struct TopOps<'a>(&'a [OpCost]);

impl fmt::Display for TopOps<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_str("-");
        }
        for (i, op) in self.0.iter().enumerate() {
            if i != 0 {
                f.write_str(";")?;
            }
            let name = super::op_name(op.code);
            if name == "UNKNOWN" {
                write!(
                    f,
                    "0x{:x}:count={},total_us={},max_us={},over_1ms={}",
                    op.code,
                    op.calls,
                    op.total_ns / 1000,
                    op.max_ns / 1000,
                    op.over_1ms
                )?;
            } else {
                write!(
                    f,
                    "{name}:count={},total_us={},max_us={},over_1ms={}",
                    op.calls,
                    op.total_ns / 1000,
                    op.max_ns / 1000,
                    op.over_1ms
                )?;
            }
        }
        Ok(())
    }
}

// Signed offsets from submission. Each row describes the *whole* chunk,
// even when it straddles the start of the window.
struct Timeline<'a>(&'a RecordingTrace, Instant);

impl fmt::Display for Timeline<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, c) in self.0.chunks().enumerate() {
            if i != 0 {
                f.write_str(";")?;
            }
            let offset = c.start.saturating_duration_since(self.1).as_nanos() as i128
                - self.1.saturating_duration_since(c.start).as_nanos() as i128;
            write!(f, "{offset},{},{},{},{},{},", c.duration.as_nanos(), c.calls,
                u8::from(c.closed), c.tid, u8::from(c.worker))?;
            match c.cycles {
                Some(n) => write!(f, "{n}")?,
                None => f.write_str("-")?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn us(n: u64) -> Duration {
        Duration::from_micros(n)
    }

    fn sample(start: Instant, duration: Duration, closed: bool) -> ChunkSample {
        ChunkSample {
            chunk: Chunk { start, duration, calls: 7, closed, worker: true, tid: 23, cycles: Some(50) },
            ops: OpProfile::default(),
        }
    }

    #[test]
    fn worker_then_inline_drain_record_the_actual_calls_and_close() {
        let mut front = super::super::Front::default();
        front.begin(0, std::ptr::null());
        let r = front.recording.clone().unwrap();
        // Enable tracing just for this fixture and reserve both drains locally.
        {
            let mut inner = held(&r.inner);
            inner.trace = Some(Arc::default());
            inner.scheduled = true;
        }
        front.hand_over();
        assert!(r.run(true).is_none());
        held(&r.inner).scheduled = true;
        front.close();
        assert!(r.run(false).is_none());
        let snapshot = held(&r.inner).trace.clone().unwrap();
        let rows: Vec<_> = snapshot.chunks().map(|c| (c.calls, c.worker, c.closed)).collect();
        assert_eq!(rows, [(1, true, false), (1, false, true)]);
        assert!(snapshot.finished.is_some());
    }

    #[test]
    fn queue_time_counts_only_scheduled_intervals() {
        let start = Instant::now();
        let mut t = RecordingTrace { queued: Some(start), ..Default::default() };
        t.resume(start + us(75));
        t.resume(start + us(100));
        t.chunk(sample(start + us(100), us(22), false));
        t.chunk(sample(start + us(130), us(49), false));
        t.queued = Some(start + us(200));
        t.resume(start + us(250));
        assert_eq!((t.queue_us, t.translate_us, t.longest_chunk_us), (125, 71, 49));
    }

    #[test]
    fn clip_both_boundaries_without_charging_whole_chunk_calls_or_cycles() {
        let base = Instant::now();
        let mut t = RecordingTrace::default();
        for (start, end) in [(0, 10), (10, 18), (20, 24), (27, 33), (35, 40), (40, 55)] {
            t.chunk(sample(base + us(start), us(end - start), false));
        }
        let w = t.window(base + us(15), base + us(30));
        assert_eq!(w.translate, us(10));
        assert_eq!((w.leading, w.inter_chunk, w.trailing), (us(0), us(5), us(0)));
        assert_eq!((w.full_chunks, w.partial_chunks, w.full_calls), (1, 2, 7));
        assert_eq!((w.cycle_samples, w.full_cycles), (1, 50));

        let w = t.window(base + us(18), base + us(27));
        assert_eq!((w.leading, w.translate, w.trailing), (us(2), us(4), us(3)));
        assert_eq!((w.inter_chunk, w.partial_chunks), (us(0), 0));
        let w = t.window(base + us(11), base + us(13));
        assert_eq!((w.translate, w.full_calls, w.full_cycles), (us(2), 0, 0));
        assert_eq!(w.partial_chunks, 1);
    }

    #[test]
    fn distinguish_close_chunk_from_finish_and_preserve_worker_identity() {
        let base = Instant::now();
        let mut t = RecordingTrace::default();
        t.chunk(sample(base, us(8), false));
        assert!(t.finished.is_none());
        t.chunk(ChunkSample {
            chunk: Chunk {
                tid: 42, worker: false, cycles: None, calls: 3,
                ..sample(base + us(10), us(6), true).chunk
            },
            ops: OpProfile::default(),
        });
        assert!(t.finished.is_some());
        let submit = base + us(5);
        let w = t.window(submit, base + us(20));
        assert_eq!((w.translate, w.close_chunk, w.inter_chunk, w.trailing), (us(9), us(6), us(2), us(4)));
        assert_eq!((w.full_calls, w.cycle_samples, w.full_cycles), (3, 0, 0));
        assert_eq!(t.window(base + us(14), base + us(20)).close_chunk, us(2));
        assert_eq!(Timeline(&t, submit).to_string(), "-5000,8000,7,0,23,1,50;5000,6000,3,1,42,0,-");
    }

    #[test]
    fn overflow_keeps_the_tail_and_marks_only_the_unobserved_prefix_unknown() {
        let base = Instant::now();
        let mut t = RecordingTrace::default();
        for i in 0..130 {
            t.chunk(sample(base + us(i * 2), us(1), i == 129));
        }
        assert_eq!(t.overflow, 66);
        assert_eq!(t.chunks().count(), CAPACITY);
        assert!(!t.history.spilled());
        assert_eq!(t.chunks().next().unwrap().start, base + us(132));
        assert!(t.chunks().last().unwrap().closed);
        assert_eq!(t.translate_us, 130);
        let w = t.window(base + us(100), base + us(260));
        assert_eq!((w.unknown, w.leading, w.translate), (us(31), us(1), us(64)));
        assert_eq!((w.inter_chunk, w.trailing, w.close_chunk), (us(63), us(1), us(1)));
        let w = t.window(base + us(256), base + us(260));
        assert_eq!((w.unknown, w.translate, w.inter_chunk), (us(0), us(2), us(1)));
    }

    #[test]
    fn selection_shares_only_the_last_finished_snapshot() {
        let base = Instant::now();
        let job = |finished| {
            let r = Arc::new(Recording::new(0));
            held(&r.inner).trace = Some(Arc::new(RecordingTrace { finished, ..Default::default() }));
            r
        };
        let last = job(Some(base + us(9)));
        let slots = [None, Some(job(None)), Some(last.clone()), Some(job(Some(base + us(4))))];
        assert!(last_done(&slots, base + us(10)).is_none());
        assert_eq!(last_done(&slots, base).unwrap().finished, Some(base + us(9)));
        let snapshot = last_done(&slots, base + us(9)).unwrap();
        let mut inner = held(&last.inner);
        assert!(Arc::ptr_eq(&snapshot, inner.trace.as_ref().unwrap()));
        inner.trace_mut().unwrap().chunk(sample(base + us(10), us(2), false));
        assert!(snapshot.history.is_empty());
    }

    #[test]
    fn op_profile_tracks_top_ops_longest_chunk_and_formats_names() {
        let base = Instant::now();
        let mut t = RecordingTrace::new(2);

        let mut p0 = OpProfile::new();
        p0.record(super::super::Plain::DRAW as u64, us(15));
        p0.record(0xdead_beef, us(1200));
        t.chunk(ChunkSample {
            chunk: Chunk { start: base, duration: us(1250), calls: 2, closed: false, worker: true, tid: 1, cycles: None },
            ops: p0,
        });

        let mut p1 = OpProfile::new();
        for i in 0..10u64 {
            p1.record(0x1000 + i, us(10 + i));
        }
        p1.record(super::super::Plain::DRAW as u64, us(25));
        t.chunk(ChunkSample {
            chunk: Chunk { start: base + us(1300), duration: us(2500), calls: 11, closed: true, worker: true, tid: 1, cycles: None },
            ops: p1,
        });

        assert_eq!(t.kind, 2);
        assert_eq!(t.longest_chunk_index, 1);
        assert_eq!(t.longest_chunk_us, 2500);
        assert_eq!(t.ops.len(), TOP_OPS);
        assert_eq!(t.ops[0].code, 0xdead_beef);
        assert_eq!(t.ops[0].over_1ms, 1);
        let draw_op = t.ops.iter().find(|o| o.code == super::super::Plain::DRAW as u64).unwrap();
        assert_eq!(draw_op.calls, 2);
        assert_eq!(draw_op.total_ns, 40_000);
        assert_eq!(draw_op.max_ns, 25_000);
        let formatted = TopOps(&t.ops).to_string();
        assert!(formatted.contains("0xdeadbeef:count=1,total_us=1200,max_us=1200,over_1ms=1"));
        assert!(formatted.contains("DRAW:count=2,total_us=40,max_us=25,over_1ms=0"));

        let mut list = super::super::upload_tests::closed_list();
        let list_ptr: super::super::This = (&raw mut *list).cast_const().cast();
        let abandoned = std::sync::atomic::AtomicBool::new(false);
        let stream = [super::super::CLOSE];
        let mut prof = OpProfile::new();
        let (calls, closed) = super::super::translate(list_ptr, &stream, &abandoned, Some(&mut prof));
        assert_eq!((calls, closed), (1, true));
        assert_eq!(prof.ops.len(), 1);
        assert_eq!(prof.ops[0].code, super::super::CLOSE);
        assert_eq!(prof.ops[0].calls, 1);
    }
}
