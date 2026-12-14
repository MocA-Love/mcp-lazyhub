//! The few OS calls the standard library does not expose.

use std::sync::atomic::{AtomicBool, Ordering};

pub static STOP: AtomicBool = AtomicBool::new(false);

pub const WINDOWS: bool = cfg!(windows);

// ---- unix

#[cfg(unix)]
mod imp {
    use super::STOP;
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::sync::atomic::Ordering;

    #[repr(C)]
    struct Tm {
        sec: i32,
        min: i32,
        hour: i32,
        mday: i32,
        mon: i32,
        year: i32,
        wday: i32,
        yday: i32,
        isdst: i32,
        gmtoff: i64,
        zone: *const i8,
    }

    extern "C" {
        fn setsid() -> i32;
        fn kill(pid: i32, sig: i32) -> i32;
        fn signal(sig: i32, handler: usize) -> usize;
        fn time(t: *mut i64) -> i64;
        fn localtime_r(t: *const i64, out: *mut Tm) -> *mut Tm;
        fn getuid() -> u32;
        fn getrlimit(resource: i32, rlim: *mut RLimit) -> i32;
        fn setrlimit(resource: i32, rlim: *const RLimit) -> i32;
    }

    #[repr(C)]
    struct RLimit {
        cur: u64,
        max: u64,
    }

    /// Raise the open-file limit as far as allowed. launchd starts agents with a soft limit of
    /// 256, and every session holds a socket, so a hub with ~250 sessions could not start a
    /// server any more. Returns (old soft limit, new soft limit).
    pub fn raise_fd_limit() -> (u64, u64) {
        const NOFILE: i32 = if cfg!(target_os = "macos") { 8 } else { 7 };
        // macOS refuses values above OPEN_MAX (10240) even when the hard limit is unlimited
        let want: u64 = if cfg!(target_os = "macos") { 10240 } else { 65536 };
        unsafe {
            let mut r = RLimit { cur: 0, max: 0 };
            if getrlimit(NOFILE, &mut r) != 0 {
                return (0, 0);
            }
            let old = r.cur;
            let target = want.min(r.max).max(old);
            if target > old {
                let new = RLimit { cur: target, max: r.max };
                if setrlimit(NOFILE, &new) == 0 {
                    return (old, target);
                }
            }
            (old, old)
        }
    }

    pub fn os_prefers_japanese() -> bool {
        false
    }

    pub fn uid() -> u32 {
        unsafe { getuid() }
    }

    extern "C" fn on_signal(_: i32) {
        STOP.store(true, Ordering::SeqCst);
    }

    pub fn install_stop_handler() {
        unsafe {
            signal(15, on_signal as *const () as usize); // SIGTERM
            signal(2, on_signal as *const () as usize); // SIGINT
        }
    }

    /// Run the child in its own session, like Python's start_new_session=True.
    pub fn detach(cmd: &mut Command) {
        unsafe {
            cmd.pre_exec(|| {
                setsid();
                Ok(())
            });
        }
    }

    pub fn kill_tree(pid: u32) {
        unsafe {
            if kill(-(pid as i32), 9) != 0 {
                kill(pid as i32, 9);
            }
        }
    }

    pub fn local_time() -> String {
        unsafe {
            let mut t = 0i64;
            time(&mut t);
            let mut tm: Tm = std::mem::zeroed();
            localtime_r(&t, &mut tm);
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                tm.year + 1900,
                tm.mon + 1,
                tm.mday,
                tm.hour,
                tm.min,
                tm.sec
            )
        }
    }

    pub fn random_bytes(buf: &mut [u8]) -> bool {
        use std::io::Read;
        std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).is_ok()
    }

    pub fn bind_children_to_hub() {}
}

// ---- windows

#[cfg(windows)]
mod imp {
    use super::STOP;
    use std::process::Command;
    use std::sync::atomic::Ordering;

    #[repr(C)]
    struct SystemTime {
        year: u16,
        month: u16,
        dow: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        ms: u16,
    }

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimit {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimit {
        basic: BasicLimit,
        io: [u64; 6],
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetLocalTime(out: *mut SystemTime);
        fn SetConsoleCtrlHandler(handler: usize, add: i32) -> i32;
        fn CreateJobObjectW(attrs: *const u8, name: *const u16) -> isize;
        fn SetInformationJobObject(job: isize, class: i32, info: *const u8, len: u32) -> i32;
        fn AssignProcessToJobObject(job: isize, process: isize) -> i32;
        fn GetCurrentProcess() -> isize;
        fn GetUserDefaultUILanguage() -> u16;
    }

    /// True when the user's Windows display language is Japanese.
    pub fn os_prefers_japanese() -> bool {
        unsafe { GetUserDefaultUILanguage() & 0x3ff == 0x11 }
    }

    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(alg: isize, buf: *mut u8, len: u32, flags: u32) -> i32;
    }

    extern "system" fn on_ctrl(_: u32) -> i32 {
        STOP.store(true, Ordering::SeqCst);
        1
    }

    pub fn install_stop_handler() {
        unsafe {
            SetConsoleCtrlHandler(on_ctrl as *const () as usize, 1);
        }
    }

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// Start MCP servers without a console window of their own.
    pub fn raise_fd_limit() -> (u64, u64) {
        (0, 0)
    }

    pub fn detach(cmd: &mut Command) {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    pub fn kill_tree(pid: u32) {
        let mut cmd = Command::new("taskkill");
        cmd.args(["/T", "/F", "/PID", &pid.to_string()]);
        detach(&mut cmd);
        let _ = cmd.output();
    }

    pub fn local_time() -> String {
        unsafe {
            let mut t: SystemTime = std::mem::zeroed();
            GetLocalTime(&mut t);
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                t.year, t.month, t.day, t.hour, t.minute, t.second
            )
        }
    }

    pub fn random_bytes(buf: &mut [u8]) -> bool {
        // BCRYPT_USE_SYSTEM_PREFERRED_RNG
        unsafe { BCryptGenRandom(0, buf.as_mut_ptr(), buf.len() as u32, 2) == 0 }
    }

    /// Put the hub in a job object so that every MCP server dies with it.
    pub fn bind_children_to_hub() {
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job == 0 {
                return;
            }
            let mut info = ExtendedLimit::default();
            info.basic.limit_flags = 0x2000; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            SetInformationJobObject(
                job,
                9,
                &info as *const ExtendedLimit as *const u8,
                std::mem::size_of::<ExtendedLimit>() as u32,
            );
            AssignProcessToJobObject(job, GetCurrentProcess());
            // the handle is intentionally leaked: closing it would kill the children
        }
    }
}

pub use imp::*;

pub fn stopping() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Pick Japanese or English for messages meant for people. LAZYHUB_LANG overrides,
/// then the usual locale variables, then (on Windows) the display language.
pub fn japanese() -> bool {
    static JA: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *JA.get_or_init(|| {
        for key in ["LAZYHUB_LANG", "LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(v) = std::env::var(key) {
                if !v.is_empty() {
                    return v.to_ascii_lowercase().starts_with("ja");
                }
            }
        }
        os_prefers_japanese()
    })
}
