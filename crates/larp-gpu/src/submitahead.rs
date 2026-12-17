//! `LARP_SUBMIT_AHEAD` (default on; `LARP_SUBMIT_AHEAD=0` emergency off):
//! offloads the title's queue submissions and subsequent queue `Signal`/`Wait`
//! calls onto a dedicated layer thread (`larp-submit-ahead`), preserving
//! strict call order while letting the title's `ExecuteCommandLists` return
//! as soon as host-side command lists are detached.
//!
//! Ported from LarpCity PR #5706 (`LARP_SUBMIT_AHEAD`, GPL-3.0-or-later) and
//! adapted to VODKA's queue (`VecDeque<Held>`, `WAITING_LEN` mirror,
//! `Releaser::Queue` pass accounting). The queue also carries bounded ahead
//! credits (`LIMIT = 16` tasks in flight) modelled on Kelvaroq's
//! `host/issue/ahead.rs`: a full line applies back-pressure on the title
//! thread instead of growing without bound.
//!
//! What runs where:
//! - On the title's thread, at `ExecuteCommandLists`: what touches the title's
//!   lists (`crate::list::detach`, `detach_parts` from the first list cut at a
//!   memory-value wait, and frame-generation's note of an upscaler dispatch).
//!   The title may reset its lists immediately once the call returns: the
//!   detached host sides (`crate::list::Detached`: its `HostList`, upload
//!   memory and draw state) are owned by the queued call, exactly as with a
//!   submission a waiting queue holds (`Held::Run`, "the title may reset the
//!   list meanwhile").
//! - On `larp-submit-ahead`, in the order of the title's calls across all
//!   queues: submission preparation and host `ExecuteCommandLists`
//!   (`crate::queue::Ahead::run`), plus any queue `Signal` or `Wait` made while
//!   queued calls are still pending.
//!
//! Drain points ([`drain`]) where the title thread waits until every call
//! queued so far has executed: `PresentX`, final queue `Release`, blocking
//! `SetEventOnCompletion` with no event handle, a null-queue
//! `ExecuteCommandLists`, CPU readbacks (`Read`), the layer's own lists
//! (`Own`), and process exit (`Exit`). (Upstream also drains on queue
//! `Suspend`; this tree has no queue suspend method, so there is no such drain
//! point here.) Fences still signal when their flights land after the worker
//! submits them, so title fence waits remain ordered.
//!
//! Lease lifetimes are thread-independent: [`keep_small`](crate::host)'s
//! `(lease, list)` holds and `Deferred::copies_held` travel with the
//! detached lists and are kept until the flight the worker's `execute_late`
//! starts lands, whichever thread started it. `cardzones::frame()` runs on
//! the title's present after the present drain, so no detached list can race
//! it. `host/sendprep.rs` and `host/copy_stream.rs` run on the submitting
//! thread (now `larp-submit-ahead` when enabled), so their ordering and upload
//! leases stay attached to the same detached lists. Internal layer threads
//! (`host::frame_thread`) never drain themselves.
//!
//! Disabled automatically when `LARP_GPU_TIMING` is enabled (no late flights).
//! Logs a periodic summary line alongside the frame line ([`line`]).

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::AcqRel, Ordering::Acquire, Ordering::Relaxed, Ordering::SeqCst};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Instant;

/// Maximum queued calls before the title thread waits for room (counted).
const MOST_QUEUED: usize = 64;
/// Maximum calls in flight (queued or running) ahead of the title thread.
const LIMIT: usize = 16;

/// Whether a switch value disables the feature (`0`, `off`, `false`, `no`).
fn disabled_value(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no")
}

/// Whether an opt-in switch value enables the feature (`1`, `on`, `true`).
#[cfg_attr(not(test), allow(dead_code))]
fn opted_value(v: &str) -> bool {
    let v = v.trim();
    v == "1" || v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true")
}

/// Whether `LARP_SUBMIT_AHEAD` is active (default on, `LARP_SUBMIT_AHEAD=0` off).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if std::env::var("LARP_SUBMIT_AHEAD").is_ok_and(|v| disabled_value(&v)) {
            tracing::info!("submit ahead (LARP_SUBMIT_AHEAD=0): disabled by request");
            return false;
        }
        if !crate::host::late() {
            tracing::warn!(
                "submit ahead (LARP_SUBMIT_AHEAD): requires late submission, and LARP_GPU_TIMING is set; off"
            );
            return false;
        }
        tracing::info!(
            "submit ahead (LARP_SUBMIT_AHEAD=1, default): title queue calls run in order on larp-submit-ahead; \
             ExecuteCommandLists returns once host lists are detached"
        );
        true
    })
}

