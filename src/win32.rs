//! Isolated Win32 bindings for console interrupt handling (`CTRL_C_EVENT` / `CTRL_BREAK_EVENT`),
//! nested Job Object lifetime enforcement, and identity-verified OS process-tree management.

#![cfg_attr(windows, allow(unsafe_code))]

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::io::AsRawHandle;

#[cfg(windows)]
use windows_sys::{
    Win32::{
        Foundation::{CloseHandle, DuplicateHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE},
        System::{
            Console::{
                CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_SHUTDOWN_EVENT,
                GenerateConsoleCtrlEvent, SetConsoleCtrlHandler,
            },
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
            },
            Threading::{
                CREATE_NEW_PROCESS_GROUP, GetCurrentProcess, GetProcessTimes, OpenProcess,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
                QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
            },
        },
    },
    core::BOOL,
};

/// `CREATE_NEW_PROCESS_GROUP` creation flag on Windows (0 on other platforms).
#[cfg(windows)]
pub const CREATE_NEW_PROCESS_GROUP_FLAG: u32 = CREATE_NEW_PROCESS_GROUP;
#[cfg(not(windows))]
pub const CREATE_NEW_PROCESS_GROUP_FLAG: u32 = 0;

static CTRL_HANDLER_INIT: OnceLock<()> = OnceLock::new();
static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static INTERRUPT_SIGNAL: AtomicU32 = AtomicU32::new(u32::MAX);

/// Installs the process-wide Windows console control handler so `CTRL_C_EVENT` and
/// `CTRL_BREAK_EVENT` trigger orderly child teardown and temp/staging cleanup instead
/// of immediately terminating via `ExitProcess(0xC000013A)` without running `Drop`.
pub fn install_ctrl_handler() {
    CTRL_HANDLER_INIT.get_or_init(|| {
        #[cfg(windows)]
        {
            // SAFETY: `console_ctrl_handler` has the exact `PHANDLER_ROUTINE` ABI and only
            // touches lock-free atomics before returning `1` (`TRUE`).
            unsafe {
                let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
            }
        }
    });
}

/// Returns `true` if a console interrupt (`Ctrl+C`, `Ctrl+Break`, console close/shutdown) arrived.
pub fn is_interrupted() -> bool {
    INTERRUPTED.load(Ordering::Acquire)
}

/// Human-readable description of the received console interrupt signal.
pub fn interrupt_signal_name() -> &'static str {
    #[cfg(windows)]
    {
        match INTERRUPT_SIGNAL.load(Ordering::Acquire) {
            CTRL_C_EVENT => "CTRL_C_EVENT",
            CTRL_BREAK_EVENT => "CTRL_BREAK_EVENT",
            CTRL_CLOSE_EVENT => "CTRL_CLOSE_EVENT",
            CTRL_SHUTDOWN_EVENT => "CTRL_SHUTDOWN_EVENT",
            _ => "console_interrupt",
        }
    }
    #[cfg(not(windows))]
    {
        "interrupt"
    }
}

#[cfg(windows)]
unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_SHUTDOWN_EVENT => {
            let _ = INTERRUPT_SIGNAL.compare_exchange(
                u32::MAX,
                ctrl_type,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
            INTERRUPTED.store(true, Ordering::Release);
            1
        }
        _ => 0,
    }
}

/// Sends `CTRL_BREAK_EVENT` strictly to the specified Windows process group ID.
#[cfg(windows)]
pub fn send_ctrl_break_to_group(process_group_id: u32) -> std::io::Result<()> {
    // SAFETY: Targets only `process_group_id` (must be non-zero so it is not broadcast).
    if process_group_id == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to broadcast CTRL_BREAK_EVENT to process_group_id 0",
        ));
    }
    let ok = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, process_group_id) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Uniquely identifies an OS process instance across PID reuse using its PID,
/// kernel creation timestamp (100 ns ticks since 1601-01-01 on Windows), and image path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub creation_time_100ns: u64,
    pub image_path: Option<PathBuf>,
}

