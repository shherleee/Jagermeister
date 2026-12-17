//! Commit headroom and Job Object ceiling calculation.

pub(crate) const SMALL_PC_MB: u64 = 16 * 1024 + 512;
pub(crate) const PRESSED_AVAILABLE_MB: u64 = 2048;
pub(crate) const PRESSED_PERCENT: u64 = 90;
pub(crate) const THRESHOLD_LEAST_MB: u64 = 1536;
pub(crate) const THRESHOLD_HYSTERESIS_MB: u64 = 512;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Job {
    pub(crate) process_limit_mb: u64,
    pub(crate) job_limit_mb: u64,
}

impl Job {
    pub(crate) fn limit_mb(&self) -> u64 {
        match (self.process_limit_mb, self.job_limit_mb) {
            (0, j) => j,
            (p, 0) => p,
            (p, j) => p.min(j),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Room {
    pub(crate) margin_mb: u64,
    pub(crate) available_mb: u64,
    pub(crate) total_mb: u64,
    pub(crate) committed_mb: u64,
    pub(crate) limit_mb: u64,
    pub(crate) job_limit_mb: u64,
}

impl Room {
    pub(crate) const UNKNOWN: Room = Room {
        margin_mb: u64::MAX >> 20,
        available_mb: u64::MAX >> 20,
        total_mb: 0,
        committed_mb: 0,
        limit_mb: 0,
        job_limit_mb: 0,
    };

    pub(crate) fn pressed(&self) -> bool {
        self.available_mb < PRESSED_AVAILABLE_MB
            || (self.limit_mb > 0
                && self.committed_mb.saturating_mul(100)
                    >= self.limit_mb.saturating_mul(PRESSED_PERCENT))
    }
}

pub(crate) fn room_of([total, available, limit, margin]: [u64; 4], job: Job, private_mb: u64) -> Room {
    let mut tightest = (margin, limit.saturating_sub(margin), limit);
    for job_limit in [job.process_limit_mb, job.job_limit_mb] {
        let left = job_limit.saturating_sub(private_mb);
        if job_limit > 0 && left < tightest.0 {
            tightest = (left, private_mb.min(job_limit), job_limit);
        }
    }
    Room {
        margin_mb: tightest.0,
        available_mb: available,
        total_mb: total,
        committed_mb: tightest.1,
        limit_mb: tightest.2,
        job_limit_mb: job.limit_mb(),
    }
}

pub(crate) fn threshold_mb(limit_mb: u64) -> u64 {
    if limit_mb == 0 {
        0
    } else {
        THRESHOLD_LEAST_MB.max(limit_mb / 10)
    }
}

pub(crate) fn margin_pressed(margin_mb: u64, limit_mb: u64, was: bool) -> bool {
    let threshold = threshold_mb(limit_mb);
    if threshold == 0 {
        return false;
    }
    if was {
        margin_mb < threshold + THRESHOLD_HYSTERESIS_MB
    } else {
        margin_mb < threshold
    }
}