/// Ahead credit: at most [`LIMIT`] tasks may be queued or running.
struct Credit;

impl Credit {
    fn try_reserve() -> Option<Credit> {
        let taken = CREDITS.fetch_update(AcqRel, Acquire, |n| (n < LIMIT).then_some(n + 1));
        match taken {
            Ok(before) => {
                PEAK_CREDITS.fetch_max(before as u64 + 1, Relaxed);
                Some(Credit)
            }
            Err(_) => None,
        }
    }

    /// Waits for a credit, applying back-pressure to the title thread.
    fn reserve() -> Credit {
        loop {
            let before = DONE.load(SeqCst);
            if let Some(credit) = Credit::try_reserve() {
                return credit;
            }
            FULL_CREDITS.fetch_add(1, Relaxed);
            let began = Instant::now();
            let mut line = lock();
            while DONE.load(SeqCst) <= before {
                line = RAN.wait(line).unwrap_or_else(|e| e.into_inner());
            }
            drop(line);
            CREDIT_WAIT_US.fetch_add(began.elapsed().as_micros() as u64, Relaxed);
        }
    }
}

impl Drop for Credit {
    fn drop(&mut self) {
        CREDITS.fetch_sub(1, AcqRel);
    }
}

/// A call queued for `larp-submit-ahead`.
enum Work {
    /// A detached title submission.
    Lists(crate::queue::Ahead),
    /// A queue `Signal` or `Wait`.
    Call(Box<dyn FnOnce() + Send>),
}

struct Task {
    work: Work,
    _credit: Credit,
    at: Instant,
}

/// Pending calls in FIFO order, plus monotonic pushed/done counters.
struct Line {
    queue: VecDeque<Task>,
    pushed: u64,
    done: u64,
}

static LINE: Mutex<Line> = Mutex::new(Line { queue: VecDeque::new(), pushed: 0, done: 0 });
/// Signalled when work is pushed to [`LINE`].
static GIVEN: Condvar = Condvar::new();
/// Signalled when the worker completes work (wakes drains and full-queue waiters).
static RAN: Condvar = Condvar::new();
/// Lock-free mirror of [`Line::pushed`] and [`Line::done`] for [`busy`] (updated under [`LINE`]).
static PUSHED: AtomicU64 = AtomicU64::new(0);
static DONE: AtomicU64 = AtomicU64::new(0);
static CREDITS: AtomicUsize = AtomicUsize::new(0);
static PEAK_CREDITS: AtomicU64 = AtomicU64::new(0);
static FULL_CREDITS: AtomicU64 = AtomicU64::new(0);
static CREDIT_WAIT_US: AtomicU64 = AtomicU64::new(0);
static AHEAD_CAPTURED: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// True on the `larp-submit-ahead` worker thread.
    static WORKER: Cell<bool> = const { Cell::new(false) };
    /// True on the layer's internal frame/landing threads (never drain themselves).
    static INTERNAL: Cell<bool> = const { Cell::new(false) };
}

/// Marks the calling thread as one of the layer's internal frame/landing
/// threads, which must never wait on the submit-ahead queue themselves.
pub(crate) fn mark_internal() {
    INTERNAL.set(true);
}

fn lock() -> std::sync::MutexGuard<'static, Line> {
    LINE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether any queued calls have not yet finished running. False when off.
pub(crate) fn busy() -> bool {
    on() && PUSHED.load(SeqCst) != DONE.load(SeqCst)
}

/// Reason the title thread drained the worker ([`drain`]).
#[derive(Clone, Copy)]
pub(crate) enum Drain {
    Present = 0,
    Fence = 1,
    Release = 2,
    Other = 3,
    Read = 4,
    Own = 5,
    Exit = 6,
}

// Per-interval telemetry counters.
const CALLS: usize = 0;
const LISTS: usize = 1;
const OTHER: usize = 2;
const TAKE_US: usize = 3;
const RUN_US: usize = 4;
const DELAY_US: usize = 5;
const DELAY_MOST_US: usize = 6;
const QUEUED_MOST: usize = 7;
const FULL: usize = 8;
const FULL_US: usize = 9;
const RUNS: usize = 10;
/// Drains that waited, and their microseconds, by [`Drain`] (2 slots each).
const DRAINS: usize = 11;
/// Runs begun more than [`LATE_US`] after enqueue.
const LATE: usize = DRAINS + 8;
const N: usize = LATE + 1;

/// Threshold (8 ms, half a 60 FPS frame) past which a queued run is counted late ([`LATE`]).
const LATE_US: u64 = 8_000;

static STATS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

fn add(i: usize, n: u64) {
    STATS[i].fetch_add(n, Relaxed);
}