/// Evaluates whether a live process handle (whose queried identity is `actual` and
/// Job Object membership is `in_job`) may safely be terminated on behalf of a tracked
/// process `expected`.
///
/// Ownership rules:
/// - When a Job Object is active (`job_active == true`), Job membership is authoritative:
///   a process that is NOT confirmed in our Job (`in_job != Some(true)`) must never be
///   terminated by historical PID.
/// - Otherwise (fallback without Job), termination is allowed ONLY when `actual` is
///   present and matches `expected` on PID, non-zero creation timestamp, and normalized
///   executable image path (whenever either side carries an image path).
pub fn should_terminate_by_identity(
    expected: &ProcessIdentity,
    actual: Option<&ProcessIdentity>,
    job_active: bool,
    in_job: Option<bool>,
) -> bool {
    if job_active {
        return in_job == Some(true);
    }
    let Some(actual) = actual else {
        return false;
    };
    if actual.pid != expected.pid {
        return false;
    }
    if expected.creation_time_100ns == 0
        || actual.creation_time_100ns != expected.creation_time_100ns
    {
        return false;
    }
    match (&expected.image_path, &actual.image_path) {
        (Some(exp_p), Some(act_p)) => normalized_image_paths_equal(exp_p, act_p),
        (None, None) => true,
        // Refuse when one side has an image path and the other cannot be verified.
        _ => false,
    }
}

fn normalized_image_paths_equal(a: &Path, b: &Path) -> bool {
    let clean = |p: &Path| {
        let s = p.to_string_lossy();
        let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
        stripped.replace('\\', "/")
    };
    let sa = clean(a);
    let sb = clean(b);
    if cfg!(windows) {
        sa.eq_ignore_ascii_case(&sb)
    } else {
        sa == sb
    }
}

fn exe_names_equal(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Owned Win32 process handle keeping the kernel process object pinned so its PID
/// cannot be reused by an unrelated process while tracked.
pub struct OwnedProcessHandle {
    #[cfg(windows)]
    handle: HANDLE,
    #[cfg(windows)]
    can_terminate: bool,
}

// SAFETY: Win32 kernel process handles are process-wide and safe for concurrent
// read-only kernel queries (`GetProcessTimes`, `WaitForSingleObject`,
// `QueryFullProcessImageNameW`) while owned by `OwnedProcessHandle`.
#[cfg(windows)]
unsafe impl Send for OwnedProcessHandle {}
#[cfg(windows)]
unsafe impl Sync for OwnedProcessHandle {}

/// Duplicates a read-only (`PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE`)
/// handle directly from a spawned `Child` without PID lookup so background polling
/// threads can pin `root_pid` and inspect exit timestamps without TOCTOU races.
pub fn duplicate_child_handle(child: &Child) -> Option<OwnedProcessHandle> {
    #[cfg(windows)]
    {
        let mut dup: HANDLE = std::ptr::null_mut();
        // SAFETY: Duplicates `child`'s valid kernel process handle into the current
        // process with non-inheritable query/synchronize rights.
        let ok = unsafe {
            let current = GetCurrentProcess();
            DuplicateHandle(
                current,
                child.as_raw_handle() as HANDLE,
                current,
                &raw mut dup,
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                0,
            )
        };
        if ok == 0 || dup.is_null() {
            None
        } else {
            Some(OwnedProcessHandle {
                handle: dup,
                can_terminate: false,
            })
        }
    }
    #[cfg(not(windows))]
    {
        let _ = child;
        None
    }
}

impl OwnedProcessHandle {
    #[cfg(windows)]
    fn raw(&self) -> HANDLE {
        self.handle
    }

    /// Waits up to `timeout` for the referenced process to exit.
    pub fn wait(&self, timeout: Duration) -> bool {
        #[cfg(windows)]
        {
            let ms = timeout.as_millis().min(u128::from(u32::MAX)) as u32;
            // SAFETY: `self.handle` is a valid process handle opened with `PROCESS_SYNCHRONIZE`.
            let res = unsafe { WaitForSingleObject(self.handle, ms) };
            res == 0
        }
        #[cfg(not(windows))]
        {
            let _ = timeout;
            true
        }
    }
}

impl Drop for OwnedProcessHandle {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            // SAFETY: `self.handle` is owned exclusively by `Self` and closed once on drop.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

/// Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so all
/// child and grandchild processes (`nsh.exe`, `cargo.exe`, `nsh-windows-host.exe`)
/// are guaranteed to terminate with the recording session.
pub struct ChildJob {
    #[cfg(windows)]
    handle: HANDLE,
}

// SAFETY: Win32 Job Object handles are process-wide kernel handles and safe for concurrent
// `IsProcessInJob` / `TerminateJobObject` queries across threads while `ChildJob` is alive.
#[cfg(windows)]
unsafe impl Send for ChildJob {}
#[cfg(windows)]
unsafe impl Sync for ChildJob {}

impl ChildJob {
    /// Creates a kill-on-close Job Object and assigns `child` to it.
    pub fn attach(child: &Child) -> Option<Self> {
        #[cfg(windows)]
        {
            // SAFETY: Creates an unnamed Job Object, enables `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`,
            // and assigns `child`'s valid process handle. Closes the job handle on any failure.
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return None;
                }
                let mut limit_info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                limit_info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&raw const limit_info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    let _ = CloseHandle(job);
                    return None;
                }
                let proc_handle = child.as_raw_handle() as HANDLE;
                if AssignProcessToJobObject(job, proc_handle) == 0 {
                    let _ = CloseHandle(job);
                    return None;
                }
                Some(Self { handle: job })
            }
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            None
        }
    }

    /// Terminates every process currently inside this Job Object.
    pub fn terminate(&self) {
        #[cfg(windows)]
        {
            // SAFETY: `self.handle` is a valid open Job Object handle owned by `Self`.
            unsafe {
                let _ = TerminateJobObject(self.handle, 1);
            }
        }
    }

    /// Checks whether the process referenced by `proc_handle` belongs to this Job Object.
    #[cfg(windows)]
    fn contains_process(&self, proc_handle: HANDLE) -> Option<bool> {
        let mut result: BOOL = 0;
        // SAFETY: Both `proc_handle` and `self.handle` are valid kernel handles.
        let ok = unsafe { IsProcessInJob(proc_handle, self.handle, &raw mut result) };
        if ok == 0 { None } else { Some(result != 0) }
    }
}

