//! Real `ProcCtl` on Win32. A ticket's processes are the members of its Windows job object: `track` puts the client
//! shell into it at the grant, and everything the shell spawns afterwards is born inside it, even when its parent
//! exits. The job carries the affinity mask and priority class as limits, reports the CPU time of the whole tree and
//! terminates it in one call. The jobs never get kill-on-close: nothing in them dies when Testdeck exits, and an
//! orderly shutdown lifts their limits (`AppState::lift_limits`).
//! shortcut: processes a root spawned before `track` are not members. `track` runs at the grant, before the client
//! knows it was granted, so only a client that registers late (`/started` with a new pid) has such processes.
use crate::lanes::Mysqld;
use crate::scheduler::Ticket;
use crate::state::{ProcCtl, Usage};
use std::collections::BTreeMap;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_MORE_DATA, E_ACCESSDENIED, FILETIME, HANDLE};
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
    JobObjectBasicAccountingInformation, JobObjectBasicLimitInformation,
    JobObjectBasicProcessIdList, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_BASIC_LIMIT_INFORMATION,
    JOBOBJECT_BASIC_PROCESS_ID_LIST, JOB_OBJECT_LIMIT, JOB_OBJECT_LIMIT_AFFINITY,
    JOB_OBJECT_LIMIT_PRIORITY_CLASS,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, TerminateProcess,
    BELOW_NORMAL_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
};

const STILL_ACTIVE: u32 = 259;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct WinProc;

