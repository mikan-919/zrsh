use super::*;

// POSIX process-control calls that Rust's standard library does not expose.
// These are Linux ABI declarations; zrsh targets POSIX systems but this build
// only needs the layout on the platforms we test (x86_64/aarch64 Linux).
extern "C" {
    pub(super) fn umask(mask: u32) -> u32;
    pub(super) fn times(buf: *mut Tms) -> i64;
    pub(super) fn sysconf(name: i32) -> i64;
    pub(super) fn getrlimit(resource: i32, rlim: *mut Rlimit) -> i32;
    pub(super) fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
    pub(super) fn fork() -> i32;
    pub(super) fn _exit(status: i32) -> !;
    pub(super) fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    pub(super) fn signal(sig: i32, handler: usize) -> usize;
    pub(super) fn close(fd: i32) -> i32;
    pub(super) fn raise(sig: i32) -> i32;
    pub(super) fn kill(pid: i32, sig: i32) -> i32;
    pub(super) fn dup2(old: i32, new: i32) -> i32;
    pub(super) fn access(path: *const u8, mode: i32) -> i32;
    pub(super) fn isatty(fd: i32) -> i32;
    pub(super) fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    pub(super) fn memfd_create(name: *const u8, flags: u32) -> i32;
    pub(super) fn setpgid(pid: i32, pgid: i32) -> i32;
    pub(super) fn getpgrp() -> i32;
    pub(super) fn tcsetpgrp(fd: i32, pgrp: i32) -> i32;
    pub(super) fn tcgetpgrp(fd: i32) -> i32;
    pub(super) fn siginterrupt(sig: i32, flag: i32) -> i32;
    pub(super) fn sigaction(sig: i32, act: *const SigAction, old: *mut SigAction) -> i32;
    pub(super) fn getuid() -> u32;
    pub(super) fn getgid() -> u32;
    pub(super) fn getegid() -> u32;
    pub(super) fn sigprocmask(how: i32, set: *const [u64; 16], old: *mut [u64; 16]) -> i32;
    pub(super) fn sigsuspend(mask: *const [u64; 16]) -> i32;
    pub(super) fn __errno_location() -> *mut i32;
    pub(super) fn geteuid() -> u32;
    pub(super) fn lseek(fd: i32, offset: i64, whence: i32) -> i64;
    #[link_name = "write"]
    pub(super) fn sys_write(fd: i32, buf: *const std::ffi::c_void, n: usize) -> isize;
    static environ: *const *const u8;
}

/// Look up `key` in the initial process `environ` without allocating.
/// Safe because `zrsh` never calls `setenv`/`putenv`/`unsetenv`.
pub(super) fn raw_getenv_bytes_raw(key: &[u8]) -> Option<&'static [u8]> {
    if key.is_empty() || key.contains(&b'=') || key.contains(&0) {
        return None;
    }
    let first = key[0];
    let n = key.len();
    unsafe {
        let mut p = environ;
        if p.is_null() {
            return None;
        }
        while !(*p).is_null() {
            let entry = *p;
            if *entry == first {
                let mut ok = true;
                for (i, &kb) in key.iter().enumerate().skip(1) {
                    if *entry.add(i) != kb {
                        ok = false;
                        break;
                    }
                }
                if ok && *entry.add(n) == b'=' {
                    let val = entry.add(n + 1);
                    return Some(std::ffi::CStr::from_ptr(val.cast()).to_bytes());
                }
            }
            p = p.add(1);
        }
    }
    None
}

pub(super) fn raw_env_iter() -> Vec<(&'static [u8], &'static [u8])> {
    let mut out = Vec::new();
    unsafe {
        let mut p = environ;
        if p.is_null() {
            return out;
        }
        while !(*p).is_null() {
            let slice = std::ffi::CStr::from_ptr((*p).cast()).to_bytes();
            if let Some(eq) = slice.iter().position(|&b| b == b'=') {
                out.push((&slice[..eq], &slice[eq + 1..]));
            }
            p = p.add(1);
        }
    }
    out
}