impl Drop for ChildJob {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            // SAFETY: `self.handle` is closed exactly once on drop.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

/// Snapshot of one live descendant process observed in the OS process table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedDescendant {
    pub pid: u32,
    pub parent_pid: u32,
    pub exe_name: String,
    pub exe_path: Option<PathBuf>,
}

/// Verified descendant tracked during a recording session, retaining its original
/// process handle (when obtainable) and immutable `ProcessIdentity`.
pub struct TrackedDescendant<H = OwnedProcessHandle> {
    pub identity: ProcessIdentity,
    pub parent_pid: u32,
    pub exe_name: String,
    pub in_job: Option<bool>,
    handle: Option<H>,
}

impl<H> TrackedDescendant<H> {
    /// Constructs a tracked record with no pinned OS handle (used to exercise fallback
    /// PID-reverification teardown behavior in tests).
    pub fn without_handle(identity: ProcessIdentity, parent_pid: u32, exe_name: String) -> Self {
        Self {
            identity,
            parent_pid,
            exe_name,
            in_job: None,
            handle: None,
        }
    }

    /// Returns `true` if this entry still holds an open OS handle pinning its PID.
    pub fn has_handle(&self) -> bool {
        self.handle.is_some()
    }
}

/// Abstract OS process-table and handle operations used by descendant verification and
/// fallback teardown so TOCTOU PID-reuse races can be verified deterministically in tests.
pub trait ProcessOps {
    type Handle;

    /// Returns `(pid, parent_pid, exe_name)` for currently running processes.
    fn snapshot_processes(&self) -> Vec<(u32, u32, String)>;

    /// Opens a process handle pinning `pid` in the OS.
    fn open_process(&self, pid: u32, request_terminate: bool) -> Option<Self::Handle>;

    /// Returns `true` iff `handle` holds termination permission.
    fn can_terminate(&self, handle: &Self::Handle) -> bool;

    /// Queries the immutable kernel `ProcessIdentity` directly from an already-open handle.
    fn query_identity(&self, handle: &Self::Handle, pid: u32) -> Option<ProcessIdentity>;

    /// Returns the process's kernel exit timestamp (100 ns ticks) ONLY if it has already
    /// exited; returns `None` if still running or unverifiable.
    fn query_exit_time_if_exited(&self, handle: &Self::Handle) -> Option<u64>;