/// Spawns `larp-submit-ahead` once; returns false if spawning failed (calls run inline).
fn started() -> bool {
    static STARTED: OnceLock<bool> = OnceLock::new();
    *STARTED.get_or_init(|| match std::thread::Builder::new().name("larp-submit-ahead".into()).spawn(worker) {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(error = %e, "submit ahead (LARP_SUBMIT_AHEAD): failed to spawn worker thread; running inline");
            false
        }
    })
}

/// Enqueues `work` in FIFO order behind previously queued calls.
fn push(work: Work) {
    let credit = Credit::reserve();
    if !started() {
        drop(credit);
        run(work);
        return;
    }
    let mut line = lock();
    if line.queue.len() >= MOST_QUEUED {
        let began = Instant::now();
        while line.queue.len() >= MOST_QUEUED {
            line = RAN.wait(line).unwrap_or_else(|e| e.into_inner());
        }
        add(FULL, 1);
        add(FULL_US, began.elapsed().as_micros() as u64);
    }
    line.queue.push_back(Task { work, _credit: credit, at: Instant::now() });
    line.pushed += 1;
    PUSHED.store(line.pushed, SeqCst);
    STATS[QUEUED_MOST].fetch_max(line.queue.len() as u64, Relaxed);
    drop(line);
    GIVEN.notify_one();
}

/// Enqueues a detached title submission (taken starting at `began`).
pub(crate) fn push_lists(ahead: crate::queue::Ahead, began: Instant) {
    add(CALLS, 1);
    add(LISTS, ahead.lists() as u64);
    push(Work::Lists(ahead));
    let elapsed = began.elapsed();
    add(TAKE_US, elapsed.as_micros() as u64);
    AHEAD_CAPTURED.fetch_add(elapsed.as_nanos() as u64, Relaxed);
}

/// Enqueues a queue `Signal` or `Wait` behind pending calls ([`busy`]).
pub(crate) fn push_call(call: impl FnOnce() + Send + 'static) {
    add(OTHER, 1);
    push(Work::Call(Box::new(call)));
}

/// Waits until every call enqueued before this point has run.
/// No-op on the worker/internal threads or when the switch is off.
pub(crate) fn drain(why: Drain) {
    if !busy() || WORKER.get() || INTERNAL.get() {
        return;
    }
    wait_all(why);
}

fn wait_all(why: Drain) {
    let began = Instant::now();
    let mut line = lock();
    let target = line.pushed;
    if line.done >= target {
        return;
    }
    while line.done < target {
        line = RAN.wait(line).unwrap_or_else(|e| e.into_inner());
    }
    drop(line);
    let slot = DRAINS + 2 * why as usize;
    add(slot, 1);
    add(slot + 1, began.elapsed().as_micros() as u64);
}

fn run(work: Work) {
    match work {
        Work::Lists(ahead) => ahead.run(),
        Work::Call(call) => call(),
    }
}

/// Worker loop for `larp-submit-ahead`: executes queued calls in strict FIFO order.
fn worker() {
    WORKER.set(true);
    INTERNAL.set(true);
    crate::host::frame_thread();
    // Match the title's submit thread priority so queued submissions are not delayed behind bulk workers.
    // SAFETY: GetCurrentThread returns a valid pseudo-handle for this thread.
    unsafe {
        use windows::Win32::System::Threading::*;
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    loop {
        let Task { work, _credit, at } = {
            let mut line = lock();
            while line.queue.is_empty() {
                line = GIVEN.wait(line).unwrap_or_else(|e| e.into_inner());
            }
            let Some(task) = line.queue.pop_front() else { continue };
            task
        };
        let delay = at.elapsed().as_micros() as u64;
        add(RUNS, 1);
        add(DELAY_US, delay);
        STATS[DELAY_MOST_US].fetch_max(delay, Relaxed);
        if delay > LATE_US {
            add(LATE, 1);
        }
        let began = Instant::now();
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(work))).is_err() {
            // Mirror the title-thread FFI boundary where unwinding is impossible.
            tracing::error!("submit ahead (LARP_SUBMIT_AHEAD): a queued title call panicked on larp-submit-ahead; aborting");
            std::process::abort();
        }
        add(RUN_US, began.elapsed().as_micros() as u64);
        drop(_credit);
        {
            let mut line = lock();
            line.done += 1;
            DONE.store(line.done, SeqCst);
        }
        RAN.notify_all();
    }
}