pub fn ignore_sigpipe() {
    unsafe {
        signal(SIGPIPE, SIG_IGN);
    }
}

pub fn raw_env_has(name: &str) -> bool {
    let key = encode(name);
    raw_getenv_bytes_raw(&key).is_some()
}

pub(super) fn raw_getenv_str(name: &str) -> Option<&'static str> {
    let key = encode(name);
    let bytes = raw_getenv_bytes_raw(&key)?;
    if !bytes.contains(&0) && !bytes.contains(&0xF4) {
        if let Ok(s) = std::str::from_utf8(bytes) {
            return Some(s);
        }
    }
    static DECODED: std::sync::OnceLock<HashMap<String, String>> = std::sync::OnceLock::new();
    let map = DECODED.get_or_init(|| {
        let mut m = HashMap::default();
        for (k, v) in raw_env_iter() {
            if v.contains(&0) || v.contains(&0xF4) || std::str::from_utf8(v).is_err() {
                m.entry(decode(k)).or_insert_with(|| decode(v));
            }
        }
        m
    });
    map.get(name).map(String::as_str)
}


#[repr(C)]
pub(super) struct Tms {
    pub(super) utime: i64,
    pub(super) stime: i64,
    pub(super) cutime: i64,
    pub(super) cstime: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Rlimit {
    pub(super) cur: u64,
    pub(super) max: u64,
}


/// `struct sigaction` (glibc and musl, Linux): only read here.
#[repr(C)]
pub(super) struct SigAction {
    pub(super) handler: usize,
    pub(super) mask: [u64; 16],
    pub(super) flags: i32,
    pub(super) restorer: usize,
}

pub(super) const _SC_CLK_TCK: i32 = 2;
pub(super) const RLIMIT_CPU: i32 = 0;
pub(super) const RLIMIT_FSIZE: i32 = 1;
pub(super) const RLIMIT_DATA: i32 = 2;
pub(super) const RLIMIT_STACK: i32 = 3;
pub(super) const RLIMIT_CORE: i32 = 4;
pub(super) const RLIMIT_RSS: i32 = 5;
pub(super) const RLIMIT_NPROC: i32 = 6;
pub(super) const RLIMIT_NOFILE: i32 = 7;
pub(super) const RLIMIT_MEMLOCK: i32 = 8;
pub(super) const RLIMIT_AS: i32 = 9;
pub(super) const RLIM_INFINITY: u64 = u64::MAX;
pub(super) const DEFAULT_COMMAND_PATH: &str = "/run/current-system/sw/bin:/bin:/usr/bin";
pub(super) const SEEK_CUR: i32 = 1;
pub(super) const SIGINT: i32 = 2;
pub(super) const SIGQUIT: i32 = 3;
pub(super) const SIGTERM: i32 = 15;
pub(super) const EINTR: i32 = 4;
pub(super) const SIGPIPE: i32 = 13;
pub(super) const SIGCHLD: i32 = 17;
pub(super) const SIGCONT: i32 = 18;
pub(super) const SIGSTOP: i32 = 19;
pub(super) const SIGTSTP: i32 = 20;
pub(super) const SIGTTIN: i32 = 21;
pub(super) const SIGTTOU: i32 = 22;
pub(super) const WNOHANG: i32 = 1;
pub(super) const WUNTRACED: i32 = 2;
pub(super) const WCONTINUED: i32 = 8;
pub(super) const SIG_DFL: usize = 0;
pub(super) const SIG_IGN: usize = 1;
pub(super) const SIG_BLOCK: i32 = 0;
pub(super) const SIG_SETMASK: i32 = 2;
pub(super) const ENOEXEC: i32 = 8;
pub(super) const MFD_CLOEXEC: u32 = 1;
pub(super) const F_SETFD: i32 = 2;
pub(super) const F_DUPFD_CLOEXEC: i32 = 1030;


pub(super) fn set_errno(e: i32) {
    unsafe { *__errno_location() = e };
}


/// Unbuffered read from the shell's fd 0. `io::stdin()` buffers, which would
/// swallow input meant for the commands after `read`.
pub(super) fn read_fd0(buf: &mut [u8]) -> io::Result<usize> {
    let mut stdin = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(0) });
    stdin.read(buf)
}