    /// Checks whether the process referenced by `handle` belongs to the active Job Object.
    fn query_in_job(&self, handle: &Self::Handle) -> Option<bool>;

    /// Post-open live parent lookup for `pid` executed AFTER `open_process(pid)` has pinned
    /// the candidate's kernel object, returning `(actual_parent_pid, actual_exe_name)`.
    fn query_live_parent(&self, pid: u32) -> Option<(u32, String)>;

    /// Terminates a process through its already-verified open handle.
    fn terminate_handle(&self, handle: &Self::Handle) -> bool;

    /// Fallback PID-based termination that re-opens and re-verifies `expected` before terminating.
    fn terminate_pid_verified(&self, expected: &ProcessIdentity, job_active: bool) -> bool;

    /// Waits up to `timeout` for the process referenced by `handle` to exit.
    fn wait_handle(&self, handle: &Self::Handle, timeout: Duration) -> bool;
}

/// Core descendant verification loop shared by the real Win32 backend and deterministic tests.
///
/// Ownership guarantees:
/// - With a Job Object (`job_active == true`): requires `query_in_job(&owned) == Some(true)`
///   plus monotonic creation time before admitting or descending into children.
/// - Without a Job Object (`job_active == false`): requires a pinned root handle and non-zero
///   creation time; opens the candidate handle FIRST (pinning its PID in the kernel), queries
///   its kernel identity (requiring non-zero creation time and image path), then performs a
///   **post-open** `query_live_parent(kid_pid)` check while BOTH the parent handle and candidate
///   handle are simultaneously open, verifying `live_ppid == parent_pid`, monotonic creation
///   time (`kid_ctime >= root_ctime.max(parent_ctime)` and `kid_ctime <= parent_exit_time` if
///   parent exited), and image filename match. Any failure rejects the candidate without
///   admitting it to `tracked` or descending into its children.
pub fn sample_verified_descendants_with_ops<O: ProcessOps>(
    ops: &O,
    root_pid: u32,
    root_handle: Option<&O::Handle>,
    root_identity: Option<&ProcessIdentity>,
    job_active: bool,
    tracked: &mut HashMap<u32, TrackedDescendant<O::Handle>>,
) -> Vec<(String, Option<PathBuf>)> {
    let entries = ops.snapshot_processes();
    if !entries.is_empty() {
        let root_ctime = root_identity.map(|id| id.creation_time_100ns).unwrap_or(0);
        let can_admit_without_job = root_ctime > 0 && root_handle.is_some();
        if job_active || can_admit_without_job {
            let mut children_by_parent: HashMap<u32, Vec<(u32, String)>> = HashMap::new();
            for (pid, ppid, name) in entries {
                if pid != 0 && pid != ppid {
                    children_by_parent
                        .entry(ppid)
                        .or_default()
                        .push((pid, name));
                }
            }

            let root_exit = root_handle.and_then(|h| ops.query_exit_time_if_exited(h));
            let mut visited: HashSet<u32> = HashSet::new();
            visited.insert(root_pid);
            let mut queue: VecDeque<(u32, u64, Option<u64>)> = VecDeque::new();
            queue.push_back((root_pid, root_ctime, root_exit));

            while let Some((parent_pid, parent_ctime, parent_exit)) = queue.pop_front() {
                let Some(kids) = children_by_parent.get(&parent_pid) else {
                    continue;
                };
                for (kid_pid, kid_name) in kids {
                    if !visited.insert(*kid_pid) {
                        continue;
                    }
                    if let Some(existing) = tracked.get(kid_pid) {
                        // Without a Job Object, only descend through already-tracked parents
                        // whose PID is still pinned by an open handle.
                        if job_active || existing.handle.is_some() {
                            let existing_exit = existing
                                .handle
                                .as_ref()
                                .and_then(|h| ops.query_exit_time_if_exited(h));
                            queue.push_back((
                                *kid_pid,
                                existing.identity.creation_time_100ns,
                                existing_exit,
                            ));
                        }
                        continue;
                    }

                    let Some(owned) = ops.open_process(*kid_pid, !job_active) else {
                        continue;
                    };
                    let Some(identity) = ops.query_identity(&owned, *kid_pid) else {
                        continue;
                    };
                    if identity.pid != *kid_pid {
                        continue;
                    }

                    if job_active {
                        let in_job = ops.query_in_job(&owned);
                        if in_job != Some(true) {
                            continue;
                        }
                        let min_ctime = root_ctime.max(parent_ctime);
                        if min_ctime > 0
                            && (identity.creation_time_100ns == 0
                                || identity.creation_time_100ns < min_ctime)
                        {
                            continue;
                        }
                        let kid_ctime = identity.creation_time_100ns;
                        let kid_exit = ops.query_exit_time_if_exited(&owned);
                        tracked.insert(
                            *kid_pid,
                            TrackedDescendant {
                                identity,
                                parent_pid,
                                exe_name: kid_name.clone(),
                                in_job,
                                handle: Some(owned),
                            },
                        );
                        queue.push_back((*kid_pid, kid_ctime, kid_exit));
                    } else {
                        // Fallback without a Job Object: reject unless full identity and
                        // post-open live parent relationship are both positively confirmed
                        // while parent and candidate handles are simultaneously open.
                        if identity.creation_time_100ns == 0 || identity.image_path.is_none() {
                            continue;
                        }
                        let Some((live_ppid, live_name)) = ops.query_live_parent(*kid_pid) else {
                            continue;
                        };
                        if live_ppid != parent_pid {
                            continue;
                        }
                        let min_ctime = root_ctime.max(parent_ctime);
                        if min_ctime == 0 || identity.creation_time_100ns < min_ctime {
                            continue;
                        }
                        let effective_parent_exit = parent_exit.or_else(|| {
                            if parent_pid == root_pid {
                                root_handle.and_then(|h| ops.query_exit_time_if_exited(h))
                            } else {
                                tracked
                                    .get(&parent_pid)
                                    .and_then(|p| p.handle.as_ref())
                                    .and_then(|h| ops.query_exit_time_if_exited(h))
                            }
                        });
                        if let Some(p_exit) = effective_parent_exit
                            && identity.creation_time_100ns > p_exit
                        {
                            continue;
                        }
                        if let Some(ref img_path) = identity.image_path
                            && let Some(file_name) = img_path.file_name().and_then(|s| s.to_str())
                            && !live_name.is_empty()
                            && !exe_names_equal(file_name, &live_name)
                        {
                            continue;
                        }

                        let kid_ctime = identity.creation_time_100ns;
                        let kid_exit = ops.query_exit_time_if_exited(&owned);
                        tracked.insert(
                            *kid_pid,
                            TrackedDescendant {
                                identity,
                                parent_pid,
                                exe_name: if live_name.is_empty() {
                                    kid_name.clone()
                                } else {
                                    live_name
                                },
                                in_job: None,
                                handle: Some(owned),
                            },
                        );
                        queue.push_back((*kid_pid, kid_ctime, kid_exit));
                    }
                }
            }
        }
    }

    tracked
        .values()
        .map(|d| (d.exe_name.clone(), d.identity.image_path.clone()))
        .collect()
}

