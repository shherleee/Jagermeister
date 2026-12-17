//! Win32 system & Job Object commit measurements (`QueryInformationJobObject`).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::room::{self, Job, Room};

static LAST_ROOM: Mutex<Option<(Instant, Room)>> = Mutex::new(None);
const ROOM_EVERY: Duration = Duration::from_millis(500);

pub(crate) fn room_now() -> Room {
    let r = measure();
    *LAST_ROOM.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((Instant::now(), r));
    r
}

#[allow(dead_code)]
pub(crate) fn room() -> Room {
    let mut last = LAST_ROOM.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    match *last {
        Some((at, r)) if at.elapsed() < ROOM_EVERY => r,
        _ => {
            let r = measure();
            *last = Some((Instant::now(), r));
            r
        }
    }
}

fn measure() -> Room {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain zeroed WIN32 struct with `dwLength` initialized.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: valid sized pointer.
    if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
        return Room::UNKNOWN;
    }
    let job = job();
    let private_mb = private() >> 20;
    room::room_of(
        [
            m.ullTotalPhys >> 20,
            m.ullAvailPhys >> 20,
            m.ullTotalPageFile >> 20,
            m.ullAvailPageFile >> 20,
        ],
        job,
        private_mb,
    )
}

pub(crate) fn job_commit_headroom() -> Option<u64> {
    let limit = job().limit_mb();
    if limit == 0 {
        return None;
    }
    Some((limit << 20).saturating_sub(private()))
}

fn job() -> Job {
    use windows_sys::Win32::System::JobObjects::{
        JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        QueryInformationJobObject,
    };
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // SAFETY: null job handle queries the current process's job if attached; struct size matches info class.
    let asked = unsafe {
        QueryInformationJobObject(
            std::ptr::null_mut(),
            JobObjectExtendedLimitInformation,
            (&raw mut info).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            std::ptr::null_mut(),
        )
    } != 0;
    if !asked {
        return Job::default();
    }
    let flags = info.BasicLimitInformation.LimitFlags;
    let mb = |set: bool, bytes: usize| if set { (bytes as u64) >> 20 } else { 0 };
    Job {
        process_limit_mb: mb(flags & JOB_OBJECT_LIMIT_PROCESS_MEMORY != 0, info.ProcessMemoryLimit),
        job_limit_mb: mb(flags & JOB_OBJECT_LIMIT_JOB_MEMORY != 0, info.JobMemoryLimit),
    }
}

fn private() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: querying current process memory counters into stack buffer of exact cb size.
    if unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) } != 0 {
        c.PagefileUsage as u64
    } else {
        0
    }
}