impl ProcCtl for WinProc {
    fn is_alive(&self, win_pid: u32) -> bool {
        unsafe {
            match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, win_pid) {
                Ok(h) => {
                    let mut code = 0u32;
                    let read = GetExitCodeProcess(h, &mut code).is_ok();
                    let _ = CloseHandle(h);
                    // An unreadable exit code counts as alive: the heartbeat timeout still catches a dead client.
                    !read || code == STILL_ACTIVE
                }
                // Access denied means the process exists but runs elevated or as another user.
                Err(e) => e.code() == E_ACCESSDENIED,
            }
        }
    }

    fn start_of(&self, win_pid: u32) -> Option<u64> {
        process_start(win_pid)
    }

    fn track(&self, t: Ticket, win_pid: u32) {
        let mut g = jobs();
        let known = g.get(&t).map(|e| (e.root, e.job));
        // The same root again is never recorded or assigned twice: its pid may belong to another process by now.
        if known.is_some_and(|(root, _)| root == win_pid) {
            return;
        }
        let start = process_start(win_pid);
        let mut job = known.and_then(|(_, job)| job);
        let inside = match job {
            Some(h) => assign(handle(h), win_pid),
            None => {
                job = new_job(win_pid).map(|h| h.0 as usize);
                job.is_some()
            }
        };
        g.insert(
            t,
            Entry {
                job,
                root: win_pid,
                start,
                inside,
            },
        );
    }

    fn hand_over(&self, from: Ticket, to: Ticket, win_pid: u32) -> bool {
        let mut g = jobs();
        // Never over a job `to` already has: that handle and its members would be lost.
        let same = !g.contains_key(&to)
            && g.get(&from)
                .is_some_and(|e| e.root == win_pid && e.inside && same_start(win_pid, e.start));
        if same {
            if let Some(e) = g.remove(&from) {
                g.insert(to, e);
            }
        }
        same
    }

    fn limit(&self, t: Ticket, affinity: u64, below_normal: bool) -> bool {
        let g = jobs();
        let Some(job) = g.get(&t).and_then(|e| e.job) else {
            return false;
        };
        let class = if below_normal {
            BELOW_NORMAL_PRIORITY_CLASS
        } else {
            NORMAL_PRIORITY_CLASS
        };
        // Dropping a limit leaves the members as they are. So first set both (every core and NORMAL when unwanted),
        // which reaches every member, then keep only the limits that are wanted.
        let every = u64::MAX >> (64 - crate::config::threads().clamp(1, 64));
        let both = JOB_OBJECT_LIMIT_AFFINITY | JOB_OBJECT_LIMIT_PRIORITY_CLASS;
        let mut keep = JOB_OBJECT_LIMIT(0);
        if affinity != 0 {
            keep |= JOB_OBJECT_LIMIT_AFFINITY;
        }
        if below_normal {
            keep |= JOB_OBJECT_LIMIT_PRIORITY_CLASS;
        }
        let mask = if affinity != 0 { affinity } else { every };
        [both, keep].into_iter().all(|flags| {
            let info = JOBOBJECT_BASIC_LIMIT_INFORMATION {
                LimitFlags: flags,
                Affinity: mask as usize,
                PriorityClass: class.0,
                ..Default::default()
            };
            unsafe {
                SetInformationJobObject(
                    handle(job),
                    JobObjectBasicLimitInformation,
                    std::ptr::addr_of!(info) as *const core::ffi::c_void,
                    std::mem::size_of_val(&info) as u32,
                )
                .is_ok()
            }
        })
    }

    fn usage(&self, t: Ticket) -> Option<Usage> {
        let g = jobs();
        let job = handle(g.get(&t)?.job?);
        let mut acc = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        unsafe {
            QueryInformationJobObject(
                Some(job),
                JobObjectBasicAccountingInformation,
                std::ptr::addr_of_mut!(acc) as *mut core::ffi::c_void,
                std::mem::size_of_val(&acc) as u32,
                None,
            )
            .ok()?;
        }
        let mut usage = Usage {
            // 100 ns units.
            cpu_secs: (acc.TotalUserTime + acc.TotalKernelTime) as f64 / 1e7,
            processes: acc.ActiveProcesses,
            ..Default::default()
        };
        for pid in job_members(job) {
            usage.ram_bytes += working_set(pid);
            usage.native |= image_path(pid).is_some_and(|p| !is_shell(&p));
        }
        Some(usage)
    }

    fn members(&self, t: Ticket) -> Vec<u32> {
        jobs()
            .get(&t)
            .and_then(|e| e.job)
            .map(|h| job_members(handle(h)))
            .unwrap_or_default()
    }

    fn client_alive(&self, t: Ticket) -> bool {
        let root = jobs().get(&t).map(|e| (e.root, e.start));
        root.is_some_and(|(p, start)| same_start(p, start) && self.is_alive(p))
    }

    fn kill(&self, t: Ticket) {
        // The job holds the process objects, not pids, so terminating it can never hit a process that got a pid later.
        self.end_job(t);
        let root = jobs()
            .get(&t)
            .filter(|e| !e.inside)
            .map(|e| (e.root, e.start));
        // A root that could not be put in a job: taskkill by pid, only while it is the process that was tracked.
        if let Some((pid, _)) = root.filter(|&(p, start)| same_start(p, start)) {
            taskkill_tree(pid);
        }
    }

    fn end_job(&self, t: Ticket) {
        let g = jobs();
        if let Some(h) = g.get(&t).and_then(|e| e.job) {
            unsafe {
                let _ = TerminateJobObject(handle(h), 1);
            }
        }
    }

    fn kill_descendants(&self, t: Ticket) -> usize {
        // Only the native work dies (node, npx, cmd wrappers). Git Bash processes are spared: the client shell, its
        // heartbeat loop and, on the --rdb path, rdb-lock.sh and the nested jt.sh, which then see jest exit, ask
        // td_requeue_pending and release their locks normally.
        let g = jobs();
        let Some((job, root)) = g.get(&t).and_then(|e| Some((handle(e.job?), e.root))) else {
            return 0;
        };
        job_members(job)
            .into_iter()
            .filter(|&pid| pid != root && terminate_member(job, pid))
            .count()
    }

    fn forget(&self, t: Ticket) {
        let mut g = jobs();
        let Some(e) = g.remove(&t) else { return };
        if let Some(h) = e.job {
            unsafe {
                let _ = CloseHandle(handle(h));
            }
        }
    }

    fn kill_pid_tree(&self, win_pid: u32) {
        // Not when a ticket tracked another process under this pid: Windows reuses pids quickly. A pid no ticket
        // tracks (an orphan, which the caller has just found again by pid and start time) passes.
        let reused = jobs()
            .values()
            .any(|e| e.root == win_pid && !same_start(win_pid, e.start));
        if !reused {
            taskkill_tree(win_pid);
        }
    }
}