/// Logs per-frame `LARP_SUBMIT_AHEAD` telemetry alongside the periodic frame line.
pub(crate) fn line(frames: f64) {
    if !on() || frames <= 0.0 {
        return;
    }
    let s: [u64; N] = std::array::from_fn(|i| STATS[i].swap(0, Relaxed));
    let credits_peak = PEAK_CREDITS.swap(CREDITS.load(Relaxed) as u64, Relaxed);
    let credit_full = FULL_CREDITS.swap(0, Relaxed);
    let credit_wait = CREDIT_WAIT_US.swap(0, Relaxed);
    let captured = AHEAD_CAPTURED.swap(0, Relaxed);
    let per = |v: u64| v as f64 / frames;
    let ms = |us: u64| us as f64 / 1e3 / frames;
    let runs = s[RUNS].max(1);
    let drain = |d: Drain| (per(s[DRAINS + 2 * d as usize]), ms(s[DRAINS + 2 * d as usize + 1]));
    let (present, fence, release, other, read, own, exit) = (
        drain(Drain::Present),
        drain(Drain::Fence),
        drain(Drain::Release),
        drain(Drain::Other),
        drain(Drain::Read),
        drain(Drain::Own),
        drain(Drain::Exit),
    );
    tracing::info!(
        "submit ahead (LARP_SUBMIT_AHEAD), a frame over {frames:.0} frames: {:.1} title submissions ({:.1} lists) \
         and {:.1} signals and waits behind them; on the title's threads {:.3} ms taking the lists, {:.3} ms waiting \
         at present ({:.1}), {:.3} at a fence ({:.1}), {:.3} at queue release ({:.1}), {:.3} at a read ({:.1}), \
         {:.3} at an own list ({:.1}), {:.3} at exit ({:.1}), {:.3} elsewhere ({:.1}), \
         {:.3} for room in a full line ({:.1}); ahead credits peak {credits_peak}/{LIMIT}, full waits {:.1} ({:.3} ms), \
         capture {:.3} ms; on larp-submit-ahead {:.3} ms running them, begun {:.3} ms after \
         enqueue on average and {:.3} at most, {} runs over 8 ms late; at most {} calls waiting",
        per(s[CALLS]),
        per(s[LISTS]),
        per(s[OTHER]),
        ms(s[TAKE_US]),
        present.1,
        present.0,
        fence.1,
        fence.0,
        release.1,
        release.0,
        read.1,
        read.0,
        own.1,
        own.0,
        exit.1,
        exit.0,
        other.1,
        other.0,
        ms(s[FULL_US]),
        per(s[FULL]),
        per(credit_full),
        ms(credit_wait),
        captured as f64 / 1e6 / frames,
        ms(s[RUN_US]),
        s[DELAY_US] as f64 / 1e3 / runs as f64,
        s[DELAY_MOST_US] as f64 / 1e3,
        s[LATE],
        s[QUEUED_MOST],
    );
}

#[cfg(test)]
mod tests {
    use super::{disabled_value, opted_value, push, wait_all, Credit, Drain, Work, LIMIT};
    use std::sync::{Arc, Mutex};

    static SERIAL: Mutex<()> = Mutex::new(());

    #[test]
    fn switch_parsing_defaults_on_and_zero_disables() {
        assert!(disabled_value("0"));
        assert!(disabled_value(" 0 "));
        assert!(disabled_value("off"));
        assert!(disabled_value("FALSE"));
        assert!(disabled_value("no"));
        assert!(!disabled_value("1"));
        assert!(!disabled_value("on"));
        assert!(!disabled_value("true"));
        assert!(!disabled_value(""));
        assert!(opted_value("1"));
        assert!(opted_value(" 1 "));
        assert!(opted_value("on"));
        assert!(opted_value("ON"));
        assert!(opted_value("true"));
        assert!(!opted_value("0"));
        assert!(!opted_value("off"));
        assert!(!opted_value("false"));
        assert!(!opted_value(""));
        assert!(!opted_value("2"));
    }

    #[test]
    fn credits_are_bounded_to_sixteen() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let mut credits = Vec::new();
        for _ in 0..LIMIT {
            credits.push(Credit::try_reserve().expect("credit below limit"));
        }
        assert!(Credit::try_reserve().is_none());
        drop(credits.pop());
        assert!(Credit::try_reserve().is_some());
    }

    /// Calls run in strict FIFO order even past a full line, and `wait_all` waits for completion.
    #[test]
    fn calls_run_in_order_and_a_drain_waits_for_them() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let seen = Arc::new(Mutex::new(Vec::new()));
        for i in 0..200u32 {
            let seen = Arc::clone(&seen);
            push(Work::Call(Box::new(move || {
                if i % 50 == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                seen.lock().unwrap().push(i);
            })));
        }
        wait_all(Drain::Other);
        assert_eq!(*seen.lock().unwrap(), (0..200).collect::<Vec<_>>());
    }
}