/// Fallback teardown strictly when no Job Object is active: terminates verified descendants
/// through their original held handles (after re-verifying identity) or via identity-verified
/// PID reopening when no terminate-capable handle was held.
pub fn terminate_tracked_fallback_with_ops<O: ProcessOps>(
    ops: &O,
    tracked: &HashMap<u32, TrackedDescendant<O::Handle>>,
    job_active: bool,
) {
    if job_active {
        return;
    }
    for desc in tracked.values() {
        if let Some(ref owned) = desc.handle
            && ops.can_terminate(owned)
        {
            let actual = ops.query_identity(owned, desc.identity.pid);
            if should_terminate_by_identity(&desc.identity, actual.as_ref(), false, None) {
                let _ = ops.terminate_handle(owned);
            }
        } else {
            let _ = ops.terminate_pid_verified(&desc.identity, false);
        }
    }
}

#[cfg(windows)]
struct Win32ProcessOps<'a> {
    job: Option<&'a ChildJob>,
}

#[cfg(windows)]
impl ProcessOps for Win32ProcessOps<'_> {
    type Handle = OwnedProcessHandle;

    fn snapshot_processes(&self) -> Vec<(u32, u32, String)> {
        snapshot_all_processes()
    }

    fn open_process(&self, pid: u32, request_terminate: bool) -> Option<Self::Handle> {
        open_tracked_process(pid, request_terminate)
    }

    fn can_terminate(&self, handle: &Self::Handle) -> bool {
        handle.can_terminate
    }

    fn query_identity(&self, handle: &Self::Handle, pid: u32) -> Option<ProcessIdentity> {
        query_process_identity_from_handle(handle.raw(), pid)
    }

    fn query_exit_time_if_exited(&self, handle: &Self::Handle) -> Option<u64> {
        query_exit_time_if_exited_from_handle(handle.raw())
    }

    fn query_in_job(&self, handle: &Self::Handle) -> Option<bool> {
        self.job.and_then(|j| j.contains_process(handle.raw()))
    }

    fn query_live_parent(&self, pid: u32) -> Option<(u32, String)> {
        query_live_parent_by_snapshot(pid)
    }

    fn terminate_handle(&self, handle: &Self::Handle) -> bool {
        // SAFETY: Caller verified `handle.can_terminate` and re-verified process identity.
        unsafe { TerminateProcess(handle.raw(), 1) != 0 }
    }

    fn terminate_pid_verified(&self, expected: &ProcessIdentity, job_active: bool) -> bool {
        terminate_pid_if_identity_matches(expected, if job_active { self.job } else { None })
    }

    fn wait_handle(&self, handle: &Self::Handle, timeout: Duration) -> bool {
        handle.wait(timeout)
    }
}