fn taskkill_tree(win_pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/T", "/F", "/PID", &win_pid.to_string()])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Local wall-clock time as minutes after midnight (the night window).
pub fn local_minutes() -> u32 {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    u32::from(t.wHour) * 60 + u32::from(t.wMinute)
}

/// A process of the Git Bash client (or its console host), as opposed to the native work of a job: by exe name, or
/// any exe under a `usr\bin` dir.
fn is_shell(path: &str) -> bool {
    const NAMES: [&str; 7] = [
        "bash.exe",
        "sh.exe",
        "dash.exe",
        "sleep.exe",
        "curl.exe",
        "cat.exe",
        "conhost.exe",
    ];
    let path = path.to_lowercase().replace('/', "\\");
    path.rsplit_once('\\')
        .is_some_and(|(dir, name)| NAMES.contains(&name) || dir.ends_with("\\usr\\bin"))
}

fn image_path(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let r = image_of(h);
        let _ = CloseHandle(h);
        r
    }
}

unsafe fn image_of(h: HANDLE) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
            .ok()?;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

/// Working set in bytes; 0 when the process cannot be read.
fn working_set(pid: u32) -> u64 {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return 0;
        };
        let mut m = PROCESS_MEMORY_COUNTERS::default();
        let size = std::mem::size_of_val(&m) as u32;
        let ok = GetProcessMemoryInfo(h, &mut m, size).is_ok();
        let _ = CloseHandle(h);
        if ok {
            m.WorkingSetSize as u64
        } else {
            0
        }
    }
}

/// Terminates `pid` if it is a native process of `job`. The check runs on the opened handle, so a pid reused since
/// the member list was read is never hit.
fn terminate_member(job: HANDLE, pid: u32) -> bool {
    unsafe {
        let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE;
        let Ok(h) = OpenProcess(access, false, pid) else {
            return false;
        };
        let mut inside = BOOL(0);
        let hit = IsProcessInJob(h, Some(job), &mut inside).is_ok()
            && inside.as_bool()
            && image_of(h).is_some_and(|p| !is_shell(&p))
            && TerminateProcess(h, 1).is_ok();
        let _ = CloseHandle(h);
        hit
    }
}

/// Creation time of a process (FILETIME ticks). A pid whose creation time differs belongs to another process: it is
/// neither killed nor taken as the same client.
fn process_start(pid: u32) -> Option<u64> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut created, mut x, mut y, mut z) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let r = GetProcessTimes(h, &mut created, &mut x, &mut y, &mut z);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
    }
}

/// Whether `pid` is still the process that started at `start`; an unreadable start never matches.
fn same_start(pid: u32, start: Option<u64>) -> bool {
    start.is_some() && process_start(pid) == start
}

/// What is tracked for one ticket, from the grant until `forget`.
struct Entry {
    /// Raw job handle (a `HANDLE` is not `Send`); None when the root could not be put in a job.
    job: Option<usize>,
    /// The newest client pid named for the ticket, and whether it is in the job.
    root: u32,
    /// When the root started, as read by `track`.
    start: Option<u64>,
    inside: bool,
}

static JOBS: Mutex<BTreeMap<Ticket, Entry>> = Mutex::new(BTreeMap::new());

/// The tracked entries. A job handle is only used while this lock is held, so `forget` cannot close one in use.
fn jobs() -> MutexGuard<'static, BTreeMap<Ticket, Entry>> {
    JOBS.lock().unwrap_or_else(|e| e.into_inner())
}

fn handle(raw: usize) -> HANDLE {
    HANDLE(raw as *mut core::ffi::c_void)
}

/// Puts `pid` into `job`. False when it cannot be (gone, access denied, or in a job hierarchy that forbids it).
fn assign(job: HANDLE, pid: u32) -> bool {
    unsafe {
        let Ok(p) = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, pid) else {
            return false;
        };
        let ok = AssignProcessToJobObject(job, p).is_ok();
        let _ = CloseHandle(p);
        ok
    }
}