/// Shell status for a raw wait status (WIFEXITED / WEXITSTATUS / WTERMSIG).
pub(super) fn wait_status(raw: i32) -> i32 {
    if raw & 0x7f == 0 { exit_code(Some((raw >> 8) & 0xff), None) } else { exit_code(None, Some(raw & 0x7f)) }
}

/// Shell status for a finished process: its exit code, or 128 + signal.
pub(super) fn exit_code(code: Option<i32>, signal: Option<i32>) -> i32 {
    code.unwrap_or_else(|| 128 + signal.unwrap_or(0))
}



/// Home directory of `user` from /etc/passwd, for `~user`.
pub(super) fn home_of(user: &str) -> Option<String> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let f: Vec<&str> = line.split(':').collect();
        (f.len() > 5 && f[0] == user).then(|| f[5].to_string())
    })
}

/// Resolve `.` and `..` textually, as `cd -L` does.
pub(super) fn normalize_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
}

pub(super) fn same_dir(a: &str, b: &str) -> bool {
    match (std::fs::metadata(&*os(a)), std::fs::metadata(&*os(b))) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}


/// Apply a symbolic umask (`[ugoa]*[-+=][rwxXst]*` or a class to copy,
/// comma separated) to the current mask. The clauses edit the permissions
/// the mask allows.
pub(super) fn symbolic_umask(mask: u32, spec: &str) -> Option<u32> {
    let orig = !mask & 0o777;
    let mut allowed = orig;
    for clause in spec.split(',') {
        let chars: Vec<char> = clause.chars().collect();
        let mut i = 0;
        let mut who = 0u32;
        while i < chars.len() && "ugoa".contains(chars[i]) {
            who |= match chars[i] {
                'u' => 0o700,
                'g' => 0o070,
                'o' => 0o007,
                _ => 0o777,
            };
            i += 1;
        }
        if who == 0 {
            who = 0o777;
        }
        if i >= chars.len() {
            return None;
        }
        while i < chars.len() {
            let op = chars[i];
            if !"+-=".contains(op) {
                return None;
            }
            i += 1;
            let mut perm = 0u32;
            while i < chars.len() && !"+-=".contains(chars[i]) {
                perm |= match chars[i] {
                    'r' => 0o444,
                    'w' => 0o222,
                    'x' => 0o111,
                    'X' => if orig & 0o111 != 0 { 0o111 } else { 0 },
                    's' | 't' => 0,
                    // POSIX permcopy: copy from the original unmodified mode.
                    'u' => ((orig >> 6) & 7) * 0o111,
                    'g' => ((orig >> 3) & 7) * 0o111,
                    'o' => (orig & 7) * 0o111,
                    _ => return None,
                };
                i += 1;
            }
            let bits = perm & who;
            allowed = match op {
                '+' => allowed | bits,
                '-' => allowed & !bits,
                _ => (allowed & !who) | bits,
            };
        }
    }
    Some(!allowed & 0o777)
}

/// Spec §2: in an interactive shell, `exit` ending a pipeline asks first,
/// on the terminal. Without one the answer is no.
pub(super) fn confirm_exit() -> bool {
    let Ok(mut tty) = OpenOptions::new().read(true).write(true).open("/dev/tty") else {
        return false;
    };
    let _ = tty.write_all("zrsh: パイプラインの最後の exit でシェルを終了しますか？ [y/N] ".as_bytes());
    let mut answer = [0u8; 64];
    matches!(tty.read(&mut answer), Ok(n) if n > 0 && matches!(answer[0], b'y' | b'Y'))
}