/// Queries the immutable `ProcessIdentity` of a spawned `Child` directly from its own
/// OS process handle without reopening by PID.
pub fn query_child_identity(child: &Child) -> Option<ProcessIdentity> {
    #[cfg(windows)]
    {
        let handle = child.as_raw_handle() as HANDLE;
        query_process_identity_from_handle(handle, child.id())
    }
    #[cfg(not(windows))]
    {
        Some(ProcessIdentity {
            pid: child.id(),
            creation_time_100ns: 1,
            image_path: None,
        })
    }
}

/// Walks the live OS process table rooted at `root_pid` and returns all active descendant
/// processes (`root_pid` excluded) together with their full kernel executable paths.
pub fn observe_descendant_processes(root_pid: u32) -> Vec<ObservedDescendant> {
    #[cfg(windows)]
    {
        let entries = snapshot_all_processes();
        if entries.is_empty() {
            return Vec::new();
        }
        let mut children_by_parent: HashMap<u32, Vec<(u32, String)>> = HashMap::new();
        for (pid, ppid, name) in entries {
            if pid != 0 && pid != ppid {
                children_by_parent
                    .entry(ppid)
                    .or_default()
                    .push((pid, name));
            }
        }

        let mut visited: HashSet<u32> = HashSet::new();
        visited.insert(root_pid);
        let mut queue: VecDeque<u32> = VecDeque::new();
        queue.push_back(root_pid);

        let mut descendants = Vec::new();
        while let Some(parent) = queue.pop_front() {
            let Some(kids) = children_by_parent.get(&parent) else {
                continue;
            };
            for (kid_pid, kid_name) in kids {
                if visited.insert(*kid_pid) {
                    queue.push_back(*kid_pid);
                    let exe_path = query_process_image_path(*kid_pid);
                    descendants.push(ObservedDescendant {
                        pid: *kid_pid,
                        parent_pid: parent,
                        exe_name: kid_name.clone(),
                        exe_path,
                    });
                }
            }
        }
        descendants
    }
    #[cfg(not(windows))]
    {
        let _ = root_pid;
        Vec::new()
    }
}

/// Samples active descendants of `root_pid`, verifies each newly observed process's
/// ownership (via Job Object membership when `job` is present, or post-open live parent
/// verification + monotonic creation/exit timestamps + image filename match otherwise), and
/// retains open process handles in `tracked` so PIDs cannot be silently reused before teardown.
///
/// Returns the `(exe_name, exe_path)` of every verified descendant in `tracked`.
pub fn sample_verified_descendants(
    root_pid: u32,
    root_handle: Option<&OwnedProcessHandle>,
    root_identity: Option<&ProcessIdentity>,
    job: Option<&ChildJob>,
    tracked: &mut HashMap<u32, TrackedDescendant>,
) -> Vec<(String, Option<PathBuf>)> {
    #[cfg(windows)]
    {
        let ops = Win32ProcessOps { job };
        sample_verified_descendants_with_ops(
            &ops,
            root_pid,
            root_handle,
            root_identity,
            job.is_some(),
            tracked,
        )
    }
    #[cfg(not(windows))]
    {
        let _ = (root_pid, root_handle, root_identity, job, tracked);
        Vec::new()
    }
}