fn new_job(root: u32) -> Option<HANDLE> {
    let job = unsafe { CreateJobObjectW(None, windows::core::PCWSTR::null()) }.ok()?;
    if assign(job, root) {
        return Some(job);
    }
    unsafe {
        let _ = CloseHandle(job);
    }
    None
}

fn job_members(job: HANDLE) -> Vec<u32> {
    members_with_room(job, 1024)
}

/// The job's member pids, read into `slots` words and into more when they do not fit.
fn members_with_room(job: HANDLE, mut slots: usize) -> Vec<u32> {
    // More members can start between two reads, so a few tries.
    for _ in 0..4 {
        // usize slots keep the buffer aligned. On x64 the two u32 counts share the first, so the rest hold one pid
        // each.
        let mut buf = vec![0usize; slots];
        let list = buf.as_mut_ptr() as *mut JOBOBJECT_BASIC_PROCESS_ID_LIST;
        let read = unsafe {
            QueryInformationJobObject(
                Some(job),
                JobObjectBasicProcessIdList,
                list as *mut core::ffi::c_void,
                (slots * std::mem::size_of::<usize>()) as u32,
                None,
            )
        };
        match read {
            Ok(()) => unsafe {
                let n = ((*list).NumberOfProcessIdsInList as usize).min(slots - 1);
                let ids = std::ptr::addr_of!((*list).ProcessIdList) as *const usize;
                return std::slice::from_raw_parts(ids, n)
                    .iter()
                    .map(|&p| p as u32)
                    .collect();
            },
            Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => {
                let assigned = unsafe { (*list).NumberOfAssignedProcesses } as usize;
                slots = (assigned + 16).max(slots * 2);
            }
            Err(_) => break,
        }
    }
    Vec::new()
}

/// Pid of the process that listens on TCP `port`, IPv4 or IPv6.
fn listener_pid(port: u16) -> Option<u32> {
    // (address family, bytes per row, offset of the local port, offset of the owning pid)
    for (family, row, port_at, pid_at) in [(AF_INET, 24, 8, 20), (AF_INET6, 56, 20, 52)] {
        let mut size = 0u32;
        let mut table: Vec<u32> = Vec::new();
        // The first call asks for the size; the table can grow between the two.
        for _ in 0..4 {
            let buffer = (!table.is_empty()).then(|| table.as_mut_ptr().cast());
            let r = unsafe {
                GetExtendedTcpTable(
                    buffer,
                    &mut size,
                    false,
                    u32::from(family.0),
                    TCP_TABLE_OWNER_PID_LISTENER,
                    0,
                )
            };
            if r == 0 && !table.is_empty() {
                break;
            }
            table = vec![0; (size as usize).div_ceil(4) + 1];
        }
        let words = table.len();
        let count = table.first().copied().unwrap_or(0) as usize;
        let found = (0..count).find_map(|i| {
            let at = |offset: usize| table.get((4 + i * row + offset) / 4).copied();
            // The port is in network byte order in the low two bytes.
            let local = (at(port_at)? as u16).swap_bytes();
            (local == port && (4 + (i + 1) * row) / 4 <= words)
                .then(|| at(pid_at))
                .flatten()
        });
        if found.is_some() {
            return found;
        }
    }
    None
}

/// Image path, CPU seconds, working set and age of a process.
fn process_figures(pid: u32) -> Option<(String, Mysqld)> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut name = [0u16; 1024];
        let mut len = name.len() as u32;
        let named =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(name.as_mut_ptr()), &mut len);
        let (mut created, mut exited, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let times = GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user);
        let mut memory = PROCESS_MEMORY_COUNTERS::default();
        let measured = GetProcessMemoryInfo(
            h,
            &mut memory,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        );
        let _ = CloseHandle(h);
        named.ok()?;
        times.ok()?;
        measured.ok()?;
        // FILETIME: 100 ns units since 1601.
        let ticks = |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let born = (ticks(created) / 10_000_000).saturating_sub(11_644_473_600);
        Some((
            String::from_utf16_lossy(&name[..len as usize]),
            Mysqld {
                pid,
                cpu_secs: (ticks(kernel) + ticks(user)) as f64 / 1e7,
                ram_bytes: memory.WorkingSetSize as u64,
                up_secs: now.saturating_sub(born),
            },
        ))
    }
}