/// Fallback PID-based termination guard: reopens `expected.pid`, queries its live kernel
/// identity (and Job membership when `job` is provided), and ONLY terminates if
/// [`should_terminate_by_identity`] confirms it is the exact same process instance.
///
/// Returns `true` iff termination was actually issued; returns `false` when the PID has
/// exited, been reused by a different process, cannot be verified, or is outside `job`.
pub fn terminate_pid_if_identity_matches(
    expected: &ProcessIdentity,
    job: Option<&ChildJob>,
) -> bool {
    #[cfg(windows)]
    {
        // SAFETY: Opens process by PID strictly to query identity and Job membership first;
        // `TerminateProcess` is only called after `should_terminate_by_identity` succeeds.
        unsafe {
            let h = OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
                0,
                expected.pid,
            );
            if h.is_null() {
                return false;
            }
            let actual = query_process_identity_from_handle(h, expected.pid);
            let in_job = job.and_then(|j| j.contains_process(h));
            let allowed =
                should_terminate_by_identity(expected, actual.as_ref(), job.is_some(), in_job);
            let terminated = if allowed {
                TerminateProcess(h, 1) != 0
            } else {
                false
            };
            let _ = CloseHandle(h);
            terminated
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (expected, job);
        false
    }
}

/// Terminates `child` and all ownership-verified descendants using the Job Object (when
/// attached) and original held process handles, then waits up to `max_wait` on those exact
/// handles for exit so no child holds locks on staging PNGs or `.nsh/` temporary files.
///
/// Never blindly kills arbitrary historical PIDs or invokes `taskkill /PID`.
pub fn terminate_tree_and_wait(
    root_pid: u32,
    root_handle: Option<&OwnedProcessHandle>,
    root_identity: Option<&ProcessIdentity>,
    tracked: &mut HashMap<u32, TrackedDescendant>,
    job: Option<&ChildJob>,
    child: &mut Child,
    max_wait: Duration,
) {
    #[cfg(windows)]
    {
        let ops = Win32ProcessOps { job };
        // Capture any last-moment verified descendants while their handles are still alive.
        let _ = sample_verified_descendants_with_ops(
            &ops,
            root_pid,
            root_handle,
            root_identity,
            job.is_some(),
            tracked,
        );

        // 1. Primary path: terminate the Job Object atomically (zero PID lookup).
        if let Some(j) = job {
            j.terminate();
        }

        // 2. Terminate the root child directly via its owned `Child` process handle.
        let _ = child.kill();

        // 3. Fallback path ONLY when no Job Object is attached: terminate tracked descendants
        // strictly through their original held handles (or identity-verified fallback).
        terminate_tracked_fallback_with_ops(&ops, tracked, job.is_some());

        // 4. Wait on `child` and all original held descendant handles until exit or deadline.
        let deadline = Instant::now() + max_wait;
        loop {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) if Instant::now() >= deadline => break,
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            }
        }

        for desc in tracked.values() {
            if let Some(ref owned) = desc.handle {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if !remaining.is_zero() {
                    let _ = ops.wait_handle(owned, remaining);
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (root_pid, root_handle, root_identity, tracked, job);
        let _ = child.kill();
        let deadline = Instant::now() + max_wait;
        loop {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) if Instant::now() >= deadline => break,
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }
}

/// Removes a file, retrying briefly on transient Windows sharing-violation / handle-rundown delays.
pub fn remove_file_resilient(path: &Path) {
    if !path.exists() {
        return;
    }
    for attempt in 0..15 {
        match std::fs::remove_file(path) {
            Ok(()) => return,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) if attempt < 14 => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return,
        }
    }
}

/// Removes a directory tree, retrying briefly on transient Windows handle-rundown delays.
pub fn remove_dir_all_resilient(path: &Path) {
    if !path.exists() {
        return;
    }
    for attempt in 0..15 {
        match std::fs::remove_dir_all(path) {
            Ok(()) => return,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) if attempt < 14 => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return,
        }
    }
}

#[cfg(windows)]
fn open_tracked_process(pid: u32, request_terminate: bool) -> Option<OwnedProcessHandle> {
    // SAFETY: Opens `pid` with limited query/synchronize rights (plus terminate only when
    // no Job Object is attached) and wraps the resulting handle in `OwnedProcessHandle`.
    unsafe {
        if request_terminate {
            let h = OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
                0,
                pid,
            );
            if !h.is_null() {
                return Some(OwnedProcessHandle {
                    handle: h,
                    can_terminate: true,
                });
            }
        }
        let h = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        );
        if !h.is_null() {
            return Some(OwnedProcessHandle {
                handle: h,
                can_terminate: false,
            });
        }
        None
    }
}

#[cfg(windows)]
fn query_process_identity_from_handle(handle: HANDLE, pid: u32) -> Option<ProcessIdentity> {
    // SAFETY: Queries creation timestamp and full Win32 executable path from an already-open
    // process handle with `PROCESS_QUERY_LIMITED_INFORMATION`.
    unsafe {
        let mut creation: FILETIME = std::mem::zeroed();
        let mut exit: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        if GetProcessTimes(
            handle,
            &raw mut creation,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        ) == 0
        {
            return None;
        }
        let creation_time_100ns =
            (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
        let image_path = query_image_path_from_handle(handle);
        Some(ProcessIdentity {
            pid,
            creation_time_100ns,
            image_path,
        })
    }
}

#[cfg(windows)]
fn query_exit_time_if_exited_from_handle(handle: HANDLE) -> Option<u64> {
    // SAFETY: Verifies the process has actually exited via `WaitForSingleObject(handle, 0) == 0`
    // before reading `exit` from `GetProcessTimes`, because `exit` is undefined while running.
    unsafe {
        if WaitForSingleObject(handle, 0) != 0 {
            return None;
        }
        let mut creation: FILETIME = std::mem::zeroed();
        let mut exit: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        if GetProcessTimes(
            handle,
            &raw mut creation,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        ) == 0
        {
            return None;
        }
        let exit_100ns = (u64::from(exit.dwHighDateTime) << 32) | u64::from(exit.dwLowDateTime);
        if exit_100ns == 0 {
            None
        } else {
            Some(exit_100ns)
        }
    }
}

#[cfg(windows)]
fn query_live_parent_by_snapshot(pid: u32) -> Option<(u32, String)> {
    // Takes a fresh Toolhelp32 snapshot AFTER the caller already holds an open handle pinning
    // `pid`, so any entry matching `pid` is guaranteed to describe that exact kernel process
    // instance rather than a previously exited process whose PID was recycled.
    snapshot_all_processes()
        .into_iter()
        .find(|(entry_pid, _, _)| *entry_pid == pid)
        .map(|(_, ppid, name)| (ppid, name))
}

#[cfg(windows)]
fn query_image_path_from_handle(handle: HANDLE) -> Option<PathBuf> {
    // SAFETY: Queries Win32 image path into a heap UTF-16 buffer from a valid process handle.
    unsafe {
        let mut buf = vec![0u16; 2048];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        if ok == 0 || len == 0 {
            return None;
        }
        Some(PathBuf::from(String::from_utf16_lossy(
            &buf[..len as usize],
        )))
    }
}

#[cfg(windows)]
fn snapshot_all_processes() -> Vec<(u32, u32, String)> {
    // SAFETY: Standard Win32 Toolhelp32 process enumeration with `dwSize` initialized before
    // `Process32FirstW`, reading null-terminated UTF-16 `szExeFile`, and closing snapshot handle.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return Vec::new();
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

        let mut out = Vec::new();
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let nul_pos = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..nul_pos]);
                out.push((entry.th32ProcessID, entry.th32ParentProcessID, name));
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        out
    }
}

#[cfg(windows)]
fn query_process_image_path(pid: u32) -> Option<PathBuf> {
    // SAFETY: Opens `pid` with `PROCESS_QUERY_LIMITED_INFORMATION`, queries its Win32 path into a
    // UTF-16 buffer via `QueryFullProcessImageNameW`, and closes the process handle.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let path = query_image_path_from_handle(handle);
        let _ = CloseHandle(handle);
        path
    }
}