/// The figures of the `mysqld.exe` listening on `port`; None when nothing or another program listens there.
pub fn listening_mysqld(port: u16) -> Option<Mysqld> {
    let (image, figures) = process_figures(listener_pid(port)?)?;
    image
        .to_ascii_lowercase()
        .ends_with("\\mysqld.exe")
        .then_some(figures)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Child;
    use std::time::{Duration, Instant};
    use windows::Win32::System::Threading::{GetPriorityClass, GetProcessAffinityMask};

    // Each test uses its own ticket numbers: the job map is process-wide.

    fn spawn(program: &str, args: &[&str]) -> Child {
        Command::new(program)
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn ping() -> Child {
        spawn("ping", &["-n", "30", "127.0.0.1"])
    }

    /// Polls `f` for up to 10 s.
    fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(v) = f() {
                return v;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The members of `t` that run ping.exe.
    fn pings(t: Ticket) -> Vec<u32> {
        WinProc
            .members(t)
            .into_iter()
            .filter(|&p| image_path(p).is_some_and(|p| p.to_lowercase().ends_with("ping.exe")))
            .collect()
    }

    fn priority_and_mask(pid: u32) -> (u32, usize) {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).unwrap();
            let (mut own, mut system) = (0usize, 0usize);
            GetProcessAffinityMask(h, &mut own, &mut system).unwrap();
            let class = GetPriorityClass(h);
            let _ = CloseHandle(h);
            (class, own)
        }
    }

    #[test]
    fn e10_the_listener_of_a_port_is_found_and_only_mysqld_is_reported() {
        for address in ["127.0.0.1:0", "[::1]:0"] {
            let l = std::net::TcpListener::bind(address).unwrap();
            let port = l.local_addr().unwrap().port();
            assert_eq!(listener_pid(port), Some(std::process::id()), "{address}");
            assert!(
                listening_mysqld(port).is_none(),
                "this process is no mysqld"
            );
        }
        let (image, me) = process_figures(std::process::id()).unwrap();
        assert!(image.to_ascii_lowercase().ends_with(".exe"), "{image}");
        assert!(me.ram_bytes > 1 << 20 && me.up_secs < 3600, "{me:?}");
    }

    #[test]
    fn the_job_finds_a_grandchild_after_its_parent_exits_and_measures_it() {
        let t = 9001;
        let mut other = ping();
        // cmd waits ~1 s (so it is tracked first), starts a detached ping and exits.
        let mut cmd = spawn(
            "cmd",
            &[
                "/c",
                "ping -n 2 127.0.0.1 >nul & start /b ping -n 30 127.0.0.1 >nul",
            ],
        );
        WinProc.track(t, cmd.id());
        cmd.wait().unwrap();
        // The ping's parent (cmd) is gone: only the job still reaches it.
        let left = wait_for("the detached ping", || pings(t).first().copied());
        let u = WinProc.usage(t).unwrap();
        assert!(u.processes >= 1 && u.native, "{u:?}");
        assert!(u.ram_bytes > 100_000, "{u:?}");
        assert!(!WinProc.members(t).contains(&other.id()));
        assert!(!WinProc.client_alive(t), "the client shell exited");
        WinProc.kill(t);
        wait_for("the job to empty", || {
            WinProc.members(t).is_empty().then_some(())
        });
        assert!(!WinProc.is_alive(left));
        assert!(other.try_wait().unwrap().is_none(), "unrelated process hit");
        WinProc.forget(t);
        assert!(WinProc.usage(t).is_none());
        let _ = other.kill();
        let _ = other.wait();
    }

    #[test]
    fn job_accounting_counts_the_cpu_time_of_exited_children() {
        let t = 9002;
        // A child cmd burns CPU and exits while the tracked root still runs.
        let mut root = spawn(
            "cmd",
            &[
                "/c",
                "ping -n 2 127.0.0.1 >nul & cmd /c for /l %i in (1,1,300000) do @cd . & ping -n 30 127.0.0.1 >nul",
            ],
        );
        WinProc.track(t, root.id());
        wait_for("CPU time of the burner", || {
            WinProc.usage(t).filter(|u| u.cpu_secs > 0.2).map(drop)
        });
        WinProc.kill(t);
        let _ = root.wait();
        WinProc.forget(t);
    }

    #[test]
    fn limits_reach_members_and_later_children_and_come_off_again() {
        let t = 9003;
        let mut root = spawn(
            "cmd",
            &["/c", "ping -n 3 127.0.0.1 >nul & ping -n 30 127.0.0.1 >nul"],
        );
        WinProc.track(t, root.id());
        let first = wait_for("the first ping", || pings(t).first().copied());
        // The test's own mask may be restricted; lifting the limit gives every core.
        let every = (u64::MAX >> (64 - crate::config::threads().clamp(1, 64))) as usize;
        assert!(WinProc.limit(t, 0b1, true));
        let low = (BELOW_NORMAL_PRIORITY_CLASS.0, 1);
        assert_eq!(priority_and_mask(root.id()), low);
        assert_eq!(priority_and_mask(first), low);
        let later = wait_for("the second ping", || {
            pings(t).into_iter().find(|&p| p != first)
        });
        assert_eq!(priority_and_mask(later), low, "inherited, no walk");
        assert!(WinProc.limit(t, 0, false));
        assert_eq!(priority_and_mask(later), (NORMAL_PRIORITY_CLASS.0, every));
        WinProc.kill(t);
        let _ = root.wait();
        WinProc.forget(t);
        assert!(!WinProc.limit(t, 1, true), "an untracked ticket");
    }

    #[test]
    fn forgetting_a_job_never_ends_its_processes() {
        let t = 9004;
        let mut root = ping();
        WinProc.track(t, root.id());
        assert!(WinProc.limit(t, 0b1, true));
        // The same close happens to every handle when Testdeck exits.
        WinProc.forget(t);
        std::thread::sleep(Duration::from_millis(300));
        assert!(root.try_wait().unwrap().is_none());
        let _ = root.kill();
        let _ = root.wait();
    }

    #[test]
    fn requeue_kills_the_native_work_and_spares_the_client_shell() {
        let t = 9005;
        // The root stands for the client shell: it goes on to a second ping once the first is stopped.
        let mut root = spawn(
            "cmd",
            &[
                "/c",
                "ping -n 30 127.0.0.1 >nul & ping -n 30 127.0.0.1 >nul",
            ],
        );
        WinProc.track(t, root.id());
        let first = wait_for("the first ping", || pings(t).first().copied());
        assert_eq!(WinProc.kill_descendants(t), 1);
        wait_for("the next ping of the surviving root", || {
            pings(t).into_iter().find(|&p| p != first)
        });
        assert!(root.try_wait().unwrap().is_none(), "the root was killed");
        assert_eq!(WinProc.kill_descendants(t + 500), 0, "an untracked ticket");
        WinProc.kill(t);
        let _ = root.wait();
        WinProc.forget(t);
    }

    #[test]
    fn a_new_ticket_of_the_same_shell_takes_over_its_job() {
        let (a, b) = (9006, 9007);
        let mut root = ping();
        WinProc.track(a, root.id());
        assert!(!WinProc.hand_over(a, b, root.id() + 4), "another shell");
        // The same pid, but the tracked process started at another time: the pid was reused.
        let real = jobs().get(&a).unwrap().start;
        assert_eq!(real, WinProc.start_of(root.id()));
        for other in [real.map(|s| s + 1), None] {
            jobs().get_mut(&a).unwrap().start = other;
            assert!(!WinProc.hand_over(a, b, root.id()), "{other:?}");
            assert!(!WinProc.client_alive(a), "{other:?}");
        }
        jobs().get_mut(&a).unwrap().start = real;
        let mut busy = ping();
        WinProc.track(b, busy.id());
        assert!(!WinProc.hand_over(a, b, root.id()), "b has its own job");
        WinProc.kill(b);
        let _ = busy.wait();
        WinProc.forget(b);
        assert!(WinProc.hand_over(a, b, root.id()));
        assert!(WinProc.members(a).is_empty());
        assert!(WinProc.members(b).contains(&root.id()));
        WinProc.kill(b);
        let _ = root.wait();
        WinProc.forget(b);
    }

    #[test]
    fn a_child_of_one_job_gets_its_own_nested_job() {
        let (a, b) = (9009, 9010);
        let mut root = spawn(
            "cmd",
            &[
                "/c",
                "ping -n 30 127.0.0.1 >nul & ping -n 30 127.0.0.1 >nul",
            ],
        );
        WinProc.track(a, root.id());
        let child = wait_for("the first ping", || pings(a).first().copied());
        // A child of an ended or running job asks for its own turn.
        WinProc.track(b, child);
        assert_eq!(WinProc.members(b), vec![child]);
        assert!(WinProc.members(a).contains(&child));
        WinProc.kill(b);
        wait_for("the nested job to empty", || {
            WinProc.members(b).is_empty().then_some(())
        });
        assert!(root.try_wait().unwrap().is_none(), "the outer job was hit");
        WinProc.kill(a);
        let _ = root.wait();
        WinProc.forget(a);
        WinProc.forget(b);
    }

    #[test]
    fn shells_are_told_from_native_work() {
        for p in [
            r"C:\Program Files\Git\usr\bin\bash.exe",
            r"C:\Program Files\Git\usr\bin\env.exe",
            r"C:\Program Files\Git\mingw64\bin\curl.exe",
            r"C:\Windows\System32\conhost.exe",
        ] {
            assert!(is_shell(p), "{p}");
        }
        for p in [
            r"C:\Program Files\nodejs\node.exe",
            r"C:\Windows\System32\cmd.exe",
        ] {
            assert!(!is_shell(p), "{p}");
        }
    }

    #[test]
    fn a_job_with_more_members_than_the_buffer_holds_lists_them_all() {
        let t = 9011;
        let mut root = spawn("cmd", &["/c", "ping -n 30 127.0.0.1 >nul"]);
        WinProc.track(t, root.id());
        wait_for("the ping", || pings(t).first().copied());
        let job = handle(jobs().get(&t).unwrap().job.unwrap());
        let all = job_members(job);
        assert!(all.len() >= 2, "{all:?}");
        // Room for one pid.
        assert_eq!(members_with_room(job, 2).len(), all.len());
        WinProc.kill(t);
        let _ = root.wait();
        WinProc.forget(t);
    }

    #[test]
    fn a_reused_pid_is_not_killed_by_taskkill() {
        let mut other = ping();
        let pid = other.id();
        // A ticket whose root is outside any job is the one case that kills by pid.
        let entry = |start| Entry {
            job: None,
            root: pid,
            start,
            inside: false,
        };
        let (t, newer) = (9008, 9012);
        let real = process_start(pid);
        // The ticket tracked another process under this pid (the pid was reused), or could not read its start.
        for stale in [real.map(|s| s + 1), None] {
            jobs().insert(t, entry(stale));
            assert!(!WinProc.client_alive(t));
            WinProc.kill(t);
            WinProc.kill_pid_tree(pid);
            std::thread::sleep(Duration::from_millis(300));
            assert!(
                other.try_wait().unwrap().is_none(),
                "taskkill hit a reused pid"
            );
        }
        // A later ticket of the new process does not change what the old ticket knows.
        jobs().insert(newer, entry(real));
        assert!(WinProc.client_alive(newer) && !WinProc.client_alive(t));
        // Tracked correctly, the same kill reaches the process.
        WinProc.kill(newer);
        assert!(other.wait().is_ok());
        WinProc.forget(t);
        WinProc.forget(newer);
    }
}
