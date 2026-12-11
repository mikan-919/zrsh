//! POSIX execution engine (first slice) and lightweight profiler.
//!
//! This module executes the AST produced by [`crate::parser`]. It covers
//! simple commands, pipelines, control flow, functions, redirections, the
//! common POSIX builtins, parameter/command/arithmetic expansion, field
//! splitting and pathname expansion. See `README`/spec for the known gaps.

use crate::ast::{
    AndOrOp, Program, QuoteKind, Redirect, RedirectOp, RedirectTarget, SimpleCommand, Stmt, Word,
};
use std::cell::RefCell;
use std::collections::HashSet;
use std::hash::{BuildHasher, Hasher};

/// Variable and function tables use FNV-1a instead of SipHash: the keys are
/// names from the script itself, so hash flooding is not a concern, and
/// lookups happen on every expansion.
pub type HashMap<K, V> = std::collections::HashMap<K, V, BuildFnv>;

#[derive(Default, Clone, Copy, Debug)]
pub struct BuildFnv;

pub struct Fnv(u64);

impl BuildHasher for BuildFnv {
    type Hasher = Fnv;
    fn build_hasher(&self) -> Fnv {
        Fnv(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for Fnv {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ b as u64).wrapping_mul(0x0100_0000_01b3);
        }
    }
}
use crate::bytes::{byte_char, char_byte, decode, decode_vec, encode, encode_into, from_os, normalize, os};
use std::fs::{File, OpenOptions};
use std::io::{self, Cursor, Read, Seek, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, IntoRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::Instant;

#[derive(Default, Clone, Debug)]
pub struct Options {
    pub errexit: bool,
    pub nounset: bool,
    pub noglob: bool,
    pub xtrace: bool,
    pub pipefail: bool,
    pub allexport: bool,
    pub noclobber: bool,
    pub noexec: bool,
    pub verbose: bool,
    /// `set -m`: each asynchronous list gets its own process group.
    pub monitor: bool,
    /// Commands come from standard input (`zrsh -s`); only shows in `$-`.
    pub stdin: bool,
    /// `zrsh -i`, or no operands with stdin and stderr on a terminal.
    pub interactive: bool,
    /// `set -b`: with job control, jobs are reported as soon as they finish
    /// or stop, not only before the next prompt.
    pub notify: bool,
    /// `set -h`: accepted; commands are looked up on PATH when they run.
    pub hashall: bool,
    /// `set -o ignoreeof`: Ctrl-D does not end an interactive shell.
    pub ignoreeof: bool,
    /// `set -o nolog`: command lines defining functions stay out of history.
    pub nolog: bool,
    /// `set -o vi`: the line editor uses vi-mode editing (POSIX).
    pub vi: bool,
    /// `set -o emacs`: the default emacs-style editing (on in interactive
    /// shells); with neither it nor vi, lines are read without editing.
    pub emacs: bool,
}

#[derive(Default, Clone, Debug)]
pub struct Profile {
    pub commands: u64,
    pub builtins: u64,
    pub forks: u64,
    pub expansions: u64,
    pub redirects: u64,
    pub flows: u64,
    pub parse_ns: u128,
    pub exec_ns: u128,
}

impl Profile {
    /// Human-readable counter/phase report used by `zrsh --profile`.
    pub fn report(&self) -> String {
        let mut out = String::from("zrsh profile\n");
        out.push_str(&format!("  parse:      {:>9} us\n", self.parse_ns / 1_000));
        out.push_str(&format!("  exec:       {:>9} us\n", self.exec_ns / 1_000));
        out.push_str(&format!("  commands:   {:>9}\n", self.commands));
        out.push_str(&format!("  builtins:   {:>9}\n", self.builtins));
        out.push_str(&format!("  forks:      {:>9}\n", self.forks));
        out.push_str(&format!("  expansions: {:>9}\n", self.expansions));
        out.push_str(&format!("  redirects:  {:>9}\n", self.redirects));
        out.push_str(&format!("  flow stmts: {:>9}\n", self.flows));
        out
    }
}

/// A `local` binding. `value` is `None` while unset; `exported` and
/// `readonly` are the outer variable's attributes, restored on return.
#[derive(Clone)]
pub struct Local {
    pub value: Option<String>,
    exported: bool,
    readonly: bool,
}

#[derive(Clone)]
pub struct Shell {
    pub globals: HashMap<String, String>,
    pub locals: Vec<HashMap<String, Local>>,
    pub arrays: HashMap<String, Vec<String>>,
    pub assocs: HashMap<String, Vec<(String, String)>>,
    pub local_arrays: Vec<HashMap<String, Vec<String>>>,
    pub local_assocs: Vec<HashMap<String, Vec<(String, String)>>>,
    pub exported: HashSet<String>,
    pub readonly: HashSet<String>,
    /// getopts position: (OPTIND it last set, char index in that word).
    getopts_state: (usize, usize),
    /// Error from an assignment the current statement could not make
    /// (readonly variable); raised after the statement.
    pending_error: Option<String>,
    pub functions: HashMap<String, Rc<Vec<Stmt>>>,
    pub aliases: std::collections::HashMap<String, String>,
    /// Asynchronous lists not yet waited for or reported, oldest first; a
    /// job that stops moves to the end (it becomes the current job).
    jobs: Vec<Job>,
    /// SIGTTOU/SIGTTIN are ignored (monitor mode on a terminal).
    job_sigs: bool,
    /// SIGTSTP is caught to refuse Ctrl-Z (monitor mode).
    tstp_caught: bool,
    /// SIGCHLD is caught to report jobs as soon as they change (`set -b`).
    chld_caught: bool,
    /// In an in-process subshell: what it changed in the process itself, to
    /// put back when it ends (a subshell's changes stay in it, POSIX 2.13).
    subshell_undo: Option<Vec<Undo>>,
    /// Processes started in an in-process subshell that ended before them:
    /// reaped here without a report (a forked subshell's would go to init).
    orphans: Vec<i32>,
    /// Close-on-exec copy of the controlling terminal (fd 0), or -1.
    tty_fd: i32,
    /// A forked subshell: no job control of its own (POSIX 2.11).
    subshell: bool,
    /// Nesting of statement lists; 1 is the top level of the input, where
    /// foreground commands become jobs under `set -m`.
    depth: usize,
    /// While a job's processes start: its process group (0 until the first
    /// process leads one) and whether it gets the terminal.
    job_pg: Option<(i32, bool)>,
    /// The `Exit` flow in flight comes from an error, not `exit`: an
    /// interactive shell returns to the prompt instead.
    error_exit: bool,
    /// Number of enclosing loops being executed.
    loop_depth: usize,
    last_bg_pid: Option<i32>,
    /// Expanding an assignment value: tilde prefixes also follow unquoted
    /// `:` and end at `:` (POSIX 2.6.1).
    tilde_colon: bool,
    /// $? from before the running trap action: a bare `exit` there uses it.
    trap_status: Option<i32>,
    /// Signals ignored on entry (bit per number), which a non-interactive
    /// shell may not trap.
    ignored_on_entry: u32,
    /// `$$`: the shell's process id, also in forked subshells (POSIX).
    pid: u32,
    /// A write to standard output failed in the running builtin.
    write_failed: std::cell::Cell<bool>,
    /// Interactive input comes through the line editor (a terminal that is
    /// not dumb); `editor` also exists without it, to keep the history.
    line_editor: bool,
    /// Starting an asynchronous list: without job control its processes
    /// ignore SIGINT and SIGQUIT (POSIX 2.11).
    async_list: bool,
    /// Utilities found on PATH (`hash`), valid while PATH is `hash_path`.
    hashed: std::collections::BTreeMap<String, String>,
    hash_path: String,
    /// When MAIL / MAILPATH were last checked, and the mail files' times then.
    mail_checked: Option<Instant>,
    mail_stamps: HashMap<String, Option<std::time::SystemTime>>,
    /// Status of the last command substitution in the current command.
    last_subst_status: Option<i32>,
    /// First failed substitution in a `{ }` body, not yet sent to `catch`.
    subst_failure: Option<(String, i32)>,
    pub positional: Vec<String>,
    pub script: String,
    /// Line of the command being executed (`$LINENO`).
    pub lineno: u32,
    pub status: i32,
    /// Dynamic strict mode for `{ ... } catch ... always ...` bodies.
    pub strict: bool,
    pub error_cmd: String,
    pub error_status: i32,
    pub error_line: u32,
    /// Signal/EXIT trap actions. `None` means default, `Some("")` means ignore.
    pub traps: HashMap<String, Option<String>>,
    pub opts: Options,
    pub profile: Profile,
    /// Line editor, when an interactive shell reads from a terminal.
    editor: Option<Rc<RefCell<crate::editor::Editor>>>,
}

impl Default for Shell {
    fn default() -> Self {
        // The environment is imported once; afterwards the shell's variables
        // are the only source, so `unset HOME` really unsets it.
        let mut env: HashMap<String, String> =
            std::env::vars_os().map(|(k, v)| (crate::bytes::from_os_string(k), crate::bytes::from_os_string(v))).collect();
        let exported: HashSet<String> = env.keys().cloned().collect();
        // POSIX startup variables, as dash sets them: IFS from the
        // environment is ignored, PATH gets a default, PPID is our parent,
        // OPTIND starts at 1.
        env.insert("IFS".into(), " \t\n".into());
        env.entry("PATH".into()).or_insert_with(|| DEFAULT_COMMAND_PATH.into());
        env.insert("PPID".into(), std::os::unix::process::parent_id().to_string());
        env.insert("OPTIND".into(), "1".into());
        let mut shell = Shell {
            globals: env,
            locals: Vec::new(),
            arrays: HashMap::default(),
            assocs: HashMap::default(),
            local_arrays: Vec::new(),
            local_assocs: Vec::new(),
            exported,
            readonly: HashSet::from(["PPID".to_string()]),
            getopts_state: (1, 0),
            pending_error: None,
            functions: HashMap::default(),
            aliases: std::collections::HashMap::new(),
            jobs: Vec::new(),
            job_sigs: false,
            tstp_caught: false,
            chld_caught: false,
            subshell_undo: None,
            orphans: Vec::new(),
            tty_fd: -1,
            subshell: false,
            depth: 0,
            job_pg: None,
            error_exit: false,
            loop_depth: 0,
            last_bg_pid: None,
            tilde_colon: false,
            trap_status: None,
            ignored_on_entry: ignored_on_entry(),
            pid: std::process::id(),
            write_failed: Default::default(),
            line_editor: false,
            async_list: false,
            hashed: Default::default(),
            hash_path: String::new(),
            mail_checked: None,
            mail_stamps: HashMap::default(),
            last_subst_status: None,
            subst_failure: None,
            positional: Vec::new(),
            script: String::new(),
            lineno: 0,
            status: 0,
            strict: false,
            error_cmd: String::new(),
            error_status: 0,
            error_line: 0,
            traps: HashMap::default(),
            opts: Options::default(),
            profile: Profile::default(),
            editor: None,
        };
        let pwd = shell.logical_pwd();
        shell.globals.insert("PWD".into(), pwd);
        shell
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FlowKind {
    Normal,
    Exit,
    Break,
    Continue,
    Return,
    /// A failure that must jump to the nearest `catch` handler.
    Catch,
}

#[derive(Clone, Copy, Debug)]
pub struct Flow {
    pub kind: FlowKind,
    pub status: i32,
}

impl Flow {
    fn normal(status: i32) -> Self {
        Flow { kind: FlowKind::Normal, status }
    }
}

type Capture = Rc<RefCell<Vec<u8>>>;

// POSIX process-control calls that Rust's standard library does not expose.
// These are Linux ABI declarations; zrsh targets POSIX systems but this build
// only needs the layout on the platforms we test (x86_64/aarch64 Linux).
extern "C" {
    fn umask(mask: u32) -> u32;
    fn times(buf: *mut Tms) -> i64;
    fn sysconf(name: i32) -> i64;
    fn getrlimit(resource: i32, rlim: *mut Rlimit) -> i32;
    fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
    fn fork() -> i32;
    fn _exit(status: i32) -> !;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn signal(sig: i32, handler: usize) -> usize;
    fn close(fd: i32) -> i32;
    fn raise(sig: i32) -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn dup2(old: i32, new: i32) -> i32;
    fn access(path: *const u8, mode: i32) -> i32;
    fn isatty(fd: i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn memfd_create(name: *const u8, flags: u32) -> i32;
    fn setpgid(pid: i32, pgid: i32) -> i32;
    fn getpgrp() -> i32;
    fn tcsetpgrp(fd: i32, pgrp: i32) -> i32;
    fn tcgetpgrp(fd: i32) -> i32;
    fn siginterrupt(sig: i32, flag: i32) -> i32;
    fn sigaction(sig: i32, act: *const SigAction, old: *mut SigAction) -> i32;
    fn getuid() -> u32;
    fn getgid() -> u32;
    fn getegid() -> u32;
    fn sigprocmask(how: i32, set: *const [u64; 16], old: *mut [u64; 16]) -> i32;
    fn sigsuspend(mask: *const [u64; 16]) -> i32;
    fn __errno_location() -> *mut i32;
    fn geteuid() -> u32;
    fn lseek(fd: i32, offset: i64, whence: i32) -> i64;
    #[link_name = "write"]
    fn sys_write(fd: i32, buf: *const std::ffi::c_void, n: usize) -> isize;
}

/// One job: an asynchronous list, or a foreground one that stopped. Every
/// process is tracked (pid 0 for a stage that ran inside the shell); `pgid`
/// is 0 unless it was started under `set -m`.
#[derive(Clone)]
struct Job {
    id: usize,
    procs: Vec<(i32, JobState)>,
    pgid: i32,
    cmd: String,
    /// `set -o pipefail` when it started: which stage's status is the job's.
    pipefail: bool,
    /// State changed since it was last reported.
    changed: bool,
}

impl Job {
    /// Stopped when any process is, done when all are; then the status is the
    /// last stage's, or with pipefail the rightmost failing one's.
    fn state(&self) -> JobState {
        if self.procs.iter().any(|p| p.1 == JobState::Stopped) {
            return JobState::Stopped;
        }
        let mut raws = Vec::with_capacity(self.procs.len());
        for p in &self.procs {
            match p.1 {
                JobState::Done(raw) => raws.push(raw),
                _ => return JobState::Running,
            }
        }
        let last = raws.last().copied().unwrap_or(0);
        JobState::Done(if self.pipefail { raws.iter().rev().copied().find(|&r| r != 0).unwrap_or(0) } else { last })
    }

    fn pids(&self) -> impl Iterator<Item = i32> + '_ {
        self.procs.iter().map(|p| p.0).filter(|&p| p > 0)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum JobState {
    Running,
    Stopped,
    /// Raw wait status.
    Done(i32),
}

#[repr(C)]
struct Tms {
    utime: i64,
    stime: i64,
    cutime: i64,
    cstime: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Rlimit {
    cur: u64,
    max: u64,
}

/// Process state an in-process subshell changed, to put back.
#[derive(Clone, Copy)]
enum Undo {
    /// A descriptor `exec` changed, and a copy of what it was (-1: closed).
    Fd(i32, i32),
    /// A resource limit `ulimit` changed, and what it was.
    // ponytail: a lowered hard limit cannot be raised again without
    // privileges; fork the subshell if that ever matters.
    Limit(i32, Rlimit),
    /// A signal whose disposition `trap` or `set -m` changed.
    Signal(i32),
}

/// `struct sigaction` (glibc and musl, Linux): only read here.
#[repr(C)]
struct SigAction {
    handler: usize,
    mask: [u64; 16],
    flags: i32,
    restorer: usize,
}

const _SC_CLK_TCK: i32 = 2;
const RLIMIT_CPU: i32 = 0;
const RLIMIT_FSIZE: i32 = 1;
const RLIMIT_DATA: i32 = 2;
const RLIMIT_STACK: i32 = 3;
const RLIMIT_CORE: i32 = 4;
const RLIMIT_RSS: i32 = 5;
const RLIMIT_NPROC: i32 = 6;
const RLIMIT_NOFILE: i32 = 7;
const RLIMIT_MEMLOCK: i32 = 8;
const RLIMIT_AS: i32 = 9;
const RLIM_INFINITY: u64 = u64::MAX;
const DEFAULT_COMMAND_PATH: &str = "/bin:/usr/bin";
const SEEK_CUR: i32 = 1;
const SIGINT: i32 = 2;
const SIGQUIT: i32 = 3;
const SIGTERM: i32 = 15;
const EINTR: i32 = 4;
const SIGPIPE: i32 = 13;
const SIGCHLD: i32 = 17;
const SIGCONT: i32 = 18;
const SIGSTOP: i32 = 19;
const SIGTSTP: i32 = 20;
const SIGTTIN: i32 = 21;
const SIGTTOU: i32 = 22;
const WNOHANG: i32 = 1;
const WUNTRACED: i32 = 2;
const WCONTINUED: i32 = 8;
const SIG_DFL: usize = 0;
const SIG_IGN: usize = 1;
const SIG_BLOCK: i32 = 0;
const SIG_SETMASK: i32 = 2;
const ENOEXEC: i32 = 8;
const MFD_CLOEXEC: u32 = 1;
const F_SETFD: i32 = 2;
const F_DUPFD_CLOEXEC: i32 = 1030;

/// A new process's place in job control (see `spawn_pg`).
#[derive(Clone, Copy)]
enum Pg {
    /// No job control.
    Off,
    /// Part of something running in the shell: it stays in the shell's
    /// process group and ignores Ctrl-Z, which the shell refuses (spec §2).
    Refuse,
    /// A job's process: (process group, 0 for a new one; gets the terminal).
    Job(i32, bool),
}

/// A started pipeline stage, waited on once every stage is running.

#[derive(Clone, Copy)]
enum Stage {
    /// Ran inside the shell, with this status.
    Done(i32),
    Pid(i32),
}

#[derive(Clone, Copy)]
enum StageKind {
    /// External command: spawned directly.
    Spawn,
    /// Output-only builtin: runs in-process, output handed on as bytes.
    Buffered,
    /// Anything that could loop or change shell state.
    Fork,
}

fn set_errno(e: i32) {
    unsafe { *__errno_location() = e };
}

/// Ctrl-C in an interactive shell: the handler sets it; the input line or
/// the running command line is then abandoned (status 130).
pub(crate) static INTERRUPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The shell is reading input, so a Ctrl-Z has nothing to refuse.
static READING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_sigint(_: i32) {
    INTERRUPTED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// A child changed state since the jobs were last reported (`set -b`).
pub(crate) static CHILD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_sigchld(_: i32) {
    CHILD.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Spec §2: what runs inside the shell process cannot be suspended.
extern "C" fn on_sigtstp(_: i32) {
    if !READING.load(std::sync::atomic::Ordering::SeqCst) {
        let msg = "\nzrsh: 中断できません（Ctrl-Cで中止）\n";
        let msg = if unsafe { isatty(2) } == 1 { msg } else { &msg[1..] };
        unsafe { sys_write(2, msg.as_ptr().cast(), msg.len()) };
    }
}



/// Unbuffered read from the shell's fd 0. `io::stdin()` buffers, which would
/// swallow input meant for the commands after `read`.
fn read_fd0(buf: &mut [u8]) -> io::Result<usize> {
    let mut stdin = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(0) });
    stdin.read(buf)
}

/// Point shell fd `fd` of `io` at `file`. 0–2 replace the standard streams;
/// higher fds are recorded and installed in external children.
fn set_fd(io: &mut Io, fd: u8, file: OwnedFd) {
    // Keep shell-owned fds at 10 and above so they never sit on a number a
    // script uses (`exec 4>f` would otherwise close the file it just opened).
    let file = if file.as_raw_fd() < 10 { dup_raw_fd(file.as_raw_fd()).unwrap_or(file) } else { file };
    match fd {
        0 => io.stdin = InputStream::File(file.into()),
        1 => io.stdout = OutputStream::File(file.into()),
        2 => io.stderr = OutputStream::File(file.into()),
        n => io.extra.push((n, Some(Rc::new(file)))),
    }
}

/// A new descriptor for what shell fd `n` currently refers to in `io`.
fn fd_of(io: &Io, n: u8) -> Result<OwnedFd, String> {
    let cloned = match n {
        0 => match &io.stdin {
            InputStream::Inherit => return dup_raw(0),
            InputStream::File(f) => f.try_clone().map(OwnedFd::from),
            InputStream::Pipe(s) => s.try_clone().map(OwnedFd::from),
            InputStream::Bytes(data) => return bytes_file(data).map(OwnedFd::from),
        },
        1 | 2 => match if n == 1 { &io.stdout } else { &io.stderr } {
            OutputStream::Inherit => return dup_raw(n),
            OutputStream::File(f) => f.try_clone().map(OwnedFd::from),
            OutputStream::Pipe(s) => s.try_clone().map(OwnedFd::from),
            OutputStream::Capture(_) => return Err(format!("fd {} is captured and cannot be duplicated", n)),
        },
        _ => match io.extra.iter().rev().find(|(k, _)| *k == n) {
            Some((_, Some(f))) => f.try_clone(),
            Some((_, None)) => return Err(format!("bad file descriptor {}", n)),
            None => return dup_raw(n),
        },
    };
    cloned.map_err(|e| e.to_string())
}

/// Duplicate one of the shell's own descriptors (above the range scripts use).
fn dup_raw(n: u8) -> Result<OwnedFd, String> {
    dup_raw_fd(n as i32).ok_or_else(|| format!("bad file descriptor {}", n))
}

fn dup_raw_fd(n: i32) -> Option<OwnedFd> {
    let fd = unsafe { fcntl(n, F_DUPFD_CLOEXEC, 10) };
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// `src>&target` / `src<&target`, including `-` to close.
fn dup_fd(src: u8, target: &str, io: &mut Io) -> Result<(), String> {
    if target == "-" {
        match src {
            // Closed 0, 1, 2: /dev/null open for the other direction, so a
            // read or write fails with EBADF as on a closed descriptor.
            // ponytail: the number stays taken (fstat works on it); close
            // it in the child if a program ever needs it really gone.
            0..=2 => {
                let null = File::options().read(src != 0).write(src == 0).open("/dev/null").map_err(|e| e.to_string())?;
                set_fd(io, src, null.into());
            }
            n => io.extra.push((n, None)),
        }
        return Ok(());
    }
    let target: u8 = target.parse().map_err(|_| format!("bad fd number '{}'", target))?;
    match (src, target) {
        _ if src == target => {}
        // Moving between 1 and 2 keeps in-process streams such as captures.
        // `Inherit` names the slot's own fd, so it becomes an explicit dup.
        (1, 2) => io.stdout = match &io.stderr {
            OutputStream::Inherit => OutputStream::File(dup_raw(2)?.into()),
            s => s.clone(),
        },
        (2, 1) => io.stderr = match &io.stdout {
            OutputStream::Inherit => OutputStream::File(dup_raw(1)?.into()),
            s => s.clone(),
        },
        _ => {
            let fd = fd_of(io, target)?;
            set_fd(io, src, fd);
        }
    }
    Ok(())
}
/// Unread here-doc or buffered bytes as a readable file, so an external
/// command can take them without the shell writing into a pipe (which
/// blocks once the pipe is full). The child takes everything left.
fn bytes_file(data: &RefCell<Cursor<Vec<u8>>>) -> Result<File, String> {
    let mut rest = Vec::new();
    let _ = data.borrow_mut().read_to_end(&mut rest);
    let fd = unsafe { memfd_create(b"zrsh-stdin\0".as_ptr(), MFD_CLOEXEC) };
    if fd < 0 {
        return Err(format!("memfd_create: {}", io::Error::last_os_error()));
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(&rest).map_err(|e| e.to_string())?;
    file.rewind().map_err(|e| e.to_string())?;
    Ok(file)
}

/// Shell status for a raw wait status (WIFEXITED / WEXITSTATUS / WTERMSIG).
fn wait_status(raw: i32) -> i32 {
    if raw & 0x7f == 0 { exit_code(Some((raw >> 8) & 0xff), None) } else { exit_code(None, Some(raw & 0x7f)) }
}

/// Shell status for a finished process: its exit code, or 128 + signal.
fn exit_code(code: Option<i32>, signal: Option<i32>) -> i32 {
    code.unwrap_or_else(|| 128 + signal.unwrap_or(0))
}


enum InputStream {
    Inherit,
    File(File),
    Pipe(UnixStream),
    /// Shared so `while read` over a here-doc advances one position.
    Bytes(Rc<RefCell<Cursor<Vec<u8>>>>),
}

enum OutputStream {
    Inherit,
    File(File),
    Pipe(UnixStream),
    Capture(Capture),
}

impl Clone for InputStream {
    fn clone(&self) -> Self {
        match self {
            InputStream::Inherit => InputStream::Inherit,
            InputStream::File(f) => InputStream::File(f.try_clone().expect("clone file")),
            InputStream::Pipe(s) => InputStream::Pipe(s.try_clone().expect("clone pipe")),
            InputStream::Bytes(c) => InputStream::Bytes(Rc::clone(c)),
        }
    }
}

impl Clone for OutputStream {
    fn clone(&self) -> Self {
        match self {
            OutputStream::Inherit => OutputStream::Inherit,
            OutputStream::File(f) => OutputStream::File(f.try_clone().expect("clone file")),
            OutputStream::Pipe(s) => OutputStream::Pipe(s.try_clone().expect("clone pipe")),
            OutputStream::Capture(buf) => OutputStream::Capture(buf.clone()),
        }
    }
}

#[derive(Clone)]
struct Io {
    stdin: InputStream,
    stdout: OutputStream,
    stderr: OutputStream,
    /// Redirected fds above 2, latest last; `None` means closed (`3>&-`).
    extra: Vec<(u8, Option<Rc<OwnedFd>>)>,
}

impl Default for Io {
    fn default() -> Self {
        Io {
            stdin: InputStream::Inherit,
            stdout: OutputStream::Inherit,
            stderr: OutputStream::Inherit,
            extra: Vec::new(),
        }
    }
}

impl From<UnixStream> for InputStream {
    fn from(stream: UnixStream) -> Self {
        InputStream::Pipe(stream)
    }
}

impl From<UnixStream> for OutputStream {
    fn from(stream: UnixStream) -> Self {
        OutputStream::Pipe(stream)
    }
}

fn stream_stdio(stream: &UnixStream) -> Stdio {
    let fd = stream.try_clone().expect("clone pipe").into_raw_fd();
    Stdio::from(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn out_stdio(stream: &OutputStream) -> Stdio {
    match stream {
        OutputStream::Inherit => Stdio::inherit(),
        OutputStream::File(f) => Stdio::from(f.try_clone().expect("clone output file")),
        OutputStream::Pipe(s) => stream_stdio(s),
        OutputStream::Capture(_) => Stdio::piped(),
    }
}

struct ExecCtx {
    suppress_errexit: bool,
    in_function: bool,
}

struct Prepared {
    flow: Flow,
    child: Option<Child>,
}

impl Prepared {
    fn normal(status: i32) -> Self {
        Prepared { flow: Flow::normal(status), child: None }
    }
}

impl Shell {
    /// Run a parsed program. Returns the script exit status.
    pub fn run(&mut self, program: &Program, script_args: &[String]) -> i32 {
        self.positional = script_args.to_vec();
        let started = Instant::now();
        let io = Io::default();
        let mut ctx = ExecCtx { suppress_errexit: false, in_function: false };
        let flow = self.exec_list(&program.stmts, &io, &mut ctx);
        self.profile.exec_ns = started.elapsed().as_nanos();
        let status = match flow.kind {
            FlowKind::Exit => flow.status,
            _ => self.status,
        };
        self.run_exit_trap(status, &Io::default())
    }

    /// Execute `trap ... EXIT` (also `trap ... 0`) once. The trap's own status
    /// does not change the exit code unless it explicitly calls `exit`.
    /// Parse and run `src` one line at a time, so an alias defined on one
    /// line applies to the next (POSIX 2.3.1) and the lines before a syntax
    /// error run. `first_line` numbers the first line of `src` for `$LINENO`.
    /// Used for scripts, eval, `.`, `$(...)` and trap actions.
    fn run_source(&mut self, src: &str, first_line: u32, io: &Io, ctx: &mut ExecCtx) -> Flow {
        let (tokens, lines) = crate::parser::token_lines(src, first_line);
        if let Some(crate::parser::Tok::Error(msg)) = tokens.iter().find(|t| matches!(t, crate::parser::Tok::Error(_))) {
            self.error(&format!("parse error: {}", msg), io);
            return self.fatal(2);
        }
        let mut parser = crate::parser::Parser::new(tokens, lines);
        let mut flow = Flow::normal(self.status);
        loop {
            parser.set_aliases(&self.aliases);
            match parser.parse_next_line() {
                Ok(None) => return flow,
                Ok(Some(stmts)) => {
                    flow = self.exec_list(&stmts, io, ctx);
                    if flow.kind != FlowKind::Normal {
                        return flow;
                    }
                }
                Err(e) => {
                    self.error(&format!("parse error: {}", e.message), io);
                    return self.fatal(2);
                }
            }
        }
    }

    /// Run a whole script (what `zrsh FILE` and `zrsh -c` do).
    pub fn run_script(&mut self, src: &str, script_args: &[String]) -> i32 {
        self.positional = script_args.to_vec();
        let started = Instant::now();
        let io = Io::default();
        let mut ctx = ExecCtx { suppress_errexit: false, in_function: false };
        let flow = self.run_source(src, 1, &io, &mut ctx);
        self.profile.exec_ns = started.elapsed().as_nanos();
        let status = match flow.kind {
            FlowKind::Exit => flow.status,
            _ => self.status,
        };
        self.run_exit_trap(status, &io)
    }

    /// Run commands from standard input: an interactive session or a script
    /// (`zrsh -s`, `zrsh < file`). Input is read a line at a time, and only up
    /// to the end of the next complete command, so the commands can read the
    /// rest of stdin (POSIX "Input Files").
    pub fn run_stdin(&mut self, script_args: &[String]) -> i32 {
        self.positional = script_args.to_vec();
        let io = Io::default();
        let interactive = self.opts.interactive;
        let saved_pgrp = unsafe { getpgrp() };
        if interactive {
            self.start_interactive(&io);
        } else {
            self.sync_monitor(); // `zrsh -m -s`
        }
        let mut ctx = ExecCtx { suppress_errexit: false, in_function: false };
        let mut buf = String::new();
        let mut first_line = 1;
        let mut warned = false;
        let status = loop {
            let prompt = match (interactive, buf.is_empty()) {
                (false, _) => None,
                (true, true) => {
                    self.notify_jobs();
                    self.check_mail();
                    Some(self.prompt("PS1"))
                }
                (true, false) => Some(self.prompt("PS2")),
            };
            let line = self.read_line(prompt.as_deref());
            if interactive && INTERRUPTED.swap(false, std::sync::atomic::Ordering::SeqCst) {
                let _ = io::stderr().write_all(b"\n"); // Ctrl-C drops the line being typed
                buf.clear();
                self.status = 130;
                continue;
            }
            match line {
                Some(line) => {
                    buf.push_str(&line);
                    if crate::parser::needs_more(&buf, &self.aliases) {
                        continue;
                    }
                }
                None if buf.is_empty() => {
                    // `set -o ignoreeof`: Ctrl-D at the line editor does not
                    // exit (a real end of input still does).
                    if interactive && self.opts.ignoreeof && self.line_editor {
                        eprintln!("zrsh: 終了するには exit を使ってください");
                        continue;
                    }
                    self.reap_jobs(None);
                    if interactive && !warned && self.jobs.iter().any(|j| j.state() == JobState::Stopped) {
                        eprintln!("zrsh: 停止中のジョブがあります");
                        warned = true;
                        continue;
                    }
                    break self.status;
                }
                None => {} // unfinished at end of input: run it for the syntax error
            }
            warned = false;
            self.error_exit = false;
            if let Some(ed) = self.editor.clone() {
                let defines_function = || {
                    crate::parser::parse(&buf).is_ok_and(|p| p.stmts.iter().any(|s| matches!(s, Stmt::FunctionDef { .. })))
                };
                if !(self.opts.nolog && defines_function()) {
                    let mut ed = ed.borrow_mut();
                    ed.open_history(self, self.line_editor);
                    ed.add_history(self, buf.trim_end_matches('\n'));
                }
            }
            if self.line_editor {
                // Spec §1 principle 4: warnings only; the command runs as typed.
                for w in crate::editor::warnings(self, &buf) {
                    eprintln!("zrsh: 警告: {}", w);
                }
            }
            let flow = self.run_source(&buf, first_line, &io, &mut ctx);
            first_line += buf.matches('\n').count() as u32;
            buf.clear();
            match flow.kind {
                FlowKind::Normal => {}
                // An error, an uncaught `{ }` failure or a stray `return`
                // ends a script; an interactive shell prompts again.
                FlowKind::Exit if !(interactive && self.error_exit) => break flow.status,
                _ if interactive => self.status = flow.status,
                _ => break self.status,
            }
        };
        if self.tty_fd >= 0 && saved_pgrp != unsafe { getpgrp() } {
            unsafe { tcsetpgrp(self.tty_fd, saved_pgrp) };
        }
        self.run_exit_trap(status, &io)
    }

    /// Interactive startup: Ctrl-C interrupts instead of killing, SIGQUIT and
    /// SIGTERM are ignored, job control is on (the shell leads its own
    /// process group and owns the terminal), PS1/PS2 get their defaults and
    /// `$ENV` is sourced.
    fn start_interactive(&mut self, io: &Io) {
        unsafe {
            signal(SIGINT, on_sigint as *const () as usize);
            siginterrupt(SIGINT, 1);
            signal(SIGQUIT, SIG_IGN);
            signal(SIGTERM, SIG_IGN);
        }
        // Started in the background: stop until the terminal is ours, as
        // POSIX shells do. An orphaned process group is never stopped by
        // SIGTTIN, so give up after a while instead of taking the terminal.
        if self.job_control() && unsafe { isatty(0) } == 1 {
            let mut tries = 0;
            loop {
                let fg = unsafe { tcgetpgrp(0) };
                if fg < 0 || fg == unsafe { getpgrp() } {
                    break;
                }
                tries += 1;
                if tries > 64 {
                    eprintln!("zrsh: 端末が前景にならないため、ジョブ制御を無効にします");
                    self.opts.monitor = false;
                    break;
                }
                unsafe {
                    signal(SIGTTIN, SIG_DFL);
                    kill(0, SIGTTIN);
                }
            }
        }
        self.sync_monitor();
        if self.job_sigs {
            unsafe {
                setpgid(0, 0);
                tcsetpgrp(self.tty_fd, getpgrp());
            }
        }
        if self.var("PS1").is_none() {
            self.set_var("PS1", if unsafe { geteuid() } == 0 { "# " } else { "$ " });
        }
        if self.var("PS2").is_none() {
            self.set_var("PS2", "> ");
        }
        // Every interactive shell keeps a history (for `fc`); lines are read
        // with the line editor only on a terminal that is not dumb.
        let term = self.var("TERM").unwrap_or_default();
        self.line_editor = unsafe { isatty(0) == 1 && isatty(2) == 1 } && !term.is_empty() && term != "dumb";
        self.editor = Some(Rc::new(RefCell::new(crate::editor::Editor::new())));
        // POSIX: ENV is ignored when the real and effective IDs differ.
        let same_ids = unsafe { getuid() == geteuid() && getgid() == getegid() };
        if let Some(env) = self.var("ENV").filter(|_| same_ids) {
            let path = self.expand_here_doc(&env, io).unwrap_or(env);
            if std::path::Path::new(&*os(&path)).is_file() {
                self.builtin(".", &[path], io);
            }
        }
    }

    /// `set -x`: PS4, expanded like a prompt, then the assignments and
    /// words of the command, quoted where the shell would need it (as zsh
    /// and bash do; POSIX leaves the form open). PS4 is expanded with
    /// tracing off, so a substitution in it is not traced in turn.
    fn trace(&mut self, assignments: &[(String, String)], words: &[String], io: &Io) {
        self.opts.xtrace = false;
        let ps4 = match self.var("PS4") {
            Some(p) => self.expand_here_doc(&p, io).unwrap_or(p),
            None => "+ ".into(),
        };
        self.opts.xtrace = true;
        let fields: Vec<String> =
            assignments.iter().map(|(k, v)| format!("{}={}", k, trace_quote(v))).chain(words.iter().map(|w| trace_quote(w))).collect();
        self.write_err(io, &format!("{}{}\n", ps4, fields.join(" ")));
    }

    /// A prompt variable after parameter expansion (POSIX `PS1`). In PS1,
    /// a second pass then turns `!` into the history number of the next
    /// command and `!!` into `!` (POSIX leaves the order open; zsh's).
    fn prompt(&mut self, name: &str) -> String {
        let raw = self.var(name).unwrap_or_default();
        let text = self.expand_here_doc(&raw, &Io::default()).unwrap_or(raw);
        if name != "PS1" || !text.contains('!') {
            return text;
        }
        let next = match self.editor.clone() {
            Some(ed) => {
                let mut ed = ed.borrow_mut();
                ed.open_history(self, self.line_editor);
                let (base, entries) = ed.history();
                base + entries.len()
            }
            None => 1,
        };
        // Values cannot hold NUL, so it can stand for `!!` meanwhile.
        text.replace("!!", "\0").replace('!', &next.to_string()).replace('\0', "!")
    }

    /// Write `prompt` to stderr and read one line from fd 0 (with its
    /// newline), never past it: a terminal returns a line per read, a
    /// seekable file is read in blocks and the offset moved back to the end
    /// of the line, anything else is read a byte at a time. `None` at end of
    /// input, or when Ctrl-C interrupts (`INTERRUPTED` set).
    /// On a terminal (TERM set and not `dumb`) the line editor reads instead.
    fn read_line(&mut self, prompt: Option<&str>) -> Option<String> {
        if let Some(ed) = self.editor.clone().filter(|_| self.line_editor && (self.opts.emacs || self.opts.vi)) {
            if unsafe { isatty(0) == 1 && isatty(2) == 1 } {
                let read = ed.borrow_mut().read_line(self, prompt.unwrap_or(""));
                return match read {
                    crate::editor::Read::Line(line) => Some(line),
                    crate::editor::Read::End => None,
                    // vi `v`: what `vi` saves is the line, shown as fc shows it.
                    crate::editor::Read::Edit(text) => match self.edit_text("vi", "vi", &format!("{}\n", text), &Io::default()) {
                        Ok(cmd) => {
                            let cmd = format!("{}\n", cmd.trim_end_matches('\n'));
                            let _ = io::stderr().write_all(&encode(&cmd));
                            Some(cmd)
                        }
                        Err(_) => Some(String::new()),
                    },
                };
            }
        }
        if let Some(p) = prompt {
            let _ = io::stderr().write_all(&encode(p));
        }
        READING.store(true, std::sync::atomic::Ordering::SeqCst);
        let seekable = unsafe { lseek(0, 0, SEEK_CUR) } >= 0;
        let block = seekable || unsafe { isatty(0) } == 1;
        let mut line = Vec::new();
        let mut buf = [0u8; 4096];
        let got = loop {
            match read_fd0(&mut buf[..if block { 4096 } else { 1 }]) {
                Ok(0) => break !line.is_empty(),
                Ok(n) => {
                    let Some(end) = buf[..n].iter().position(|&b| b == b'\n') else {
                        line.extend_from_slice(&buf[..n]);
                        continue;
                    };
                    line.extend_from_slice(&buf[..=end]);
                    if seekable && end + 1 < n {
                        unsafe { lseek(0, (end + 1) as i64 - n as i64, SEEK_CUR) };
                    }
                    break true;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    if INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst) {
                        break false;
                    }
                }
                Err(_) => break !line.is_empty(),
            }
        };
        READING.store(false, std::sync::atomic::Ordering::SeqCst);
        got.then(|| decode_vec(line))
    }

    /// `alias [name[=value]...]`: define, or print as `name='value'`.
    fn builtin_alias(&mut self, args: &[String], io: &Io) -> Flow {
        let quote = |v: &str| format!("'{}'", v.replace('\'', "'\\''"));
        if args.is_empty() {
            let mut names: Vec<&String> = self.aliases.keys().collect();
            names.sort();
            let out: String = names.iter().map(|n| format!("{}={}\n", n, quote(&self.aliases[*n]))).collect();
            self.write_str(io, &out);
            return Flow::normal(0);
        }
        let mut status = 0;
        for a in args {
            match a.split_once('=') {
                Some((name, value)) => {
                    self.aliases.insert(name.to_string(), value.to_string());
                }
                None => match self.aliases.get(a) {
                    Some(v) => {
                        let line = format!("{}={}\n", a, quote(v));
                        self.write_str(io, &line);
                    }
                    None => {
                        self.error(&format!("alias: {}: not found", a), io);
                        status = 1;
                    }
                },
            }
        }
        Flow::normal(status)
    }

    /// `unalias -a` or `unalias name...`.
    fn builtin_unalias(&mut self, args: &[String], io: &Io) -> Flow {
        if args.first().is_some_and(|a| a == "-a") {
            self.aliases.clear();
            return Flow::normal(0);
        }
        let mut status = 0;
        for a in args {
            if self.aliases.remove(a).is_none() {
                self.error(&format!("unalias: {}: not found", a), io);
                status = 1;
            }
        }
        Flow::normal(status)
    }

    fn run_exit_trap(&mut self, status: i32, io: &Io) -> i32 {
        // A bare `exit` inside the trap keeps the status the shell was exiting with.
        self.status = status;
        let Some(action) = self.traps.remove("EXIT").flatten() else {
            return status;
        };
        if action.is_empty() {
            return status;
        }
        let mut ctx = ExecCtx { suppress_errexit: true, in_function: false };
        let outer = self.trap_status.replace(status);
        let flow = self.run_source(&action, self.lineno.max(1), io, &mut ctx);
        self.trap_status = outer;
        if flow.kind == FlowKind::Exit { flow.status } else { status }
    }

    /// Run `body` as a subshell: `( ... )` and `$( ... )`. The shell state is
    /// cloned; process-wide state (cwd, umask) is restored afterwards; traps
    /// other than ignored ones are reset and the subshell's own EXIT trap runs.
    fn run_subshell(&mut self, io: &Io, ctx: &ExecCtx, body: impl FnOnce(&mut Shell, &mut ExecCtx) -> Flow) -> Flow {
        let mut sub = self.clone();
        sub.profile = Profile::default();
        sub.traps.retain(|_, action| action.as_deref() == Some(""));
        sub.trap_status = None;
        // Its copy of the job table must not reap the parent's jobs.
        sub.chld_caught = false;
        let cwd = std::env::current_dir().ok();
        let mask = unsafe { umask(0o022) };
        unsafe { umask(mask) };
        // What it changes in the process (fds, limits, signals) is put back.
        sub.subshell_undo = Some(Vec::new());
        let mut sub_ctx = ExecCtx { suppress_errexit: ctx.suppress_errexit, in_function: ctx.in_function };
        let flow = body(&mut sub, &mut sub_ctx);
        let status = match flow.kind {
            FlowKind::Normal | FlowKind::Break | FlowKind::Continue => sub.status,
            FlowKind::Exit | FlowKind::Return | FlowKind::Catch => flow.status,
        };
        let status = sub.run_exit_trap(status, io);
        let _ = io::stdout().flush();
        self.undo(sub.subshell_undo.take().unwrap_or_default());
        // Its own jobs are left for this shell to reap silently.
        for j in sub.jobs.iter().filter(|j| !self.jobs.iter().any(|p| p.id == j.id)) {
            self.orphans.extend(j.pids());
        }
        self.orphans.extend(sub.orphans.iter().filter(|p| !self.orphans.contains(p)).copied().collect::<Vec<_>>());
        self.reap_orphans();
        if let Some(dir) = cwd {
            let _ = std::env::set_current_dir(dir);
        }
        unsafe { umask(mask) };
        self.profile.commands += sub.profile.commands;
        self.profile.builtins += sub.profile.builtins;
        self.profile.forks += sub.profile.forks;
        self.profile.expansions += sub.profile.expansions;
        self.profile.redirects += sub.profile.redirects;
        self.profile.flows += sub.profile.flows;
        self.profile.exec_ns += sub.profile.exec_ns;
        if flow.kind == FlowKind::Catch {
            self.error_status = sub.error_status;
            self.error_cmd = sub.error_cmd;
            self.error_line = sub.error_line;
            return Flow { kind: FlowKind::Catch, status };
        }
        Flow::normal(status)
    }

    /// Run trap actions for signals received since the last command. `$?`
    /// is kept across the action; an `exit` inside it ends the shell.
    fn run_pending_traps(&mut self, io: &Io) -> Option<Flow> {
        for (name, num) in SIGNALS {
            let Some(Some(action)) = self.traps.get(*name).cloned() else {
                continue; // no action here: leave the signal for the owner
            };
            if action.is_empty() || !PENDING_SIGNALS[*num as usize].swap(false, std::sync::atomic::Ordering::SeqCst) {
                continue;
            }
            let saved = self.status;
            let mut ctx = ExecCtx { suppress_errexit: true, in_function: false };
            let outer = self.trap_status.replace(saved);
            let flow = self.run_source(&action, self.lineno.max(1), io, &mut ctx);
            self.trap_status = outer;
            if flow.kind == FlowKind::Exit {
                return Some(flow);
            }
            self.status = saved;
        }
        None
    }

    fn exec_list(&mut self, stmts: &[Stmt], io: &Io, ctx: &mut ExecCtx) -> Flow {
        self.depth += 1;
        let flow = self.exec_list_inner(stmts, io, ctx);
        self.depth -= 1;
        flow
    }

    /// An error that ends a non-interactive shell (POSIX 2.8.1). An
    /// interactive shell abandons the command line and prompts again.
    fn fatal(&mut self, status: i32) -> Flow {
        self.error_exit = true;
        Flow { kind: FlowKind::Exit, status }
    }

    fn exec_list_inner(&mut self, stmts: &[Stmt], io: &Io, ctx: &mut ExecCtx) -> Flow {
        let mut flow = Flow::normal(self.status);
        for stmt in stmts {
            if self.opts.noexec {
                break; // `set -n`: read but do not execute
            }
            flow = self.exec_stmt(stmt, io, ctx);
            if let Some(e) = self.pending_error.take() {
                // ponytail: raised after the statement, so a builtin that
                // assigns (`read ro`, `for ro in`) finishes first; dash stops
                // at the assignment.
                return self.expansion_failed(&e, io);
            }
            if let Some(flow) = self.run_pending_traps(io) {
                return flow;
            }
            if let Some(out) = self.async_reports() {
                let _ = io::stderr().write_all(&out);
            }
            if self.opts.interactive && INTERRUPTED.swap(false, std::sync::atomic::Ordering::SeqCst) {
                self.status = 130; // Ctrl-C: back to the prompt
                return self.fatal(130);
            }
            if let Some(flow) = self.take_subst_failure() {
                return flow; // substitutions outside simple commands (for lists, case words)
            }
            if flow.kind != FlowKind::Normal {
                return flow;
            }
        }
        flow
    }

    fn exec_stmt(&mut self, stmt: &Stmt, io: &Io, ctx: &mut ExecCtx) -> Flow {
        // Track loop nesting so `break` / `continue` outside a loop do nothing.
        let is_loop = matches!(stmt, Stmt::While { .. } | Stmt::For { .. });
        self.loop_depth += is_loop as usize;
        let flow = self.exec_stmt_inner(stmt, io, ctx);
        self.loop_depth -= is_loop as usize;
        flow
    }

    fn exec_stmt_inner(&mut self, stmt: &Stmt, io: &Io, ctx: &mut ExecCtx) -> Flow {
        match stmt {
            Stmt::Simple(cmd) => self.exec_simple(cmd, io, ctx),
            Stmt::Pipeline(cmds) => self.exec_pipeline(cmds, io, ctx),
            Stmt::AndOr { left, op, right } => {
                self.profile.flows += 1;
                let saved = ctx.suppress_errexit;
                ctx.suppress_errexit = true;
                let left_flow = self.exec_stmt(left, io, ctx);
                ctx.suppress_errexit = saved;
                if left_flow.kind != FlowKind::Normal {
                    return left_flow;
                }
                let take_right = match op {
                    AndOrOp::And => self.status == 0,
                    AndOrOp::Or => self.status != 0,
                };
                if !take_right {
                    // POSIX: a short-circuited AND/OR list does not trigger
                    // errexit, even when its left side failed.
                    return Flow::normal(self.status);
                }
                self.exec_stmt(right, io, ctx)
            }
            Stmt::Not(inner) => {
                self.profile.flows += 1;
                let saved = ctx.suppress_errexit;
                ctx.suppress_errexit = true;
                let flow = self.exec_stmt(inner, io, ctx);
                ctx.suppress_errexit = saved;
                if flow.kind != FlowKind::Normal {
                    return flow;
                }
                let status = if flow.status == 0 { 1 } else { 0 };
                self.status = status;
                Flow::normal(status)
            }
            Stmt::Group(body) => {
                self.profile.flows += 1;
                let flow = self.run_subshell(io, ctx, |sub, c| sub.exec_list(body, io, c));
                self.status = flow.status;
                if flow.kind == FlowKind::Catch {
                    return flow;
                }
                self.check_errexit(flow, ctx)
            }
            Stmt::If { cond, then_body, elif, else_body } => {
                self.profile.flows += 1;
                let saved = ctx.suppress_errexit;
                ctx.suppress_errexit = true;
                let flow = self.exec_list(cond, io, ctx);
                ctx.suppress_errexit = saved;
                if flow.kind != FlowKind::Normal {
                    return flow;
                }
                if self.status == 0 {
                    return self.exec_list(then_body, io, ctx);
                }
                for (c, b) in elif {
                    ctx.suppress_errexit = true;
                    let flow = self.exec_list(c, io, ctx);
                    ctx.suppress_errexit = saved;
                    if flow.kind != FlowKind::Normal {
                        return flow;
                    }
                    if self.status == 0 {
                        return self.exec_list(b, io, ctx);
                    }
                }
                match else_body {
                    Some(b) => self.exec_list(b, io, ctx),
                    None => {
                        self.status = 0;
                        Flow::normal(0)
                    }
                }
            }
            Stmt::While { cond, body, until } => {
                self.profile.flows += 1;
                let saved = ctx.suppress_errexit;
                let mut last_status = 0;
                loop {
                    ctx.suppress_errexit = true;
                    let flow = self.exec_list(cond.as_deref().unwrap_or(&[]), io, ctx);
                    ctx.suppress_errexit = saved;
                    // `while break; do` ends this loop like a break in the body.
                    match flow.kind {
                        FlowKind::Normal => {}
                        FlowKind::Break | FlowKind::Continue if flow.status > 1 => {
                            return Flow { kind: flow.kind, status: flow.status - 1 };
                        }
                        FlowKind::Break => {
                            last_status = 0;
                            break;
                        }
                        FlowKind::Continue => continue,
                        _ => return flow,
                    }
                    if (self.status == 0) == *until {
                        break;
                    }
                    let body_flow = self.exec_list(body, io, ctx);
                    match body_flow.kind {
                        FlowKind::Normal => last_status = body_flow.status,
                        // `break n` / `continue n` carry the remaining levels in status.
                        FlowKind::Break if body_flow.status > 1 => {
                            self.status = 0;
                            return Flow { kind: FlowKind::Break, status: body_flow.status - 1 };
                        }
                        FlowKind::Continue if body_flow.status > 1 => {
                            self.status = 0;
                            return Flow { kind: FlowKind::Continue, status: body_flow.status - 1 };
                        }
                        FlowKind::Break => {
                            last_status = 0;
                            break;
                        }
                        FlowKind::Continue => continue,
                        other => {
                            return Flow { kind: other, status: body_flow.status };
                        }
                    }
                }
                self.status = last_status;
                Flow::normal(last_status)
            }
            Stmt::For { var, list, body, line } => {
                self.lineno = *line;
                self.profile.flows += 1;
                let items: Vec<String> = match list {
                    Some(words) => {
                        let mut all = Vec::new();
                        for w in words {
                            match self.expand_word(w, io) {
                                Ok(mut v) => all.append(&mut v),
                                Err(e) => {
                                    return self.expansion_failed(&e, io);
                                }
                            }
                        }
                        all
                    }
                    None => self.positional.clone(),
                };
                let mut last_status = 0;
                for item in items {
                    self.set_var(var, item);
                    let body_flow = self.exec_list(body, io, ctx);
                    match body_flow.kind {
                        FlowKind::Normal => last_status = body_flow.status,
                        // `break n` / `continue n` carry the remaining levels in status.
                        FlowKind::Break if body_flow.status > 1 => {
                            self.status = 0;
                            return Flow { kind: FlowKind::Break, status: body_flow.status - 1 };
                        }
                        FlowKind::Continue if body_flow.status > 1 => {
                            self.status = 0;
                            return Flow { kind: FlowKind::Continue, status: body_flow.status - 1 };
                        }
                        FlowKind::Break => {
                            last_status = 0;
                            break;
                        }
                        FlowKind::Continue => continue,
                        other => return Flow { kind: other, status: body_flow.status },
                    }
                }
                self.status = last_status;
                Flow::normal(last_status)
            }
            Stmt::Case { word, items, line } => {
                self.lineno = *line;
                self.profile.flows += 1;
                let value = match self.expand_text(&word.raw, word.quoted, true, io) {
                    Ok(v) => v.join(""),
                    Err(e) => return self.expansion_failed(&e, io),
                };
                let mut matched = false;
                let mut status = 0;
                for item in items {
                    if !matched {
                        for p in &item.patterns {
                            let pattern = match self.expand_pattern(p, io) {
                                Ok(p) => p,
                                Err(e) => return self.expansion_failed(&e, io),
                            };
                            if glob_match(&pattern, &value) {
                                matched = true;
                                break;
                            }
                        }
                    }
                    if !matched {
                        continue;
                    }
                    let flow = self.exec_list(&item.body, io, ctx);
                    if flow.kind != FlowKind::Normal {
                        return flow;
                    }
                    status = flow.status;
                    if !item.fallthrough {
                        break;
                    }
                }
                self.status = status;
                Flow::normal(status)
            }
            Stmt::FunctionDef { name, body } => {
                self.functions.insert(name.clone(), Rc::new(body.clone()));
                Flow::normal(0)
            }
            Stmt::Block(body) => self.exec_list(body, io, ctx),
            Stmt::Background(inner) => {
                // POSIX: without job control an asynchronous list reads
                // /dev/null unless it redirects stdin itself.
                let mut bg_io = io.clone();
                if !self.job_control() {
                    if let Ok(null) = File::open("/dev/null") {
                        bg_io.stdin = InputStream::File(null);
                    }
                }
                // Every process of the job is started here; under `set -m`
                // they share a new process group that never gets the terminal.
                let saved = (self.depth, self.job_pg.replace((0, false)));
                self.depth = 1;
                self.async_list = true;
                let stages = match inner.as_ref() {
                    Stmt::Pipeline(stages) => self.start_pipeline(stages, &bg_io, ctx, true).0,
                    Stmt::Simple(_) => self.start_pipeline(std::slice::from_ref(inner.as_ref()), &bg_io, ctx, true).0,
                    _ => vec![self.fork_stage(inner, bg_io, -1, ctx)],
                };
                self.async_list = false;
                let pgid = if self.job_control() { self.job_pg.map_or(0, |p| p.0) } else { 0 };
                (self.depth, self.job_pg) = saved;
                let Some(last) = stages.iter().rev().find_map(|s| if let Stage::Pid(p) = s { Some(*p) } else { None }) else {
                    return Flow::normal(self.status);
                };
                let procs = stages
                    .iter()
                    .map(|s| match *s {
                        Stage::Pid(p) => (p, JobState::Running),
                        Stage::Done(status) => (0, JobState::Done(status << 8)),
                    })
                    .collect();
                let id = self.next_job_id();
                self.jobs.push(Job { id, procs, pgid, cmd: job_text(inner), pipefail: self.opts.pipefail, changed: false });
                self.last_bg_pid = Some(last);
                if self.opts.interactive && self.job_control() {
                    eprintln!("[{}] {}", id, last); // POSIX 2.9.3.1
                }
                self.status = 0;
                Flow::normal(0)
            }
            Stmt::Redirected { body, redirects } => {
                let mut body_io = io.clone();
                if let Some(flow) = self.apply_redirects(redirects, &mut body_io) {
                    self.status = flow.status;
                    return self.check_errexit(flow, ctx);
                }
                self.exec_stmt(body, &body_io, ctx)
            }
            Stmt::Braced { body, catch: None, always: None } => {
                // Plain POSIX `{ ...; }`: no structured error handling.
                self.profile.flows += 1;
                self.exec_list(body, io, ctx)
            }
            Stmt::Braced { body, catch, always } => {
                self.profile.flows += 1;
                let saved_opts = self.opts.clone();
                let saved_strict = self.strict;
                self.opts.nounset = true;
                self.opts.pipefail = true;
                self.strict = true;
                let mut flow = self.exec_list(body, io, ctx);
                self.opts = saved_opts;
                self.strict = saved_strict;

                if flow.kind == FlowKind::Catch {
                    if let Some(handler) = catch {
                        let mut pushed = false;
                        if let Some(name) = &handler.var {
                            let entries = vec![
                                ("cmd".to_string(), self.error_cmd.clone()),
                                ("status".to_string(), self.error_status.to_string()),
                                ("file".to_string(), self.script.clone()),
                                ("line".to_string(), self.error_line.to_string()),
                            ];
                            self.local_assocs.push(HashMap::from_iter([(name.clone(), entries)]));
                            pushed = true;
                        }
                        self.strict = saved_strict;
                        let handled = self.exec_list(&handler.body, io, ctx);
                        self.strict = saved_strict;
                        self.status = handled.status;
                        flow = handled;
                        if pushed {
                            self.local_assocs.pop();
                        }
                    }
                }

                if flow.kind != FlowKind::Exit {
                    if let Some(cleanup) = always {
                        self.strict = saved_strict;
                        let done = self.exec_list(cleanup, io, ctx);
                        self.strict = saved_strict;
                        if done.kind == FlowKind::Exit {
                            return done;
                        }
                        if done.kind == FlowKind::Catch {
                            return done;
                        }
                        if flow.kind == FlowKind::Normal {
                            flow = done;
                        }
                    }
                }
                self.status = flow.status;
                flow
            }
        }
    }

    /// Every stage but the last runs as a subshell; the last runs in the
    /// current shell (spec §2). Externals are spawned directly, output-only
    /// builtins run in-process into a buffer, and everything else (compound
    /// commands, functions, state-changing builtins) is forked.
    fn exec_pipeline(&mut self, stages: &[Stmt], io: &Io, ctx: &mut ExecCtx) -> Flow {
        self.profile.flows += 1;
        let n = stages.len();
        if self.opts.interactive
            && matches!(&stages[n - 1], Stmt::Simple(c) if c.words.first().is_some_and(|w| unquoted_is(&w.raw, "exit")))
            && !confirm_exit()
        {
            self.status = 1;
            return Flow::normal(1);
        }
        // Under `set -m` a top-level pipeline of processes is a job: its own
        // process group, with the terminal. One whose last stage runs in the
        // shell stays in the shell's group, where Ctrl-Z is refused.
        let job = self.depth <= 1 && self.job_control() && matches!(self.stage_kind(&stages[n - 1]), StageKind::Spawn);
        if job {
            self.job_pg = Some((0, true));
        }
        let (running, flow) = self.start_pipeline(stages, io, ctx, false);
        let pg = if job { self.job_pg.take() } else { None };
        let stage_status = self.wait_fg(&running, pg, || stages.iter().map(job_text).collect::<Vec<_>>().join(" | "));
        if flow.kind != FlowKind::Normal {
            return flow;
        }
        // POSIX: without pipefail only the last stage decides. With pipefail,
        // the rightmost non-zero stage decides (zsh-compatible with §2).
        // Spec §8: inside a `{ }` body, a stage before the last that died of
        // SIGPIPE (141) is not a failure, so `cmd | head` keeps working.
        let last = stage_status.len() - 1;
        let counted = |(i, s): (usize, &i32)| if self.strict && i < last && *s == 141 { 0 } else { *s };
        let status = if self.opts.pipefail {
            stage_status.iter().enumerate().map(counted).rev().find(|&s| s != 0).unwrap_or(0)
        } else {
            stage_status[stage_status.len() - 1]
        };
        self.status = status;
        let flow = Flow::normal(status);
        self.check_errexit(flow, ctx)
    }

    /// Start every stage of a pipeline. In the foreground the last stage runs
    /// in the current shell (spec §2; an external one is spawned); in the
    /// background it is a process like the others. Externals are spawned
    /// directly, output-only builtins run in-process into a buffer, and
    /// everything else (compound commands, functions, state-changing
    /// builtins) is forked.
    fn start_pipeline(&mut self, stages: &[Stmt], io: &Io, ctx: &mut ExecCtx, background: bool) -> (Vec<Stage>, Flow) {
        let n = stages.len();
        let mut running: Vec<Stage> = Vec::with_capacity(n);
        let mut next_stdin = io.stdin.clone();
        for (i, stage) in stages.iter().enumerate() {
            let stdin = std::mem::replace(&mut next_stdin, InputStream::Inherit);
            let last = i + 1 == n;
            if last && !background {
                let stage_io = Io { stdin, stdout: io.stdout.clone(), stderr: io.stderr.clone(), extra: io.extra.clone() };
                let flow = match stage {
                    Stmt::Simple(cmd) => {
                        let prepared = self.prepare_simple(cmd, &stage_io, ctx);
                        if let Some(mut child) = prepared.child {
                            // Inside $(...) the last stage writes to a pipe that must be
                            // drained into the capture buffer.
                            if let (OutputStream::Capture(buf), Some(mut out)) = (&io.stdout, child.stdout.take()) {
                                let _ = out.read_to_end(&mut buf.borrow_mut());
                            }
                            running.push(Stage::Pid(child.id() as i32));
                        } else {
                            running.push(Stage::Done(prepared.flow.status));
                        }
                        prepared.flow
                    }
                    _ => {
                        let flow = self.exec_stmt(stage, &stage_io, ctx);
                        running.push(Stage::Done(self.status));
                        flow
                    }
                };
                return (running, flow);
            }
            // A stage whose expansion assigns runs in a real subshell, so the
            // assignment stays there (POSIX 2.9.2), like every other stage.
            let kind = if assigns_when_expanded(stage) { StageKind::Fork } else { self.stage_kind(stage) };
            if let (StageKind::Buffered, Stmt::Simple(cmd), false) = (kind, stage, last) {
                let buf: Capture = Rc::new(RefCell::new(Vec::new()));
                let stage_io =
                    Io {
                    stdin,
                    stdout: OutputStream::Capture(buf.clone()),
                    stderr: io.stderr.clone(),
                    extra: io.extra.clone(),
                };
                let prepared = self.prepare_simple(cmd, &stage_io, ctx);
                running.push(Stage::Done(prepared.flow.status));
                next_stdin = InputStream::Bytes(Rc::new(RefCell::new(Cursor::new(buf.take()))));
                continue;
            }
            // A real pipe, not a socketpair: a writer whose reader has gone gets
            // SIGPIPE, never ECONNRESET. The last stage of a background
            // pipeline writes where the pipeline does.
            let (stdout, read) = if last {
                (io.stdout.clone(), None)
            } else {
                let (read, write) = io::pipe().expect("create pipe");
                (OutputStream::File(File::from(OwnedFd::from(write))), Some(File::from(OwnedFd::from(read))))
            };
            let stage_io = Io { stdin, stdout, stderr: io.stderr.clone(), extra: io.extra.clone() };
            match (kind, stage) {
                (StageKind::Spawn, Stmt::Simple(cmd)) => {
                    let prepared = self.prepare_simple(cmd, &stage_io, ctx);
                    running.push(match prepared.child {
                        Some(child) => Stage::Pid(child.id() as i32),
                        None => Stage::Done(prepared.flow.status),
                    });
                }
                _ => running.push(self.fork_stage(stage, stage_io, read.as_ref().map_or(-1, |r| r.as_raw_fd()), ctx)),
            }
            // stage_io (the parent's write end) is gone by now, so the next
            // stage sees EOF once this one finishes.
            if let Some(read) = read {
                next_stdin = InputStream::File(read);
            }
        }
        (running, Flow::normal(self.status))
    }

    /// Wait for foreground processes. `pg` is the process group of a job
    /// started under `set -m`: if it stops (Ctrl-Z), it joins the job table
    /// as a stopped job and every stage reports 148. Any other process that
    /// stops is continued: it belongs to something running in the shell
    /// process, which cannot be suspended (spec §2).
    fn wait_fg(&mut self, stages: &[Stage], pg: Option<(i32, bool)>, text: impl FnOnce() -> String) -> Vec<i32> {
        let pg = pg.filter(|p| p.0 != 0);
        let flags = if self.job_control() { WUNTRACED } else { 0 };
        let mut procs: Vec<(i32, JobState)> = Vec::with_capacity(stages.len());
        for stage in stages {
            procs.push(match *stage {
                Stage::Done(status) => (0, JobState::Done(status << 8)),
                Stage::Pid(pid) => loop {
                    let Some(raw) = self.wait_pid(pid, flags) else {
                        break (pid, JobState::Done(1 << 8));
                    };
                    let state = job_state(raw);
                    if state != JobState::Stopped || pg.is_some() {
                        break (pid, state);
                    }
                    unsafe { kill(pid, SIGCONT) };
                },
            });
        }
        if let Some((_, true)) = pg {
            if self.tty_fd >= 0 {
                unsafe { tcsetpgrp(self.tty_fd, getpgrp()) };
            }
        }
        // A command killed by Ctrl-C ends the whole command line, as if the
        // shell had been interrupted itself.
        if self.opts.interactive
            && !self.traps.contains_key("INT")
            && procs.iter().any(|p| matches!(p.1, JobState::Done(raw) if raw & 0x7f == SIGINT))
        {
            INTERRUPTED.store(true, std::sync::atomic::Ordering::SeqCst);
            eprintln!(); // the terminal echoed ^C without a newline
        }
        if let (Some((pgid, _)), true) = (pg, procs.iter().any(|p| p.1 == JobState::Stopped)) {
            let id = self.next_job_id();
            let n = procs.len();
            self.jobs.push(Job { id, procs, pgid, cmd: text(), pipefail: self.opts.pipefail, changed: false });
            self.report_stopped();
            return vec![128 + SIGTSTP; n];
        }
        if !self.orphans.is_empty() {
            self.reap_orphans();
        }
        procs.iter().map(|p| if let JobState::Done(raw) = p.1 { wait_status(raw) } else { 128 + SIGTSTP }).collect()
    }

    /// Job control is on in this process: `set -m`, and not a subshell.
    /// `[1] + Stopped  cmd` for the job that just stopped (the newest).
    fn report_stopped(&self) {
        let nl = if unsafe { isatty(2) } == 1 { "\n" } else { "" }; // after the ^Z echo
        eprint!("{}{}", nl, self.job_line(self.jobs.len() - 1, false));
    }

    fn job_control(&self) -> bool {

        self.opts.monitor && !self.subshell
    }

    /// How a process started now relates to job control.
    fn spawn_pg(&self) -> Pg {
        if !self.job_control() {
            return Pg::Off;
        }
        match self.job_pg {
            Some((pgid, term)) if self.depth <= 1 => Pg::Job(pgid, term),
            _ => Pg::Refuse,
        }
    }

    /// Parent side of starting a job's process: it joins the job's process
    /// group (leading it when it is the first) and gets the terminal. The
    /// child does the same, so neither waits on the other.
    fn join_job(&mut self, pid: i32) {
        if let Pg::Job(pgid, term) = self.spawn_pg() {
            let pgid = if pgid == 0 { pid } else { pgid };
            unsafe { setpgid(pid, pgid) };
            if term && self.tty_fd >= 0 {
                unsafe { tcsetpgrp(self.tty_fd, pgid) };
            }
            self.job_pg = Some((pgid, term));
        }
    }

    /// Signal dispositions a new child must change: what the shell catches
    /// or ignores for itself goes back to the default, except signals a
    /// `trap '' SIG` ignores. Under `Pg::Refuse` Ctrl-Z stays ignored.
    fn child_signals(&self, pg: Pg) -> Vec<(i32, usize)> {
        let mut sigs = Vec::new();
        if self.job_sigs {
            sigs.extend([(SIGTTIN, SIG_DFL), (SIGTTOU, SIG_DFL)]);
        }
        if self.opts.interactive {
            for (name, sig) in [("INT", SIGINT), ("QUIT", SIGQUIT), ("TERM", SIGTERM)] {
                if self.traps.get(name).is_none_or(|a| a.as_deref() != Some("")) {
                    sigs.push((sig, SIG_DFL));
                }
            }
        }
        match pg {
            Pg::Refuse => sigs.push((SIGTSTP, SIG_IGN)),
            _ if self.tstp_caught => sigs.push((SIGTSTP, SIG_DFL)),
            _ => {}
        }
        if self.chld_caught && !self.traps.contains_key("CHLD") {
            sigs.push((SIGCHLD, SIG_DFL));
        }
        if self.async_list && !self.job_control() {
            sigs.extend([(SIGINT, SIG_IGN), (SIGQUIT, SIG_IGN)]);
        }
        sigs
    }


    fn stage_kind(&self, stage: &Stmt) -> StageKind {
        let Stmt::Simple(cmd) = stage else {
            return StageKind::Fork;
        };
        // Name as written; a name produced by expansion is treated as external.
        let Some(name) = cmd.words.iter().find(|w| !is_assignment_word(w)).map(|w| w.raw.as_str()) else {
            return StageKind::Fork; // bare assignments must not leak out
        };
        if matches!(name, "echo" | "printf" | "true" | "false" | ":" | "test" | "[" | "pwd") {
            StageKind::Buffered
        } else if self.functions.contains_key(name) || is_builtin(name) {
            StageKind::Fork
        } else {
            StageKind::Spawn
        }
    }

    /// Run one pipeline stage in a forked copy of the shell. `own_read` is the
    /// read end of this stage's output pipe, closed in the child so a reader
    /// that exits delivers SIGPIPE instead of blocking the child forever.
    /// `pgrp`: the child leads a new process group (a job under `set -m`).
    fn fork_stage(&mut self, stage: &Stmt, stage_io: Io, own_read: RawFd, ctx: &ExecCtx) -> Stage {
        let _ = io::stdout().flush();
        let pg = self.spawn_pg();
        let pid = unsafe { fork() };
        if pid < 0 {
            self.error("fork failed", &stage_io);
            return Stage::Done(1);
        }
        if pid > 0 {
            self.join_job(pid);
            return Stage::Pid(pid);
        }
        unsafe {
            close(own_read);
            signal(SIGPIPE, SIG_DFL);
            if let Pg::Job(pgid, term) = pg {
                setpgid(0, pgid);
                if term && self.tty_fd >= 0 {
                    tcsetpgrp(self.tty_fd, getpgrp());
                }
            }
        }
        // A subshell starts with caught signals back at their defaults;
        // ignored ones stay ignored.
        let caught: Vec<String> = self.traps.iter().filter(|(_, a)| a.as_deref() != Some("")).map(|(k, _)| k.clone()).collect();
        for name in caught {
            if let Some(num) = signal_number(&name) {
                unsafe { signal(num, SIG_DFL) };
            }
            self.traps.remove(&name);
        }
        // After the reset: an asynchronous list keeps SIGINT ignored.
        for (sig, handler) in self.child_signals(pg) {
            unsafe { signal(sig, handler) };
        }
        // A subshell has no job control of its own.
        (self.subshell, self.job_sigs, self.tstp_caught, self.chld_caught, self.async_list) = (true, false, false, false, false);
        self.subshell_undo = None; // a real process: its changes die with it, `exec` replaces it
        let mut sub_ctx = ExecCtx { suppress_errexit: ctx.suppress_errexit, in_function: ctx.in_function };
        let flow = self.exec_stmt(stage, &stage_io, &mut sub_ctx);
        let status = match flow.kind {
            FlowKind::Normal | FlowKind::Break | FlowKind::Continue => self.status,
            FlowKind::Exit | FlowKind::Return | FlowKind::Catch => flow.status,
        };
        let _ = io::stdout().flush();
        unsafe { _exit(status) }
    }

    fn exec_simple(&mut self, cmd: &SimpleCommand, io: &Io, ctx: &mut ExecCtx) -> Flow {
        // A top-level external command under `set -m` is a job (see exec_pipeline).
        let job = self.depth <= 1 && self.job_control();
        if job {
            self.job_pg = Some((0, true));
        }
        let prepared = self.prepare_simple(cmd, io, ctx);
        let pg = if job { self.job_pg.take() } else { None };
        let mut flow = prepared.flow;
        if let Some(mut child) = prepared.child {
            if let (OutputStream::Capture(buf), Some(mut out)) = (&io.stdout, child.stdout.take()) {
                let _ = out.read_to_end(&mut buf.borrow_mut());
            }
            let status = self.wait_fg(&[Stage::Pid(child.id() as i32)], pg, || job_text(&Stmt::Simple(cmd.clone())));
            flow = Flow::normal(status[0]);
        }
        self.status = flow.status;
        self.check_errexit(flow, ctx)
    }

    /// A substitution that failed inside a `{ }` body: go to its `catch`.
    fn take_subst_failure(&mut self) -> Option<Flow> {
        let (cmd, status) = self.subst_failure.take()?;
        self.error_cmd = cmd;
        self.error_line = self.lineno;
        self.error_status = status;
        self.status = status;
        Some(Flow { kind: FlowKind::Catch, status })
    }

    /// Expansion errors (`${x:?}`, `set -u`, array misuse) end a script; inside
    /// a `{ } catch` body they go to the handler instead. A malformed `${...}`
    /// is a syntax error, status 2 as in dash.
    fn expansion_failed(&mut self, msg: &str, io: &Io) -> Flow {
        self.error(msg, io);
        let status = if msg.starts_with("bad substitution") || msg.starts_with("parse error") { 2 } else { 1 };
        self.status = status;
        if self.strict {
            self.error_status = status;
            return Flow { kind: FlowKind::Catch, status };
        }
        self.fatal(status)
    }

    fn check_errexit(&mut self, flow: Flow, ctx: &ExecCtx) -> Flow {
        if flow.kind != FlowKind::Normal {
            return flow;
        }
        if !ctx.suppress_errexit && flow.status != 0 {
            if self.strict {
                self.error_status = flow.status;
                return Flow { kind: FlowKind::Catch, status: flow.status };
            }
            if self.opts.errexit {
                return Flow { kind: FlowKind::Exit, status: flow.status };
            }
        }
        flow
    }

    /// Expand words, apply redirections and either run a builtin/function or
    /// spawn an external command. External children are returned un-waited so
    /// pipelines can start every stage before blocking on any of them.
    fn prepare_simple(&mut self, cmd: &SimpleCommand, io: &Io, ctx: &mut ExecCtx) -> Prepared {
        self.last_subst_status = None;
        self.lineno = cmd.line;
        // Only `catch` reads the failing command text, and only `{ }` bodies
        // (strict mode) catch, so skip building it elsewhere.
        if self.strict && !cmd.words.is_empty() {
            self.error_cmd = cmd.words.iter().map(|w| w.raw.as_str()).collect::<Vec<_>>().join(" ");
            self.error_line = cmd.line;
        }
        if cmd.words.len() == 1 {
            if let Some((name, assoc, items)) = array_literal_parts(&cmd.words[0].raw) {
                self.profile.commands += 1;
                let mut cmd_io = io.clone();
                if let Some(flow) = self.apply_redirects(&cmd.redirects, &mut cmd_io) {
                    return Prepared { flow, child: None };
                }
                return self.assign_array(&name, assoc, &items, io);
            }
        }
        if cmd.words.len() >= 2 {
            let decl = cmd.words[0].raw.as_str();
            if matches!(decl, "local" | "readonly" | "export") {
                if let Some(flow) = self.prepare_declaration(decl, &cmd.words[1..], &cmd.redirects, io) {
                    return Prepared { flow, child: None };
                }
            }
        }
        if let Some((var, method, args)) = cmd.words.first().and_then(|w| method_parts(&w.raw)) {
            self.profile.commands += 1;
            let mut cmd_io = io.clone();
            if let Some(flow) = self.apply_redirects(&cmd.redirects, &mut cmd_io) {
                return Prepared { flow, child: None };
            }
            return self.run_method(&var, &method, &args, &cmd_io);
        }
        // POSIX 2.9.1 order: command words, then redirects, then assignment
        // values (so `x=$(cmd) 2>/dev/null` silences cmd).
        let mut raw_assignments: Vec<(String, String, QuoteKind)> = Vec::new();
        let mut words: Vec<String> = Vec::new();
        let mut declaration = false;
        let mut saw_command = false;
        // Words so far are all `command`/`builtin`: `command export x=$y` is still a
        // declaration (POSIX.1-2024).
        let mut only_command = false;
        for w in &cmd.words {
            if !saw_command && is_assignment_word(w) {
                match assignment_parts(w) {
                    Ok((k, v)) => {
                        raw_assignments.push((k, v, w.quoted));
                        continue;
                    }
                    Err(e) => {
                        self.error(&e, io);
                        return Prepared::normal(1);
                    }
                }
            }
            if !saw_command || only_command {
                declaration = ["export", "readonly", "local"].iter().any(|n| unquoted_is(&w.raw, n));
                only_command = unquoted_is(&w.raw, "command") || unquoted_is(&w.raw, "builtin");
            } else if declaration && is_assignment_word(w) {
                // Declaration utilities expand `name=value` like an assignment:
                // no field splitting or globbing (`local x=$1`).
                if let Ok((k, v)) = assignment_parts(w) {
                    match self.expand_assignment(&v, w.quoted, io) {
                        Ok(value) => words.push(format!("{}={}", k, value)),
                        Err(e) => return Prepared { flow: self.expansion_failed(&e, io), child: None },
                    }
                    continue;
                }
            }
            saw_command = true;
            match self.expand_word(w, io) {
                Ok(mut v) => words.append(&mut v),
                Err(e) => {
                    return Prepared { flow: self.expansion_failed(&e, io), child: None };
                }
            }
        }
        self.profile.commands += 1;
        // Without redirects the command uses the caller's streams as they are.
        let redirected;
        let cmd_io: &Io = if cmd.redirects.is_empty() {
            io
        } else {
            let mut owned = io.clone();
            if let Some(flow) = self.apply_redirects(&cmd.redirects, &mut owned) {
                return Prepared { flow, child: None };
            }
            redirected = owned;
            &redirected
        };
        // Left to right: `A=1 B=$A cmd` sees A in B. Before a command the
        // values are only visible during expansion here; the code below
        // applies them with the right lifetime.
        let mut assignments: Vec<(String, String)> = Vec::with_capacity(raw_assignments.len());
        let mut saved: Vec<(String, Option<String>)> = Vec::new();
        let sequential = raw_assignments.len() > 1;
        for (k, v, quoted) in raw_assignments {
            match self.expand_assignment(&v, quoted, &cmd_io) {
                // POSIX 2.9.1: a variable assignment error; the command does
                // not run (`ro=1 cmd`).
                Ok(_) if self.readonly.contains(&k) => {
                    return Prepared { flow: self.expansion_failed(&format!("{}: is read only", k), &cmd_io), child: None };
                }
                Ok(value) => {
                    if sequential {
                        saved.push((k.clone(), self.var(&k)));
                        self.set_var(&k, value.clone());
                    }
                    assignments.push((k, value));
                }
                Err(e) => return Prepared { flow: self.expansion_failed(&e, &cmd_io), child: None },
            }
        }
        if self.opts.xtrace && !(words.is_empty() && assignments.is_empty()) {
            self.trace(&assignments, &words, io);
        }
        if !words.is_empty() {
            for (k, old) in saved.into_iter().rev() {
                match old {
                    Some(v) => self.set_var(&k, v),
                    None => {
                        self.globals.remove(&k);
                    }
                }
            }
        }
        if let Some(flow) = self.take_subst_failure() {
            return Prepared { flow, child: None };
        }
        if words.is_empty() {
            for (k, v) in assignments {
                self.set_var(&k, v);
            }
            return Prepared::normal(self.last_subst_status.unwrap_or(0));
        }
        let name = words[0].clone();
        let args = &words[1..];
        // POSIX: special builtins are found before functions.
        let function = if is_special_builtin(&name) { None } else { self.functions.get(&name).cloned() };
        if let Some(body) = function {
            let saved_positional = std::mem::replace(&mut self.positional, args.to_vec());
            self.locals.push(HashMap::default());
            self.local_arrays.push(HashMap::default());
            self.local_assocs.push(HashMap::default());
            // `x=1 f`: x is set, and exported, for the call only.
            for (k, v) in &assignments {
                self.make_local(k);
                self.set_var(k, v.clone());
                self.exported.insert(k.clone());
            }
            let saved = ctx.in_function;
            ctx.in_function = true;
            let flow = self.exec_list(&body, &cmd_io, ctx);
            ctx.in_function = saved;
            self.pop_locals();
            self.local_arrays.pop();
            self.local_assocs.pop();
            self.positional = saved_positional;
            self.status = flow.status;
            // `return` ends the function; it must not escape to the caller's
            // statement list. Catches and loop controls keep propagating.
            let flow = if flow.kind == FlowKind::Return {
                Flow::normal(flow.status)
            } else {
                flow
            };
            return Prepared { flow, child: None };
        }
        // `builtin command ...` / `builtin exec ...` need the handling below;
        // other `builtin name` calls go through the `builtin` builtin.
        let mut words = &words[..];
        while words[0] == "builtin" && words.get(1).is_some_and(|t| matches!(t.as_str(), "builtin" | "command" | "exec")) {
            words = &words[1..];
        }
        let name = words[0].as_str();
        let args = &words[1..];
        // `command` suppresses function lookup; `-p` uses a fixed safe PATH.
        // `-v`/`-V` are queries handled wholly by the builtin.
        if name == "command" {
            let mut j = 1;
            let mut first = 1; // after the last nested `command`
            let mut default_path = false;
            let mut query = false;
            let mut bad = false;
            while j < words.len() {
                match words[j].as_str() {
                    "command" if !query => { j += 1; first = j; } // `command command cmd`
                    "-p" => { default_path = true; j += 1; }
                    "-v" | "-V" => { query = true; j += 1; }
                    "--" => { j += 1; break; }
                    s if s.starts_with('-') && s.len() > 1 => { bad = true; break; }
                    _ => break,
                }
            }
            if bad {
                self.error("command: invalid option", &cmd_io);
                return Prepared::normal(2);
            }
            if query || j >= words.len() {
                let flow = self.builtin_with("command", &words[first..], assignments, false, &cmd_io);
                return Prepared { flow, child: None };
            }
            let mut target_words = vec![words[j].clone()];
            target_words.extend_from_slice(&words[j + 1..]);
            if is_builtin(&target_words[0]) {
                // POSIX: through `command` a special builtin loses its special
                // properties: assignments last for the command only, and an
                // error does not end the shell.
                let mut flow = self.builtin_with(&target_words[0], &target_words[1..], assignments, false, &cmd_io);
                if flow.kind == FlowKind::Exit && self.error_exit {
                    self.error_exit = false;
                    flow = Flow::normal(flow.status);
                    self.status = flow.status;
                }
                return Prepared { flow, child: None };
            }
            return match self.spawn_external(&target_words, &assignments, &cmd_io, default_path) {
                Ok(child) => Prepared { flow: Flow::normal(self.status), child: Some(child) },
                Err((e, status)) => {
                    self.error(&e, &cmd_io);
                    Prepared::normal(status)
                }
            };
        }
        if name == "exec" {
            return Prepared { flow: self.exec_builtin(args, &assignments, &cmd.redirects, &cmd_io), child: None };
        }
        if is_builtin(&name) {
            // Assignments before special builtins persist (spec §2); before
            // regular builtins they last for the command only.
            let flow = self.builtin_with(&name, args, assignments, is_special_builtin(&name), &cmd_io);
            return Prepared { flow, child: None };
        }
        match self.spawn_external(&words, &assignments, &cmd_io, false) {
            Ok(child) => Prepared { flow: Flow::normal(self.status), child: Some(child) },
            Err((e, status)) => {
                self.error(&e, &cmd_io);
                Prepared::normal(status)
            }
        }
    }

    /// Run builtin `name` after the command's assignments, which stay
    /// afterwards only with `keep` (a special builtin called directly).
    fn builtin_with(&mut self, name: &str, args: &[String], assignments: Vec<(String, String)>, keep: bool, io: &Io) -> Flow {
        self.profile.builtins += 1;
        let saved: Vec<(String, Option<String>)> =
            if keep { Vec::new() } else { assignments.iter().map(|(k, _)| (k.clone(), self.var(k))).collect() };
        for (k, v) in assignments {
            self.set_var(&k, v);
        }
        let flow = self.builtin(name, args, io);
        for (k, old) in saved {
            match old {
                Some(v) => self.set_var(&k, v),
                None => {
                    self.globals.remove(&k);
                }
            }
        }
        self.status = flow.status;
        flow
    }

    /// `local x=1 a=(...) m=([k]=v)`: array literals mixed with scalar
    /// assignments in a single declaration command.
    fn prepare_declaration(
        &mut self,
        decl: &str,
        words: &[Word],
        redirects: &[Redirect],
        io: &Io,
    ) -> Option<Flow> {
        if !words.iter().any(|w| array_literal_parts(&w.raw).is_some()) {
            return None;
        }
        self.profile.commands += 1;
        let mut cmd_io = io.clone();
        if let Some(flow) = self.apply_redirects(redirects, &mut cmd_io) {
            return Some(flow);
        }
        for w in words {
            if let Some((name, assoc, items)) = array_literal_parts(&w.raw) {
                if decl == "export" {
                    self.error("export: arrays cannot be exported", &cmd_io);
                    return Some(Flow::normal(1));
                }
                if decl == "local" {
                    self.make_local_array(&name, assoc);
                }
                let prepared = self.assign_array(&name, assoc, &items, &cmd_io);
                if prepared.flow.status != 0 {
                    return Some(prepared.flow);
                }
            } else {
                let (k, v) = match assignment_parts(w) {
                    Ok(pair) => pair,
                    Err(e) => {
                        self.error(&e, &cmd_io);
                        return Some(Flow::normal(1));
                    }
                };
                let v = match self.expand_assignment(&v, w.quoted, io) {
                    Ok(value) => value,
                    Err(e) => {
                        return Some(self.expansion_failed(&e, &cmd_io));
                    }
                };
                if decl == "local" {
                    self.make_local(&k);
                }
                self.set_var(&k, v);
                if decl == "readonly" {
                    self.readonly.insert(k);
                }
            }
        }
        Some(Flow::normal(0))
    }

    fn assign_array(&mut self, name: &str, assoc: bool, items: &[Word], io: &Io) -> Prepared {
        if assoc {
            let mut entries: Vec<(String, String)> = Vec::new();
            for item in items {
                let Some(rest) = item.raw.strip_prefix('[') else {
                    self.error("associative array items must be [key]=value", io);
                    return Prepared::normal(1);
                };
                let Some((key, value)) = rest.split_once("]=") else {
                    self.error("associative array items must be [key]=value", io);
                    return Prepared::normal(1);
                };
                let key_word = Word { raw: key.to_string(), quoted: item.quoted };
                let value_word = Word { raw: value.to_string(), quoted: item.quoted };
                let (key, value) = match (self.expand_scalar_word(&key_word, io), self.expand_scalar_word(&value_word, io)) {
                    (Ok(k), Ok(v)) => (k, v),
                    (Err(e), _) | (_, Err(e)) => {
                        return Prepared { flow: self.expansion_failed(&e, io), child: None };
                    }
                };
                if let Some(pair) = entries.iter_mut().find(|(k, _)| *k == key) {
                    pair.1 = value;
                } else {
                    entries.push((key, value));
                }
            }
            self.set_assoc(name, entries);
        } else {
            let mut values = Vec::new();
            for item in items {
                match self.expand_word(item, io) {
                    Ok(mut v) => values.append(&mut v),
                    Err(e) => {
                    return Prepared { flow: self.expansion_failed(&e, io), child: None };
                    }
                }
            }
            self.set_array(name, values);
        }
        Prepared::normal(0)
    }

    fn run_method(&mut self, var: &str, method: &str, args: &[Word], io: &Io) -> Prepared {
        let mut values = Vec::new();
        for arg in args {
            match self.expand_word(arg, io) {
                Ok(mut v) => values.append(&mut v),
                Err(e) => {
                    return Prepared { flow: self.expansion_failed(&e, io), child: None };
                }
            }
        }
        let fail = |shell: &Self, msg: &str, io: &Io| {
            shell.error(msg, io);
            Prepared::normal(1)
        };
        let index = || values.first().and_then(|s| s.parse::<usize>().ok());
        if let Some(mut vals) = self.array_values(var) {
            let status = match method {
                "push" if !values.is_empty() => {
                    vals.extend(values);
                    self.set_array(var, vals);
                    0
                }
                "pop" => match vals.pop() {
                    Some(_) => {
                        self.set_array(var, vals);
                        0
                    }
                    None => return fail(self, "pop: empty array", io),
                },
                "set" | "insert" => match (index(), values.get(1)) {
                    (Some(idx), Some(value)) if idx > 0 && idx <= vals.len() + 1 => {
                        if method == "set" {
                            vals[idx - 1] = value.clone();
                        } else {
                            vals.insert(idx - 1, value.clone());
                        }
                        self.set_array(var, vals);
                        0
                    }
                    _ => return fail(self, "array index out of range", io),
                },
                "remove" => match index() {
                    Some(idx) if idx > 0 && idx <= vals.len() => {
                        vals.remove(idx - 1);
                        self.set_array(var, vals);
                        0
                    }
                    _ => return fail(self, "array index out of range", io),
                },
                _ => return fail(self, &format!("unknown array method '{}'", method), io),
            };
            return Prepared::normal(status);
        }
        if let Some(mut entries) = self.assoc_entries(var) {
            let status = match method {
                "set" if values.len() >= 2 => {
                    self.assoc_set(var, &values[0], &values[1]);
                    0
                }
                "remove" if !values.is_empty() => {
                    entries.retain(|(k, _)| *k != values[0]);
                    self.set_assoc(var, entries);
                    0
                }
                "has" if !values.is_empty() => {
                    if entries.iter().any(|(k, _)| *k == values[0]) { 0 } else { 1 }
                }
                _ => return fail(self, &format!("unknown associative array method '{}'", method), io),
            };
            return Prepared::normal(status);
        }
        fail(self, &format!("{}: not an array", var), io)
    }

    fn apply_redirects(&mut self, redirects: &[Redirect], io: &mut Io) -> Option<Flow> {
        for r in redirects {
            self.profile.redirects += 1;
            // Targets get the usual expansions but no field splitting.
            let expanded = match &r.target {
                RedirectTarget::Word(w) => self.expand_scalar_word(w, io),
                RedirectTarget::HereDoc { body, expand: true, .. } => self.expand_here_doc(body, io),
                RedirectTarget::HereDoc { body, .. } => Ok(body.clone()),
            };
            let target = match expanded {
                Ok(t) => t,
                Err(e) => {
                    return Some(self.expansion_failed(&e, io));
                }
            };
            let fd = r.descriptor.unwrap_or(match r.op {
                RedirectOp::Input | RedirectOp::InputHereDoc | RedirectOp::DuplicateIn | RedirectOp::ReadWrite => 0,
                _ => 1,
            });
            // `set -C`: `>` must not overwrite an existing regular file.
            if r.op == RedirectOp::Output
                && self.opts.noclobber
                && std::fs::metadata(&*os(&target)).is_ok_and(|m| m.is_file())
            {
                self.error(&format!("{}: cannot overwrite existing file", target), io);
                return Some(Flow::normal(1));
            }
            let result = match r.op {
                RedirectOp::ReadWrite => OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&*os(&target))
                    .map(|f| set_fd(io, fd, f.into()))
                    .map_err(|e| format!("cannot open {}: {}", target, e)),
                RedirectOp::Input => File::open(&*os(&target))
                    .map(|f| set_fd(io, fd, f.into()))
                    .map_err(|e| format!("cannot open {}: {}", target, e)),
                RedirectOp::Output | RedirectOp::Clobber | RedirectOp::Append => OpenOptions::new()
                    .write(true)
                    .create(true)
                    .append(r.op == RedirectOp::Append)
                    .truncate(r.op != RedirectOp::Append)
                    .open(&*os(&target))
                    .map(|f| set_fd(io, fd, f.into()))
                    .map_err(|e| format!("cannot open {}: {}", target, e)),
                RedirectOp::InputHereDoc if fd == 0 => {
                    io.stdin = InputStream::Bytes(Rc::new(RefCell::new(Cursor::new(encode(&target).into_owned()))));
                    Ok(())
                }
                RedirectOp::InputHereDoc => {
                    let data = RefCell::new(Cursor::new(encode(&target).into_owned()));
                    bytes_file(&data).map(|f| set_fd(io, fd, f.into()))
                }
                RedirectOp::DuplicateOut | RedirectOp::DuplicateIn => dup_fd(fd, &target, io),
            };
            if let Err(e) = result {
                self.error(&e, io);
                return Some(Flow::normal(1));
            }
        }
        None
    }

    fn spawn_external(
        &mut self,
        words: &[String],
        assignments: &[(String, String)],
        io: &Io,
        default_path: bool,
    ) -> Result<Child, (String, i32)> {
        let mut cmd = self.external_command(words, assignments, io, default_path).map_err(|e| (format!("{}: {}", words[0], e), 127))?;
        let spawned = match cmd.spawn() {
            // POSIX: an executable without a `#!` line (ENOEXEC) is run as a
            // shell script by a new shell.
            Err(e) if e.raw_os_error() == Some(ENOEXEC) => {
                let exe = std::env::current_exe().map_err(|e| (e.to_string(), 126))?;
                let path = from_os(cmd.get_program());
                let mut script = vec![from_os(exe.as_os_str()), path];
                script.extend_from_slice(&words[1..]);
                self.external_command(&script, assignments, io, false).map_err(|e| (e, 126))?.spawn()
            }
            other => other,
        };
        // POSIX: 127 when the command is not found, 126 when it cannot run.
        let child = spawned.map_err(|e| match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::InvalidFilename => (format!("{}: not found", words[0]), 127),
            io::ErrorKind::PermissionDenied => (format!("{}: permission denied", words[0]), 126),
            _ => (format!("{}: {}", words[0], e), 126),
        })?;
        self.join_job(child.id() as i32);
        self.profile.forks += 1;
        if !words[0].contains('/') && !default_path && !assignments.iter().any(|(k, _)| k == "PATH") {
            self.hash_table_for_path();
            self.hashed.insert(words[0].clone(), from_os(cmd.get_program()));
        }
        Ok(child)
    }

    /// `exec cmd...` replaces the shell; `exec` with only redirects makes
    /// them permanent by moving the opened files onto the shell's own fds.
    fn exec_builtin(
        &mut self,
        args: &[String],
        assignments: &[(String, String)],
        redirects: &[Redirect],
        cmd_io: &Io,
    ) -> Flow {
        let args = if args.first().is_some_and(|a| a == "--") { &args[1..] } else { args };
        let _ = io::stdout().flush();
        if !args.is_empty() && self.subshell_undo.is_some() {
            // An in-process subshell is not a process of its own: `exec cmd`
            // runs cmd (with the redirections, already in `cmd_io`) and ends
            // the subshell with its status instead of replacing the shell.
            let status = match self.spawn_external(args, assignments, cmd_io, false) {
                Ok(mut child) => {
                    if let (OutputStream::Capture(buf), Some(mut out)) = (&cmd_io.stdout, child.stdout.take()) {
                        let _ = out.read_to_end(&mut buf.borrow_mut());
                    }
                    self.wait_fg(&[Stage::Pid(child.id() as i32)], None, String::new)[0]
                }
                Err((e, status)) => {
                    self.error(&format!("exec: {}", e), cmd_io);
                    status
                }
            };
            // As if replaced: the subshell's EXIT trap does not run.
            self.traps.remove("EXIT");
            return Flow { kind: FlowKind::Exit, status };
        }
        if !args.is_empty() {
            let err = match self.external_command(args, assignments, cmd_io, false) {
                Ok(mut command) => command.exec(),
                Err(e) => io::Error::new(io::ErrorKind::NotFound, e),
            };
            self.error(&format!("exec: {}: {}", args[0], err), cmd_io);
            let status = if err.kind() == io::ErrorKind::NotFound { 127 } else { 126 };
            return self.fatal(status);
        }
        for (k, v) in assignments {
            self.set_var(k, v.clone());
        }
        for r in redirects {
            let fd = r.descriptor.unwrap_or(match r.op {
                RedirectOp::Input | RedirectOp::InputHereDoc | RedirectOp::DuplicateIn | RedirectOp::ReadWrite => 0,
                _ => 1,
            });
            self.save_fd(fd as i32);
            // `exec 3>&-` closes the shell's own fd.
            if fd > 2 && cmd_io.extra.iter().rev().find(|(k, _)| *k == fd).is_some_and(|(_, f)| f.is_none()) {
                unsafe { close(fd as i32) };
                continue;
            }
            let res = fd_of(cmd_io, fd).and_then(|src| {
                if src.as_raw_fd() == fd as i32 {
                    // The copy already landed on `fd`: keep it, inheritable.
                    unsafe { fcntl(src.into_raw_fd(), F_SETFD, 0) };
                    Ok(())
                } else if unsafe { dup2(src.as_raw_fd(), fd as i32) } < 0 {
                    Err(io::Error::last_os_error().to_string())
                } else {
                    Ok(())
                }
            });
            if let Err(e) = res {
                self.error(&format!("exec: fd {}: {}", fd, e), cmd_io);
                return Flow::normal(1);
            }
        }
        Flow::normal(0)
    }

    /// In an in-process subshell, note process state about to change, the
    /// first time only, so the subshell can put it back when it ends.
    fn undo_later(&mut self, change: impl FnOnce() -> Undo, same: impl Fn(&Undo) -> bool) {
        if let Some(list) = &mut self.subshell_undo {
            if !list.iter().any(same) {
                list.push(change());
            }
        }
    }

    /// Before `exec` changes shell fd `fd`: keep a copy of it.
    fn save_fd(&mut self, fd: i32) {
        self.undo_later(|| Undo::Fd(fd, unsafe { fcntl(fd, F_DUPFD_CLOEXEC, 10) }), |u| matches!(u, Undo::Fd(n, _) if *n == fd));
    }

    /// Before the disposition of `sig` changes.
    fn save_signal(&mut self, sig: i32) {
        self.undo_later(|| Undo::Signal(sig), |u| matches!(u, Undo::Signal(n) if *n == sig));
    }

    /// Put back what an in-process subshell changed, newest first.
    fn undo(&mut self, list: Vec<Undo>) {
        for change in list.into_iter().rev() {
            unsafe {
                match change {
                    Undo::Fd(fd, copy) if copy >= 0 => {
                        dup2(copy, fd);
                        close(copy);
                    }
                    Undo::Fd(fd, _) => {
                        close(fd);
                    }
                    Undo::Limit(res, old) => {
                        setrlimit(res, &old);
                    }
                    Undo::Signal(sig) => self.apply_disposition(sig),
                }
            }
        }
    }

    /// Set the disposition of `sig` from this shell's traps and modes.
    fn apply_disposition(&self, sig: i32) {
        let name = SIGNALS.iter().find(|s| s.1 == sig).map_or("", |s| s.0);
        let handler = match self.traps.get(name) {
            Some(Some(a)) if a.is_empty() => SIG_IGN,
            Some(Some(_)) => on_trapped_signal as *const () as usize,
            _ => self.default_handler(sig),
        };
        let interrupts = handler == on_sigint as *const () as usize || handler == on_trapped_signal as *const () as usize;
        unsafe {
            signal(sig, handler);
            siginterrupt(sig, interrupts as i32);
        }
    }

    fn external_command(
        &self,
        words: &[String],
        assignments: &[(String, String)],
        io: &Io,
        default_path: bool,
    ) -> Result<Command, String> {
        // `command -p`: resolve explicitly against the fixed POSIX PATH so a
        // broken or hostile PATH in the parent cannot affect lookup.
        // PATH lookup is done here so directories and non-executables on
        // PATH are skipped; argv[0] stays the name as typed.
        let program = if words[0].contains('/') {
            words[0].clone()
        } else {
            // `PATH=dir cmd` searches dir, as in dash and bash.
            let path = match assignments.iter().rfind(|(k, _)| k == "PATH") {
                _ if default_path => DEFAULT_COMMAND_PATH.to_string(),
                Some((_, p)) => p.clone(),
                None => self.var("PATH").unwrap_or_default(),
            };
            find_on_path(&words[0], &path).ok_or_else(|| "not found".to_string())?
        };
        let mut cmd = Command::new(&*os(&program));
        cmd.arg0(&*os(&words[0]));
        // Children see exactly the exported variables.
        cmd.env_clear();
        if default_path {
            cmd.env("PATH", DEFAULT_COMMAND_PATH);
        }
        cmd.args(words[1..].iter().map(|w| os(w)));
        for (k, v) in self.env_vars() {
            if default_path && k == "PATH" {
                continue;
            }
            cmd.env(&*os(&k), &*os(&v));
        }
        for (k, v) in assignments {
            cmd.env(&*os(&k), &*os(&v));
        }
        match &io.stdin {
            InputStream::Inherit => cmd.stdin(Stdio::inherit()),
            InputStream::File(f) => cmd.stdin(Stdio::from(f.try_clone().map_err(|e| e.to_string())?)),
            InputStream::Pipe(s) => cmd.stdin(stream_stdio(s)),
            InputStream::Bytes(data) => cmd.stdin(Stdio::from(bytes_file(data)?)),
        };
        cmd.stdout(out_stdio(&io.stdout));
        cmd.stderr(out_stdio(&io.stderr));
        // Install fds above 2 in the child. The source fds are close-on-exec
        // and stay open in `io` until the command is spawned.
        let extra: Vec<(i32, i32)> = io
            .extra
            .iter()
            .map(|(n, f)| (*n as i32, f.as_ref().map_or(-1, |f| f.as_raw_fd())))
            .collect();
        // Job control: join the job's process group (and take the terminal)
        // before exec, and reset ignored signals, which survive exec.
        let pg = self.spawn_pg();
        let sigs = self.child_signals(pg);
        if !sigs.is_empty() || matches!(pg, Pg::Job(..)) {
            let tty = self.tty_fd;
            unsafe {
                cmd.pre_exec(move || {
                    if let Pg::Job(pgid, term) = pg {
                        setpgid(0, pgid);
                        if term && tty >= 0 {
                            tcsetpgrp(tty, getpgrp());
                        }
                    }
                    for &(sig, handler) in &sigs {
                        signal(sig, handler);
                    }
                    Ok(())
                });
            }
        }
        if !extra.is_empty() {
            // Only async-signal-safe calls run between fork and exec.
            unsafe {
                cmd.pre_exec(move || {
                    for &(n, src) in &extra {
                        let rc = if src < 0 {
                            close(n)
                        } else if src == n {
                            fcntl(n, F_SETFD, 0)
                        } else {
                            dup2(src, n)
                        };
                        if rc < 0 && src >= 0 {
                            return Err(io::Error::last_os_error());
                        }
                    }
                    Ok(())
                });
            }
        }
        Ok(cmd)
    }

    fn env_vars(&self) -> Vec<(String, String)> {
        self.exported.iter().filter_map(|k| self.var(k).map(|v| (k.clone(), v))).collect()
    }

    pub fn var(&self, name: &str) -> Option<String> {
        for frame in self.locals.iter().rev() {
            if let Some(l) = frame.get(name) {
                return l.value.clone();
            }
        }
        // `$LINENO` is computed unless the script assigned it.
        self.globals.get(name).cloned().or_else(|| (name == "LINENO").then(|| self.lineno.to_string()))
    }

    /// Assign with dynamic scope: the innermost function frame that declared
    /// `name` with `local`, otherwise the global. Readonly names are left
    /// alone and reported through `pending_error`.
    pub fn set_var(&mut self, name: &str, value: impl Into<String>) {
        if self.readonly.contains(name) {
            self.pending_error = Some(format!("{}: is read only", name));
            return;
        }
        if self.opts.allexport {
            self.exported.insert(name.to_string());
        }
        match self.locals.iter_mut().rev().find_map(|f| f.get_mut(name)) {
            Some(l) => l.value = Some(value.into()),
            None => {
                self.globals.insert(name.to_string(), value.into());
            }
        }
    }

    /// `local name`: a binding in the current function frame, starting from
    /// the visible value and attributes (as dash does; unset stays unset).
    /// Outside a function it is the global.
    fn make_local(&mut self, name: &str) {
        if self.locals.last().map_or(true, |f| f.contains_key(name)) {
            return;
        }
        let local = Local {
            value: self.var(name),
            exported: self.exported.contains(name),
            readonly: self.readonly.contains(name),
        };
        self.locals.last_mut().unwrap().insert(name.to_string(), local);
    }

    /// Leave a function frame: outer variables get their attributes back.
    fn pop_locals(&mut self) {
        for (k, l) in self.locals.pop().unwrap_or_default() {
            for (set, on) in [(&mut self.exported, l.exported), (&mut self.readonly, l.readonly)] {
                if on {
                    set.insert(k.clone());
                } else {
                    set.remove(&k);
                }
            }
        }
    }

    fn make_local_array(&mut self, name: &str, assoc: bool) {
        if assoc {
            if let Some(frame) = self.local_assocs.last_mut() {
                frame.entry(name.to_string()).or_default();
            }
        } else if let Some(frame) = self.local_arrays.last_mut() {
            frame.entry(name.to_string()).or_default();
        }
    }

    /// `name` is a zrsh array or associative array.
    pub(crate) fn is_array(&self, name: &str) -> bool {
        self.local_arrays.iter().any(|f| f.contains_key(name))
            || self.arrays.contains_key(name)
            || self.local_assocs.iter().any(|f| f.contains_key(name))
            || self.assocs.contains_key(name)
    }

    fn array_values(&self, name: &str) -> Option<Vec<String>> {
        for frame in self.local_arrays.iter().rev() {
            if let Some(v) = frame.get(name) {
                return Some(v.clone());
            }
        }
        self.arrays.get(name).cloned()
    }

    fn set_array(&mut self, name: &str, values: Vec<String>) {
        match self.local_arrays.iter_mut().rev().find(|f| f.contains_key(name)) {
            Some(frame) => frame.insert(name.to_string(), values),
            None => self.arrays.insert(name.to_string(), values),
        };
    }

    fn assoc_entries(&self, name: &str) -> Option<Vec<(String, String)>> {
        for frame in self.local_assocs.iter().rev() {
            if let Some(v) = frame.get(name) {
                return Some(v.clone());
            }
        }
        self.assocs.get(name).cloned()
    }

    fn set_assoc(&mut self, name: &str, entries: Vec<(String, String)>) {
        match self.local_assocs.iter_mut().rev().find(|f| f.contains_key(name)) {
            Some(frame) => frame.insert(name.to_string(), entries),
            None => self.assocs.insert(name.to_string(), entries),
        };
    }

    fn assoc_set(&mut self, name: &str, key: &str, value: &str) {
        let mut entries = self.assoc_entries(name).unwrap_or_default();
        if let Some(pair) = entries.iter_mut().find(|(k, _)| k == key) {
            pair.1 = value.to_string();
        } else {
            entries.push((key.to_string(), value.to_string()));
        }
        self.set_assoc(name, entries);
    }

    // ---------- expansion ----------

    fn expand_word(&mut self, word: &Word, io: &Io) -> Result<Vec<String>, String> {
        self.expand_text(&word.raw, word.quoted, false, io)
    }

    /// Unquoted here-doc bodies expand `$`, `` ` `` and `\` like double quotes,
    /// except that `"` is an ordinary character (`\"` stays `\"`).
    fn expand_here_doc(&mut self, body: &str, io: &Io) -> Result<String, String> {
        let mut quoted = String::with_capacity(body.len() + 2);
        quoted.push('"');
        let mut chars = body.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\\' if chars.peek() == Some(&'"') => {
                    chars.next();
                    quoted.push_str("\\\\\\\"");
                }
                '"' => quoted.push_str("\\\""),
                _ => quoted.push(c),
            }
        }
        quoted.push('"');
        Ok(self.expand_text(&quoted, QuoteKind::Double, true, io)?.join(""))
    }

    /// An assignment value: no splitting or globbing, and tilde prefixes
    /// also after unquoted `:` (`PATH=~/bin:~x/bin`).
    fn expand_assignment(&mut self, value: &str, quoted: QuoteKind, io: &Io) -> Result<String, String> {
        self.tilde_colon = true;
        let fields = self.expand_text(value, quoted, true, io);
        self.tilde_colon = false;
        Ok(fields?.join(""))
    }

    /// `~` or `~login` at `chars[i]`, ending at `/` (or `:` in an
    /// assignment): the home directory and the index after the prefix.
    fn tilde_prefix(&self, chars: &[char], i: usize) -> Option<(String, usize)> {
        let end = chars[i..]
            .iter()
            .position(|&c| c == '/' || (self.tilde_colon && c == ':'))
            .map_or(chars.len(), |p| i + p);
        let user: String = chars[i + 1..end].iter().collect();
        let home = if user.is_empty() { self.var("HOME") } else { home_of(&user) }?;
        Some((home, end))
    }

    fn expand_scalar_word(&mut self, word: &Word, io: &Io) -> Result<String, String> {
        let fields = self.expand_text(&word.raw, word.quoted, true, io)?;
        Ok(fields.join(" "))
    }

    /// Returns fields. Array expansions produce one field per element,
    /// including empty elements; literals and scalar expansions follow the
    /// usual IFS split and glob rules.
    fn expand_text(
        &mut self,
        raw: &str,
        quoted: QuoteKind,
        scalar: bool,
        io: &Io,
    ) -> Result<Vec<String>, String> {
        self.profile.expansions += 1;
        // Fast path: a plain word (no quotes, expansions, escapes or glob
        // syntax) is itself.
        if quoted == QuoteKind::Unquoted
            && !raw.contains(['$', '`', '\'', '"', '\\', '~', '*', '?', '[', '('])
        {
            return Ok(vec![raw.to_string()]);
        }
        // Fast path: a word that is just `$((expr))` with nothing inside to
        // expand, e.g. `$((i + 1))`.
        if quoted == QuoteKind::Unquoted {
            if let Some(expr) = raw.strip_prefix("$((").and_then(|r| r.strip_suffix("))")) {
                if !expr.contains(['$', '`', '\'', '"', '\\', '(', ')']) {
                    return Ok(vec![eval_arith(expr, self)?.to_string()]);
                }
            }
        }
        // Fast path: `$name` or `"$name"` alone, the common loop word. Values
        // that would split or glob take the general path below.
        let (inner, dq) = match quoted {
            QuoteKind::Double => (raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')).unwrap_or(""), true),
            QuoteKind::Unquoted => (raw, false),
            _ => ("", false),
        };
        if let Some(name) = inner.strip_prefix('$').filter(|n| valid_name(n)) {
            if self.array_values(name).is_none() && self.assoc_entries(name).is_none() {
                match self.var(name) {
                    Some(v) if dq || scalar => return Ok(vec![v]),
                    Some(v) if v.is_empty() => return Ok(Vec::new()),
                    Some(v) if !v.contains(|c: char| c.is_whitespace() || "*?[".contains(c)) && self.ifs_is_default() => {
                        return Ok(vec![v]);
                    }
                    None if !self.opts.nounset => return Ok(if dq || scalar { vec![String::new()] } else { Vec::new() }),
                    _ => {}
                }
            }
        }
        if let Some((pattern, mods)) = glob_modifier_parts(raw, quoted) {
            return glob_modified(pattern, mods);
        }
        let pieces = self.expand_pieces(raw, scalar, io)?;
        self.finish_fields(pieces, quoted, scalar)
    }

    /// A `case` pattern: expansions stay pattern syntax, quoted parts match
    /// literally (escaped with `\`).
    fn expand_pattern(&mut self, word: &Word, io: &Io) -> Result<String, String> {
        let pieces = self.expand_pieces(&word.raw, true, io)?;
        Ok(pieces
            .iter()
            .map(|p| {
                if p.glob {
                    return p.text.clone();
                }
                p.text.chars().fold(String::new(), |mut s, c| {
                    if pattern_special(c) {
                        s.push('\\');
                    }
                    s.push(c);
                    s
                })
            })
            .collect())
    }

    /// Expand a word into pieces that remember whether each part was quoted.
    fn expand_pieces(&mut self, raw: &str, scalar: bool, io: &Io) -> Result<Vec<Piece>, String> {
        let chars: Vec<char> = raw.chars().collect();
        let mut pieces: Vec<Piece> = Vec::new();
        let mut i = 0;
        if chars.first() == Some(&'~') {
            if let Some((home, end)) = self.tilde_prefix(&chars, 0) {
                pieces.push(Piece::quoted(home));
                i = end;
            }
        }
        let mut quote: Option<char> = None;
        let mut quote_start_len = 0;
        let mut literal = String::new();
        while i < chars.len() {
            let c = chars[i];
            match quote {
                Some('\'') => {
                    if c == '\'' {
                        // An empty quoted segment still contributes one field,
                        // but must not add a second piece next to `${a[@]}`.
                        if pieces.len() == quote_start_len {
                            pieces.push(Piece::quoted(std::mem::take(&mut literal)));
                        }
                        quote = None;
                    } else {
                        literal.push(c);
                    }
                    i += 1;
                }
                Some('"') => {
                    if c == '"' {
                        if pieces.len() == quote_start_len {
                            pieces.push(Piece::quoted(std::mem::take(&mut literal)));
                        }
                        quote = None;
                        i += 1;
                    } else if c == '\\'
                        && matches!(chars.get(i + 1), Some('$' | '`' | '"' | '\\' | '\n'))
                    {
                        if chars[i + 1] != '\n' {
                            literal.push(chars[i + 1]);
                        }
                        i += 2;
                    } else if c == '$' {
                        if !literal.is_empty() {
                            pieces.push(Piece::quoted(std::mem::take(&mut literal)));
                        }
                        let (exp, next) = self.expand_dollar(&chars, i + 1, true, io)?;
                        self.push_expansion(&mut pieces, exp, true, scalar)?;
                        i = next;
                    } else if c == '`' {
                        if !literal.is_empty() {
                            pieces.push(Piece::quoted(std::mem::take(&mut literal)));
                        }
                        let end = crate::parser::subst_end(&chars, i, true).map_or(chars.len(), |e| e - 1);
                        let src = backquote_source(&chars[i + 1..end], true);
                        pieces.push(Piece::quoted(self.command_substitution(&src, io)?));
                        i = end + 1;
                    } else {
                        literal.push(c);
                        i += 1;
                    }
                }
                _ => match c {
                    '\'' | '"' => {
                        if !literal.is_empty() {
                            pieces.push(Piece::literal(std::mem::take(&mut literal)));
                        }
                        quote = Some(c);
                        quote_start_len = pieces.len();
                        i += 1;
                    }
                    // A line continuation kept inside `${x-a \<newline>b}`.
                    '\\' if chars.get(i + 1) == Some(&'\n') => i += 2,
                    '\\' if i + 1 < chars.len() => {
                        // An escaped character is quoted: `\*` must not glob.
                        if !literal.is_empty() {
                            pieces.push(Piece::literal(std::mem::take(&mut literal)));
                        }
                        pieces.push(Piece::quoted(chars[i + 1].to_string()));
                        i += 2;
                    }
                    '$' if chars.get(i + 1) == Some(&'\'') => {
                        if !literal.is_empty() {
                            pieces.push(Piece::literal(std::mem::take(&mut literal)));
                        }
                        let (text, next) = dollar_single_quote(&chars, i + 2);
                        pieces.push(Piece::quoted(text));
                        i = next;
                    }
                    '$' => {
                        if !literal.is_empty() {
                            pieces.push(Piece::literal(std::mem::take(&mut literal)));
                        }
                        let (exp, next) = self.expand_dollar(&chars, i + 1, false, io)?;
                        self.push_expansion(&mut pieces, exp, false, scalar)?;
                        i = next;
                    }
                    ':' if self.tilde_colon && chars.get(i + 1) == Some(&'~') => {
                        literal.push(':');
                        i += 1;
                        if let Some((home, end)) = self.tilde_prefix(&chars, i) {
                            pieces.push(Piece::literal(std::mem::take(&mut literal)));
                            pieces.push(Piece::quoted(home));
                            i = end;
                        }
                    }
                    '`' => {
                        if !literal.is_empty() {
                            pieces.push(Piece::literal(std::mem::take(&mut literal)));
                        }
                        let end = crate::parser::subst_end(&chars, i, false).map_or(chars.len(), |e| e - 1);
                        let src = backquote_source(&chars[i + 1..end], false);
                        pieces.push(Piece::expansion(self.command_substitution(&src, io)?));
                        i = end + 1;
                    }
                    _ => {
                        literal.push(c);
                        i += 1;
                    }
                },
            }
        }
        if !literal.is_empty() {
            pieces.push(if quote == Some('\'') || quote == Some('"') {
                Piece::quoted(literal)
            } else {
                Piece::literal(literal)
            });
        }
        Ok(pieces)
    }

    fn finish_fields(&self, pieces: Vec<Piece>, quoted: QuoteKind, scalar: bool) -> Result<Vec<String>, String> {
        if pieces.len() > 1 && pieces.iter().any(|p| p.array.is_some()) {
            return Err("array expansion must occupy a whole word (use ${a[*]} to join)".into());
        }
        // Scalar contexts (assignments, redirect targets, here-docs, `${x:-w}`)
        // get neither field splitting nor pathname expansion.
        if scalar {
            return Ok(vec![normalize(pieces_text(&pieces))]);
        }
        let ifs = if scalar { String::new() } else { self.var("IFS").unwrap_or_else(|| " \t\n".into()) };
        let fields = split_fields(&pieces, &ifs);
        if scalar || self.opts.noglob || quoted == QuoteKind::Single {
            return Ok(fields.into_iter().map(|f| normalize(f.text)).collect());
        }
        let mut out = Vec::new();
        for f in fields {
            // No match leaves the word as it was.
            let matches = if f.glob && contains_glob(&f.pattern) { glob_expand(&normalize(f.pattern)) } else { Vec::new() };
            if matches.is_empty() {
                out.push(normalize(f.text));
            } else {
                out.extend(matches);
            }
        }
        Ok(out)
    }

    fn push_expansion(
        &self,
        pieces: &mut Vec<Piece>,
        exp: Expansion,
        quoted: bool,
        scalar: bool,
    ) -> Result<(), String> {
        match exp {
            Expansion::Scalar(text) => {
                pieces.push(if quoted { Piece::quoted(text) } else { Piece::expansion(text) });
            }
            Expansion::Multi(values) => {
                if scalar {
                    return Err("array expansion in scalar context (use ${a[*]})".into());
                }
                let _ = quoted; // array elements are never split or globbed
                pieces.push(Piece::array(values));
            }
            // Scalar contexts join `$@` with spaces and `$*` with IFS[0]; so does
            // `"$*"`. Otherwise the elements stay separate fields.
            Expansion::Positional { values, star } if scalar || (quoted && star) => {
                let sep = if star { self.ifs_join_sep() } else { " ".to_string() };
                let text = values.join(&sep);
                pieces.push(if quoted { Piece::quoted(text) } else { Piece::expansion(text) });
            }
            Expansion::Pieces(parts) if scalar => pieces.push(Piece::quoted(pieces_text(&parts))),
            Expansion::Pieces(parts) => pieces.extend(parts),
            Expansion::Positional { values, .. } => pieces.push(Piece {
                text: String::new(),
                split: false,
                glob: false,
                array: None,
                positional: Some((values, quoted)),
            }),
        }
        Ok(())
    }

    fn expand_dollar(&mut self, chars: &[char], start: usize, in_dq: bool, io: &Io) -> Result<(Expansion, usize), String> {
        if start >= chars.len() {
            return Ok((Expansion::Scalar("$".into()), start));
        }
        match chars[start] {
            '{' | '(' => {
                // `start - 1` is the `$`; the scan skips quotes and nesting.
                let end = crate::parser::subst_end(chars, start - 1, in_dq)
                    .ok_or_else(|| format!("unmatched '{}'", chars[start]))?;
                if chars[start] == '{' {
                    let inner: String = chars[start + 1..end - 1].iter().collect();
                    return Ok((self.expand_braced(&inner, in_dq, io)?, end));
                }
                if chars.get(start + 1) == Some(&'(') && end >= start + 4 && chars[end - 2] == ')' {
                    // `$((expr))`: parameters and substitutions inside are
                    // expanded first.
                    let expr: String = chars[start + 2..end - 2].iter().collect();
                    let expanded: String = if expr.contains(['$', '`', '\'', '"', '\\']) {
                        self.expand_pieces(&expr, true, io)?.into_iter().map(|p| p.text).collect()
                    } else {
                        expr // nothing to expand: `$((i + 1))`
                    };
                    return Ok((Expansion::Scalar(eval_arith(&expanded, self)?.to_string()), end));
                }
                let src: String = chars[start + 1..end - 1].iter().collect();
                Ok((Expansion::Scalar(self.command_substitution(&src, io)?), end))
            }
            c if c.is_ascii_digit() || "@*#?$!-".contains(c) => {
                Ok((self.expand_parameter(&c.to_string())?, start + 1))
            }
            c if is_name_start(c) => {
                let mut end = start + 1;
                while end < chars.len() && is_name_char(chars[end]) {
                    end += 1;
                }
                let name: String = chars[start..end].iter().collect();
                Ok((self.expand_parameter(&name)?, end))
            }
            _ => Ok((Expansion::Scalar("$".into()), start)),
        }
    }

    /// IFS unset or `<space><tab><newline>`, checked without cloning it.
    fn ifs_is_default(&self) -> bool {
        match self.locals.iter().rev().find_map(|f| f.get("IFS")) {
            Some(l) => l.value.as_deref(),
            None => self.globals.get("IFS").map(String::as_str),
        }
        .map_or(true, |i| i == " \t\n")
    }

    /// Separator for `"$*"` and `"${a[*]}"`: a space when IFS is unset, else
    /// its first character (nothing when IFS is empty).
    fn ifs_join_sep(&self) -> String {
        match self.var("IFS") {
            None => " ".into(),
            Some(ifs) => ifs.chars().next().map(String::from).unwrap_or_default(),
        }
    }

    fn resolve_key(&self, s: &str) -> String {
        if let Some(rest) = s.strip_prefix('$') {
            self.var(rest.trim_start_matches('{').trim_end_matches('}')).unwrap_or_default()
        } else {
            s.to_string()
        }
    }

    fn indexed_expansion(&self, name: &str, spec: &str) -> Result<Expansion, String> {
        if let Some(vals) = self.array_values(name) {
            if spec == "@" {
                return Ok(Expansion::Multi(vals));
            }
            if spec == "*" {
                return Ok(Expansion::Scalar(vals.join(&self.ifs_join_sep())));
            }
            let parse = |s: &str| -> Result<usize, String> {
                let s = self.resolve_key(s);
                s.parse::<usize>().map_err(|_| format!("bad array index '{}'", s))
            };
            if let Some((a, b)) = spec.split_once("..") {
                let lo = parse(a)?;
                let hi = parse(b)?;
                let out = if lo == 0 || lo > hi {
                    Vec::new()
                } else {
                    vals.get(lo - 1..hi.min(vals.len() + 1)).unwrap_or_default().to_vec()
                };
                return Ok(Expansion::Multi(out));
            }
            let idx = parse(spec)?;
            if idx == 0 {
                return Ok(Expansion::Scalar(String::new()));
            }
            match vals.get(idx - 1) {
                Some(v) => Ok(Expansion::Scalar(v.clone())),
                None if self.opts.nounset => Err(format!("{}[{}]: unbound array index", name, idx)),
                None => Ok(Expansion::Scalar(String::new())),
            }
        } else if let Some(entries) = self.assoc_entries(name) {
            let key = self.resolve_key(spec);
            if key == "keys" {
                return Ok(Expansion::Multi(entries.into_iter().map(|(k, _)| k).collect()));
            }
            if key == "values" {
                return Ok(Expansion::Multi(entries.into_iter().map(|(_, v)| v).collect()));
            }
            match entries.iter().find(|(k, _)| *k == key) {
                Some((_, v)) => Ok(Expansion::Scalar(v.clone())),
                None if self.opts.nounset => Err(format!("{}[{}]: unbound key", name, key)),
                None => Ok(Expansion::Scalar(String::new())),
            }
        } else if self.opts.nounset {
            Err(format!("{}: unbound array", name))
        } else if spec == "@" || spec.contains("..") {
            Ok(Expansion::Multi(Vec::new()))
        } else {
            // `${nope[*]}` and `${nope[1]}` are empty strings, usable inside a word.
            Ok(Expansion::Scalar(String::new()))
        }
    }

    /// `${...}`: POSIX operators (`-`, `=`, `?`, `+`, each with optional `:`,
    /// and `%`, `%%`, `#`, `##`). Plain names, `${#x}` and zrsh's array forms
    /// (`${a[1]}`, `${m.keys}`) go to `expand_parameter`.
    fn expand_braced(&mut self, inner: &str, in_dq: bool, io: &Io) -> Result<Expansion, String> {
        let chars: Vec<char> = inner.chars().collect();
        let bad = || format!("bad substitution: ${{{}}}", inner);
        let name_end = match chars.first() {
            // `${#name}` is a length; otherwise `#` is `$#` before an
            // operator: `${##}` is the length of `$#`, `${##2}` trims it.
            Some('#') if chars.len() > 1 => {
                let p = &inner[1..];
                let name_len = p.find(|c: char| !is_name_char(c)).unwrap_or(p.len());
                let parameter = match p.chars().next() {
                    Some(c) if is_name_start(c) => name_len == p.len() || p[name_len..].starts_with('['),
                    Some(c) if c.is_ascii_digit() => name_len == p.len() && p.chars().all(|c| c.is_ascii_digit()),
                    Some(c) => p.len() == 1 && "@*#?$!-".contains(c),
                    None => false,
                };
                if parameter {
                    return self.expand_parameter(inner);
                }
                1
            }
            Some(&c) if is_name_start(c) => {
                let mut e = 1;
                while e < chars.len() && is_name_char(chars[e]) {
                    e += 1;
                }
                if e < chars.len() && (chars[e] == '[' || chars[e] == '.') {
                    return self.expand_parameter(inner);
                }
                e
            }
            Some(c) if c.is_ascii_digit() => chars.iter().take_while(|c| c.is_ascii_digit()).count(),
            Some(&c) if "@*#?$!-".contains(c) => 1,
            _ => return Err(bad()),
        };
        if name_end == chars.len() {
            return self.expand_parameter(inner);
        }
        let name: String = chars[..name_end].iter().collect();
        let rest: String = chars[name_end..].iter().collect();
        let (op, word) = ["%%", "##", ":-", ":=", ":?", ":+", "%", "#", "-", "=", "?", "+"]
            .iter()
            .find_map(|op| rest.strip_prefix(op).map(|w| (*op, w)))
            .ok_or_else(bad)?;
        // Unquoted, `$*` is fields like `$@` (as in bash); "$*" is one string.
        let value = self.param_value(if name == "*" && !in_dq { "@" } else { &name });
        let use_word = match &value {
            None => true,
            Some(v) => op.starts_with(':') && v.is_empty(),
        };
        // The word keeps its quoting: outside double quotes its quoted parts
        // are not split; inside them a single quote is an ordinary character.
        let word_pieces = |shell: &mut Self| -> Result<Vec<Piece>, String> {
            let w = if in_dq { escape_single_quotes(word) } else { word.to_string() };
            shell.expand_pieces(&w, false, io)
        };
        let expand_word = |shell: &mut Self| -> Result<String, String> { Ok(pieces_text(&word_pieces(shell)?)) };
        // `${@-w}` / `${*:=w}` that keep the value expand like `$@` / `$*`
        // (fields, IFS joining), not as one space-joined string.
        if matches!(name.as_str(), "@" | "*") && !use_word && matches!(op.trim_start_matches(':'), "-" | "=" | "?") {
            return self.expand_parameter(&name);
        }
        let result = match op.trim_start_matches(':') {
            "-" | "+" if use_word == (op.trim_start_matches(':') == "-") => {
                let mut pieces = word_pieces(self)?;
                if !in_dq {
                    // Unquoted literal text in the word splits too (`${u:-"a b" c}`).
                    for p in pieces.iter_mut().filter(|p| p.glob && p.array.is_none() && p.positional.is_none()) {
                        p.split = true;
                    }
                }
                return Ok(if in_dq { Expansion::Scalar(pieces_text(&pieces)) } else { Expansion::Pieces(pieces) });
            }
            "=" if use_word => {
                if !valid_name(&name) {
                    return Err(format!("${{{}}}: cannot assign in this way", inner));
                }
                let w = expand_word(self)?;
                self.set_var(&name, w.clone());
                w
            }
            "?" if use_word => {
                let w = expand_word(self)?;
                return Err(if w.is_empty() { format!("{}: parameter null or not set", name) } else { format!("{}: {}", name, w) });
            }
            "+" => String::new(),
            "-" | "=" | "?" => value.unwrap_or_default(),
            trim => {
                if value.is_none() && self.opts.nounset {
                    return Err(format!("{}: unbound variable", name));
                }
                // Quoted parts of the pattern match literally.
                let pattern = self.expand_pattern(&Word { raw: word.to_string(), quoted: QuoteKind::Mixed }, io)?;
                trim_pattern(&value.unwrap_or_default(), &pattern, trim)
            }
        };
        Ok(Expansion::Scalar(result))
    }

    /// Value of a parameter for `${...}` operators; `None` when unset.
    fn param_value(&self, name: &str) -> Option<String> {
        match name {
            "@" => (!self.positional.is_empty()).then(|| self.positional.join(" ")),
            // As "$*" joins them: with IFS empty, `set -- "" ""` makes "$*"
            // null for `"${*:-w}"` (as in dash and bash).
            "*" => (!self.positional.is_empty()).then(|| self.positional.join(&self.ifs_join_sep())),
            "#" => Some(self.positional.len().to_string()),
            "?" => Some(self.status.to_string()),
            "$" => Some(self.pid.to_string()),
            "!" => self.last_bg_pid.map(|p| p.to_string()),
            "-" => Some(self.option_letters()),
            n if n.chars().all(|c| c.is_ascii_digit()) => match n.parse::<usize>().unwrap_or(0) {
                0 => Some(self.script.clone()),
                i => self.positional.get(i - 1).cloned(),
            },
            n => self.var(n).or_else(|| self.array_values(n).map(|v| v.join(" "))),
        }
    }

    fn expand_parameter(&self, name: &str) -> Result<Expansion, String> {
        if let Some(base) = name.strip_suffix(".keys") {
            if let Some(entries) = self.assoc_entries(base) {
                return Ok(Expansion::Multi(entries.into_iter().map(|(k, _)| k).collect()));
            }
        }
        if let Some(base) = name.strip_suffix(".values") {
            if let Some(entries) = self.assoc_entries(base) {
                return Ok(Expansion::Multi(entries.into_iter().map(|(_, v)| v).collect()));
            }
        }
        if let Some(rest) = name.strip_prefix('#') {
            if rest.is_empty() {
                return Ok(Expansion::Scalar(self.positional.len().to_string()));
            }
            if let Some((base, spec)) = rest.split_once('[') {
                let spec = spec.trim_end_matches(']');
                let exp = self.indexed_expansion(base, spec)?;
                let len = match exp {
                    Expansion::Scalar(s) => s.chars().count(),
                    Expansion::Multi(v) | Expansion::Positional { values: v, .. } => v.len(),
                    Expansion::Pieces(p) => pieces_text(&p).chars().count(),
                };
                return Ok(Expansion::Scalar(len.to_string()));
            }
            if let Some(vals) = self.array_values(rest) {
                return Ok(Expansion::Scalar(vals.len().to_string()));
            }
            if let Some(entries) = self.assoc_entries(rest) {
                return Ok(Expansion::Scalar(entries.len().to_string()));
            }
            // `${#@}` / `${#*}` are unspecified in POSIX; like zsh, the count.
            if matches!(rest, "@" | "*") {
                return Ok(Expansion::Scalar(self.positional.len().to_string()));
            }
            let value = self.param_value(rest);
            if value.is_none() && self.opts.nounset {
                return Err(format!("{}: unbound variable", rest));
            }
            return Ok(Expansion::Scalar(value.unwrap_or_default().chars().count().to_string()));
        }
        if let Some((base, spec)) = name.split_once('[') {
            let spec = spec.trim_end_matches(']');
            return self.indexed_expansion(base, spec);
        }
        let exp = match name {
            "?" => Expansion::Scalar(self.status.to_string()),
            "#" => Expansion::Scalar(self.positional.len().to_string()),
            "$" => Expansion::Scalar(self.pid.to_string()),
            "-" => Expansion::Scalar(self.option_letters()),
            "@" => Expansion::Positional { values: self.positional.clone(), star: false },
            "*" => Expansion::Positional { values: self.positional.clone(), star: true },
            // `$!` and positional parameters can be unset; `set -u` reports them.
            n if n == "!" || n.chars().all(|c| c.is_ascii_digit()) => match self.param_value(n) {
                Some(v) => Expansion::Scalar(v),
                None if self.opts.nounset => return Err(format!("{}: unbound variable", n)),
                None => Expansion::Scalar(String::new()),
            },
            n => {
                if let Some(vals) = self.array_values(n) {
                    Expansion::Multi(vals)
                } else if let Some(entries) = self.assoc_entries(n) {
                    Expansion::Multi(entries.into_iter().map(|(k, _)| k).collect())
                } else {
                    let v = self.var(n);
                    if self.opts.nounset && v.is_none() {
                        return Err(format!("{}: unbound variable", n));
                    }
                    Expansion::Scalar(v.unwrap_or_default())
                }
            }
        };
        Ok(exp)
    }

    /// `$(src)` / `` `src` ``: the captured output without trailing newlines.
    /// The whole substitution is parsed first with the current aliases, as
    /// dash parses it with the command around it: a syntax error inside
    /// runs none of it and fails the expansion with status 2.
    fn command_substitution(&mut self, src: &str, io: &Io) -> Result<String, String> {
        let (tokens, lines) = crate::parser::token_lines(src, self.lineno.max(1));
        if let Some(crate::parser::Tok::Error(msg)) = tokens.iter().find(|t| matches!(t, crate::parser::Tok::Error(_))) {
            return Err(format!("parse error: {}", msg));
        }
        let mut parser = crate::parser::Parser::new(tokens, lines);
        parser.set_aliases(&self.aliases);
        let mut stmts = Vec::new();
        loop {
            match parser.parse_next_line() {
                Ok(None) => break,
                Ok(Some(mut line)) => stmts.append(&mut line),
                Err(e) => return Err(format!("parse error: {}", e.message)),
            }
        }
        let buf: Capture = Rc::new(RefCell::new(Vec::new()));
        // The substitution inherits the current stdin, stderr and fds; only
        // stdout is captured.
        let io = Io {
            stdin: io.stdin.clone(),
            stdout: OutputStream::Capture(buf.clone()),
            stderr: io.stderr.clone(),
            extra: io.extra.clone(),
        };
        let ctx = ExecCtx { suppress_errexit: true, in_function: false };
        let flow = self.run_subshell(&io, &ctx, |sub, c| {
            sub.tilde_colon = false;
            // `$()` runs no command: status 0, like an empty script.
            if stmts.is_empty() {
                sub.status = 0;
            }
            sub.exec_list(&stmts, &io, c)
        });
        // An assignment-only command reports the last substitution's status.
        self.last_subst_status = Some(flow.status);
        // Spec §7/§8: inside a `{ }` body a failed substitution is a failure
        // even when the command around it succeeds.
        if self.strict && flow.status != 0 && self.subst_failure.is_none() {
            self.subst_failure = Some((src.trim().to_string(), flow.status));
        }
        let mut out = decode_vec(std::mem::take(&mut *buf.borrow_mut()));
        while out.ends_with('\n') {
            out.pop();
        }
        Ok(out)
    }

    // ---------- builtins ----------

    /// Run builtin `name`. A failed write to its standard output makes a
    /// successful status 1 (`type echo >/dev/full`), as in dash. Each call
    /// sees only its own writes: nested builtins (inside `eval`) restore
    /// the flag.
    fn builtin(&mut self, name: &str, args: &[String], io: &Io) -> Flow {
        let outer = self.write_failed.replace(false);
        let mut flow = self.run_builtin(name, args, io);
        if self.write_failed.get() && flow.status == 0 {
            self.error(&format!("{}: write error", name), io);
            flow.status = 1;
        }
        self.write_failed.set(outer);
        flow
    }

    fn run_builtin(&mut self, name: &str, args: &[String], io: &Io) -> Flow {
        match name {
            ":" | "true" => Flow::normal(0),
            "false" => Flow::normal(1),
            "echo" => {
                let mut newline = true;
                let mut start = 0;
                if args.first().map(|s| s.as_str()) == Some("-n") {
                    newline = false;
                    start = 1;
                }
                let mut out = Vec::new();
                for (i, a) in args[start..].iter().enumerate() {
                    if i > 0 {
                        out.push(b' ');
                    }
                    if !a.contains('\\') {
                        encode_into(a, &mut out);
                    } else if echo_escapes(a, &mut out) {
                        newline = false; // `\c`
                        break;
                    }
                }
                if newline {
                    out.push(b'\n');
                }
                if !self.write_out(io, &out) {
                    self.error("echo: write error", io);
                    return Flow::normal(1);
                }
                Flow::normal(0)
            }
            "printf" => {
                let args = if args.first().is_some_and(|a| a == "--") { &args[1..] } else { args };
                let Some(fmt) = args.first() else {
                    self.error("printf: usage: printf format [argument...]", io);
                    return Flow::normal(2);
                };
                let (out, mut error) = printf_format(fmt, &args[1..]);
                if !self.write_out(io, &out) {
                    error.get_or_insert("write error".into());
                }
                match error {
                    Some(e) => {
                        self.error(&format!("printf: {}", e), io);
                        Flow::normal(1)
                    }
                    None => Flow::normal(0),
                }
            }
            "cd" => self.builtin_cd(args, io),
            "getopts" => self.builtin_getopts(args, io),
            "alias" => self.builtin_alias(args, io),
            "unalias" => self.builtin_unalias(args, io),
            "pwd" => {
                // `-L` / `-P`, the last wins; operands are ignored, as in dash.
                let mut physical = false;
                for a in args.iter().take_while(|a| a.starts_with('-') && a.len() > 1) {
                    if a == "--" {
                        break;
                    }
                    for c in a[1..].chars() {
                        match c {
                            'L' => physical = false,
                            'P' => physical = true,
                            _ => {
                                self.error(&format!("pwd: -{}: invalid option", c), io);
                                return Flow::normal(2);
                            }
                        }
                    }
                }
                let dir = if physical {
                    std::env::current_dir().map(|p| from_os(p.as_os_str())).unwrap_or_default()
                } else {
                    self.logical_pwd()
                };
                let line = format!("{}\n", dir);
                self.write_str(io, &line);
                Flow::normal(0)
            }
            "exit" | "return" => {
                // Statuses wrap modulo 256 (`return -1` is 255).
                let code = match args.first().map(|s| s.trim().parse::<i64>()) {
                    // A bare `exit` ending a trap action exits with the
                    // status from before the trap (POSIX).
                    None if name == "exit" => self.trap_status.unwrap_or(self.status),
                    None => self.status,
                    Some(Ok(n)) => (n & 0xff) as i32,
                    Some(Err(_)) => {
                        self.error(&format!("{}: {}: numeric argument required", name, args[0]), io);
                        return self.fatal(2);
                    }
                };
                let kind = if name == "exit" { FlowKind::Exit } else { FlowKind::Return };
                self.error_exit = false;
                Flow { kind, status: code }
            }
            "break" | "continue" => {
                // The count is checked first, also outside a loop (as dash).
                let levels = match args.first().map(|a| a.parse::<i32>()) {
                    None => 1,
                    Some(Ok(n)) if n >= 1 => n,
                    _ => {
                        self.error(&format!("{}: bad loop count", name), io);
                        return self.fatal(2);
                    }
                };
                if self.loop_depth == 0 {
                    return Flow::normal(0); // outside a loop: no effect
                }
                // POSIX: past the outermost loop, that loop is the one left.
                let levels = levels.min(self.loop_depth as i32);
                let kind = if name == "break" { FlowKind::Break } else { FlowKind::Continue };
                Flow { kind, status: levels }
            }
            "set" => {
                let flow = self.builtin_set(args, io);
                self.sync_monitor();
                flow
            }
            "shift" => {
                let n: usize = args.first().and_then(|s| s.parse().ok()).unwrap_or(1);
                if n > self.positional.len() {
                    // Special builtin error: a script exits.
                    self.error("shift: shift count out of range", io);
                    self.fatal(2)
                } else {
                    self.positional.drain(0..n);
                    Flow::normal(0)
                }
            }
            "export" | "readonly" => {
                // `-p` prints, `-n` (export only, as in bash) un-exports.
                let mut unexport = false;
                let mut i = 0;
                while let Some(a) = args.get(i).filter(|a| a.starts_with('-') && a.len() > 1) {
                    i += 1;
                    match a.as_str() {
                        "--" => break,
                        "-p" => {}
                        "-n" if name == "export" => unexport = true,
                        "-a" | "-A" if name == "readonly" => {} // arrays are typed by their literal
                        _ => {
                            self.error(&format!("{}: {}: invalid option", name, a), io);
                            return self.fatal(2);
                        }
                    }
                }
                let names = &args[i..];
                if names.is_empty() {
                    let set = if name == "export" { &self.exported } else { &self.readonly };
                    let mut keys: Vec<&String> = set.iter().collect();
                    keys.sort();
                    let mut out = String::new();
                    for k in keys {
                        match self.var(k) {
                            Some(v) => out.push_str(&format!("{} {}={}\n", name, k, quote_value(&v))),
                            None => out.push_str(&format!("{} {}\n", name, k)),
                        }
                    }
                    self.write_str(io, &out);
                    return Flow::normal(0);
                }
                for a in names {
                    let (key, value) = a.split_once('=').map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
                    if !valid_name(key) {
                        self.error(&format!("{}: {}: bad variable name", name, key), io);
                        return self.fatal(2); // as dash and unset
                    }
                    if unexport {
                        if value.is_some() {
                            self.error(&format!("export: {}: -n cannot assign", key), io);
                            return Flow::normal(2);
                        }
                        self.exported.remove(key);
                        continue;
                    }
                    if name == "export" && (self.array_values(key).is_some() || self.assoc_entries(key).is_some()) {
                        self.error(&format!("{}: arrays cannot be exported", key), io);
                        return Flow::normal(1);
                    }
                    if let Some(v) = value {
                        self.set_var(key, v);
                    }
                    if name == "export" {
                        self.exported.insert(key.to_string());
                    } else {
                        self.readonly.insert(key.to_string());
                    }
                }
                Flow::normal(0)
            }
            "local" => {
                for a in args {
                    let (k, v) = a.split_once('=').map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
                    if !valid_name(k) {
                        self.error(&format!("local: {}: bad variable name", k), io);
                        return Flow::normal(1);
                    }
                    self.make_local(k);
                    if let Some(v) = v {
                        self.set_var(k, v);
                    }
                }
                Flow::normal(0)
            }
            "unset" => {
                // `-f` functions, `-v` variables (the default); the last wins.
                let mut functions = false;
                let mut i = 0;
                while let Some(a) = args.get(i).filter(|a| a.len() > 1 && a.starts_with('-')) {
                    i += 1;
                    if a == "--" {
                        break;
                    }
                    for c in a[1..].chars() {
                        match c {
                            'f' => functions = true,
                            'v' => functions = false,
                            _ => {
                                self.error(&format!("unset: -{}: invalid option", c), io);
                                return self.fatal(2);
                            }
                        }
                    }
                }
                // Errors are those of a special builtin: a script exits.
                for a in &args[i..] {
                    if functions {
                        self.functions.remove(a);
                        continue;
                    }
                    if !valid_name(a) {
                        self.error(&format!("unset: {}: invalid name", a), io);
                        return self.fatal(2);
                    }
                    if self.readonly.contains(a) {
                        self.error(&format!("unset: {}: is read only", a), io);
                        return self.fatal(1);
                    }
                    // Remove the innermost binding only (dynamic scope): the
                    // outer variable shows again, with its attributes.
                    match self.locals.iter_mut().rev().find_map(|f| f.remove(a)) {
                        Some(l) if l.exported => {
                            self.exported.insert(a.clone());
                        }
                        Some(_) => {
                            self.exported.remove(a);
                        }
                        None => {
                            self.globals.remove(a);
                            self.exported.remove(a);
                        }
                    }
                    if let Some(frame) = self.local_arrays.iter_mut().rev().find(|f| f.contains_key(a)) {
                        frame.remove(a);
                    } else {
                        self.arrays.remove(a);
                    }
                    if let Some(frame) = self.local_assocs.iter_mut().rev().find(|f| f.contains_key(a)) {
                        frame.remove(a);
                    } else {
                        self.assocs.remove(a);
                    }
                }
                Flow::normal(0)
            }
            "read" => self.builtin_read(args, io),
            "collect" => self.builtin_collect(args, io),
            "test" | "[" => {
                let a = match (name, args.split_last()) {
                    ("[", Some((last, rest))) if last == "]" => rest,
                    ("[", _) => {
                        self.error("[: missing ']'", io);
                        return Flow::normal(2);
                    }
                    _ => args,
                };
                match test_expr(a) {
                    Ok(v) => Flow::normal(if v { 0 } else { 1 }),
                    Err(e) => {
                        self.error(&format!("{}: {}", name, e), io);
                        Flow::normal(2)
                    }
                }
            }
            "." => {
                let Some(file) = args.first() else {
                    self.error(".: filename argument required", io);
                    return Flow::normal(2);
                };
                // POSIX: a name without `/` is looked up on PATH only (as in
                // dash), and the file need only be readable.
                let path = if file.contains('/') {
                    Some(file.clone())
                } else {
                    self.var("PATH").unwrap_or_default().split(':').find_map(|dir| {
                        let p = std::path::Path::new(&*os(if dir.is_empty() { "." } else { dir })).join(&*os(file));
                        p.is_file().then(|| from_os(p.as_os_str()))
                    })
                };
                let src = match path.map(|p| std::fs::read(&*os(&p)).map(crate::bytes::decode_vec)) {
                    Some(Ok(src)) => src,
                    _ => {
                        // Special builtin error: a non-interactive shell exits.
                        self.error(&format!(".: cannot open {}", file), io);
                        return self.fatal(2);
                    }
                };
                let mut ctx = ExecCtx { suppress_errexit: false, in_function: false };
                let flow = self.run_source(&src, 1, io, &mut ctx);
                // `return` in a sourced file ends only that file.
                if flow.kind == FlowKind::Return { Flow::normal(flow.status) } else { flow }
            }
            "eval" => {
                let src = args.join(" ");
                let mut ctx = ExecCtx { suppress_errexit: false, in_function: false };
                self.run_source(&src, self.lineno.max(1), io, &mut ctx)
            }
            "type" => {
                let path = self.var("PATH").unwrap_or_default();
                let mut status = 0;
                for a in args {
                    match self.describe(a, &path) {
                        Some((_, long)) => {
                            self.write_str(io, &format!("{}\n", long));
                        }
                        None => {
                            self.error(&format!("type: {}: not found", a), io);
                            status = 1;
                        }
                    }
                }
                Flow::normal(status)
            }
            "command" => self.builtin_command(args, io),
            "hash" => self.builtin_hash(args, io),
            "fc" => self.builtin_fc(args, io),
            "trap" => self.builtin_trap(args, io),
            "umask" => self.builtin_umask(args, io),
            "times" => self.builtin_times(io),
            "wait" => self.builtin_wait(args, io),
            "kill" => self.builtin_kill(args, io),
            "jobs" => self.builtin_jobs(args, io),
            "fg" | "bg" => self.builtin_fg_bg(name, args, io),
            "builtin" => match args.first() {
                None => Flow::normal(0),
                Some(n) if n == "--" => self.builtin("builtin", &args[1..], io),
                Some(n) if is_builtin(n) => self.builtin(n, &args[1..], io),
                Some(n) => {
                    self.error(&format!("builtin: {}: not a shell builtin", n), io);
                    Flow::normal(1)
                }
            },
            "ulimit" => self.builtin_ulimit(args, io),
            _ => Flow::normal(0),
        }
    }

    /// `command -v name...` / `command -V name...`.
    fn builtin_command(&self, args: &[String], io: &Io) -> Flow {
        let mut verbose = false;
        let mut default_path = false;
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "-v" => verbose = false,
                "-V" => verbose = true,
                "-p" => default_path = true,
                "--" => {
                    i += 1;
                    break;
                }
                _ => break,
            }
            i += 1;
        }
        let path = if default_path { DEFAULT_COMMAND_PATH.to_string() } else { self.var("PATH").unwrap_or_default() };
        let mut status = 0;
        for name in &args[i..] {
            match self.describe(name, &path) {
                Some((short, long)) => {
                    self.write_str(io, &format!("{}\n", if verbose { long } else { short }));
                }
                None => {
                    if verbose {
                        self.error(&format!("command: {}: not found", name), io);
                    }
                    status = 1;
                }
            }
        }
        Flow::normal(status)
    }

    /// How `name` would run, in the order of POSIX 2.9.1.4 after alias and
    /// reserved-word recognition: the `command -v` text and the `type` text.
    fn describe(&self, name: &str, path: &str) -> Option<(String, String)> {
        let (short, kind) = if let Some(value) = self.aliases.get(name) {
            (format!("alias {}={}", name, single_quote(value)), format!("an alias for {}", value))
        } else if crate::parser::is_reserved_word(name) {
            (name.to_string(), "a shell keyword".to_string())
        } else if is_special_builtin(name) {
            (name.to_string(), "a special shell builtin".to_string())
        } else if self.functions.contains_key(name) {
            (name.to_string(), "a function".to_string())
        } else if is_builtin(name) {
            (name.to_string(), "a shell builtin".to_string())
        } else {
            let found = find_on_path(name, path)?;
            (found.clone(), found)
        };
        Some((short, format!("{} is {}", name, kind)))
    }

    /// `hash [utility...]`, `hash -r`. The table only records where PATH
    /// search found utilities; like zsh, every command searches PATH again.
    fn builtin_hash(&mut self, args: &[String], io: &Io) -> Flow {
        self.hash_table_for_path();
        let args = if args.first().is_some_and(|a| a == "--") { &args[1..] } else { args };
        match args.first().map(String::as_str) {
            None => {
                let out: String = self.hashed.values().map(|p| format!("{}\n", p)).collect();
                self.write_str(io, &out);
                Flow::normal(0)
            }
            Some("-r") if args.len() == 1 => {
                self.hashed.clear();
                Flow::normal(0)
            }
            Some(a) if a.starts_with('-') => {
                self.error("hash: usage: hash [utility...] or hash -r", io);
                Flow::normal(2)
            }
            Some(_) => {
                let path = self.var("PATH").unwrap_or_default();
                let mut status = 0;
                for name in args {
                    // Builtins and functions are not searched for.
                    if is_builtin(name) || self.functions.contains_key(name) {
                        continue;
                    }
                    match find_on_path(name, &path) {
                        Some(found) if !name.contains('/') => {
                            self.hashed.insert(name.clone(), found);
                        }
                        Some(_) => {}
                        None => {
                            self.error(&format!("hash: {}: not found", name), io);
                            status = 1;
                        }
                    }
                }
                Flow::normal(status)
            }
        }
    }

    /// `fc -l [-nr] [first [last]]`, `fc -s [old=new] [first]` and
    /// `fc [-r] [-e editor] [first [last]]` (POSIX). The line running `fc`
    /// is the newest history entry and is not counted: `-1` is the command
    /// before it. Re-run commands take the place of that line.
    fn builtin_fc(&mut self, args: &[String], io: &Io) -> Flow {
        let Some(ed) = self.editor.clone() else {
            self.error("fc: no command history", io);
            return Flow::normal(1);
        };
        let (mut list, mut numbers, mut reverse, mut rerun) = (false, true, false, false);
        let mut editor: Option<String> = None;
        let mut i = 0;
        while let Some(a) = args.get(i) {
            if a == "--" {
                i += 1;
                break;
            }
            // `-5` is an operand (five commands back), not an option.
            if !a.starts_with('-') || a.len() == 1 || a[1..].bytes().all(|b| b.is_ascii_digit()) {
                break;
            }
            let mut letters = a[1..].chars();
            while let Some(c) = letters.next() {
                match c {
                    'l' => list = true,
                    'n' => numbers = false,
                    'r' => reverse = true,
                    's' => rerun = true,
                    'e' => {
                        let attached: String = letters.by_ref().collect();
                        if !attached.is_empty() {
                            editor = Some(attached);
                        } else if let Some(e) = args.get(i + 1) {
                            editor = Some(e.clone());
                            i += 1;
                        } else {
                            self.error("fc: -e: option requires an argument", io);
                            return Flow::normal(2);
                        }
                    }
                    _ => {
                        self.error(&format!("fc: -{}: invalid option", c), io);
                        return Flow::normal(2);
                    }
                }
            }
            i += 1;
        }
        let operands = &args[i..];
        let (base, hist) = {
            let ed = ed.borrow();
            let (base, entries) = ed.history();
            (base, entries[..entries.len().saturating_sub(1)].to_vec())
        };
        // `fc -e -` is the historical spelling of `fc -s`.
        if rerun || editor.as_deref() == Some("-") {
            let (subst, first) = match operands {
                [s, rest @ ..] if s.contains('=') => (s.split_once('='), rest.first()),
                [f, ..] => (None, Some(f)),
                [] => (None, None),
            };
            let Some(k) = fc_index(&hist, base, first.map_or("-1", String::as_str)) else {
                self.error("fc: no command found", io);
                return Flow::normal(1);
            };
            let cmd = match subst {
                Some((old, new)) => hist[k].replacen(old, new, 1),
                None => hist[k].clone(),
            };
            return self.fc_run(&ed, cmd, io);
        }
        let first = operands.first().map_or(if list { "-16" } else { "-1" }, String::as_str);
        let last = operands.get(1).map_or(if list { "-1" } else { first }, String::as_str);
        let (Some(a), Some(b)) = (fc_index(&hist, base, first), fc_index(&hist, base, last)) else {
            self.error("fc: history specification out of range", io);
            return Flow::normal(1);
        };
        let mut range: Vec<usize> = if a <= b { (a..=b).collect() } else { (b..=a).rev().collect() };
        if reverse {
            range.reverse();
        }
        if list {
            let mut out = String::new();
            for k in range {
                let mut lines = hist[k].split('\n');
                let head = lines.next().unwrap_or("");
                if numbers {
                    out.push_str(&format!("{}\t{}\n", base + k, head));
                } else {
                    out.push_str(&format!("\t{}\n", head));
                }
                for line in lines {
                    out.push_str(&format!("\t{}\n", line));
                }
            }
            self.write_str(io, &out);
            return Flow::normal(0);
        }
        // Edit the commands in a file with -e editor, $FCEDIT or ed; a
        // failing editor runs nothing.
        let text: String = range.iter().map(|&k| format!("{}\n", hist[k])).collect();
        let editor = editor.or_else(|| self.var("FCEDIT").filter(|e| !e.is_empty())).unwrap_or_else(|| "ed".into());
        match self.edit_text("fc", &editor, &text, io) {
            Ok(cmd) => self.fc_run(&ed, cmd.trim_end_matches('\n').to_string(), io),
            Err(flow) => flow,
        }
    }

    /// Edit `text` in a temporary file with `editor` (run as a command
    /// line): the new contents, or the flow of an editor that failed.
    fn edit_text(&mut self, who: &str, editor: &str, text: &str, io: &Io) -> Result<String, Flow> {
        let path = std::env::temp_dir().join(format!("zrsh-edit-{}", self.pid));
        // A fresh file of our own: never follow what someone left there.
        let _ = std::fs::remove_file(&path);
        let created = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path);
        if let Err(e) = created.and_then(|mut f| f.write_all(&encode(text))) {
            self.error(&format!("{}: {}: {}", who, path.display(), e), io);
            return Err(Flow::normal(1));
        }
        let mut ctx = ExecCtx { suppress_errexit: true, in_function: false };
        let flow = self.run_source(&format!("{} {}", editor, single_quote(&from_os(path.as_os_str()))), self.lineno.max(1), io, &mut ctx);
        let edited = std::fs::read(&path).map(decode_vec);
        let _ = std::fs::remove_file(&path);
        if flow.kind != FlowKind::Normal || flow.status != 0 {
            return Err(flow);
        }
        edited.map_err(|e| {
            self.error(&format!("{}: {}", who, e), io);
            Flow::normal(1)
        })
    }

    /// Put `cmd` in the history in place of the `fc` line, show it on
    /// standard error and run it.
    fn fc_run(&mut self, ed: &Rc<RefCell<crate::editor::Editor>>, cmd: String, io: &Io) -> Flow {
        {
            let mut e = ed.borrow_mut();
            e.pop_history();
            e.add_history(self, &cmd);
        }
        self.write_err(io, &format!("{}\n", cmd));
        let mut ctx = ExecCtx { suppress_errexit: false, in_function: false };
        self.run_source(&cmd, self.lineno.max(1), io, &mut ctx)
    }

    /// Forget remembered locations once PATH has changed.
    fn hash_table_for_path(&mut self) {
        let path = self.var("PATH").unwrap_or_default();
        if path != self.hash_path {
            self.hashed.clear();
            self.hash_path = path;
        }
    }

    fn builtin_trap(&mut self, args: &[String], io: &Io) -> Flow {
        let mut args = args;
        let mut print = false;
        while let Some(a) = args.first() {
            match a.as_str() {
                "--" => {
                    args = &args[1..];
                    break;
                }
                "-p" => print = true,
                s if s.len() > 1 && s.starts_with('-') => {
                    self.error(&format!("trap: {}: invalid option", s), io);
                    return self.fatal(2);
                }
                _ => break,
            }
            args = &args[1..];
        }
        // `trap` and `trap -p` list every trap; `trap -p cond...` those named.
        if print || args.is_empty() {
            let mut status = 0;
            let mut names: Vec<String> = Vec::new();
            for a in args {
                match normalize_signal(a) {
                    Some(name) => names.push(name),
                    None => {
                        self.error(&format!("trap: unknown signal '{}'", a), io);
                        status = 1;
                    }
                }
            }
            if args.is_empty() {
                names = self.traps.iter().filter(|(_, v)| v.is_some()).map(|(k, _)| k.clone()).collect();
                names.sort();
            }
            for name in names {
                if let Some(Some(action)) = self.traps.get(&name) {
                    let line = format!("trap -- {} {}\n", single_quote(action), name);
                    self.write_str(io, &line);
                }
            }
            return Flow::normal(status);
        }
        // POSIX: a first operand that is an unsigned decimal integer means
        // every operand is a condition to reset (`trap 0 INT`, not `" 4 "`).
        // A single operand that names a condition also resets it (`trap EXIT`).
        let reset = args[0].bytes().all(|b| b.is_ascii_digit()) && !args[0].is_empty();
        let (action, conditions) = if reset || (args.len() == 1 && normalize_signal(&args[0]).is_some()) {
            (None, args)
        } else {
            (if args[0] == "-" { None } else { Some(args[0].clone()) }, &args[1..])
        };
        if conditions.is_empty() {
            self.error("trap: missing signal", io);
            return Flow::normal(2);
        }
        let mut status = 0;
        for sig in conditions {
            let Some(name) = normalize_signal(sig) else {
                self.error(&format!("trap: unknown signal '{}'", sig), io);
                status = 1;
                continue;
            };
            if let Some(num) = signal_number(&name) {
                if name == "KILL" || name == "STOP" {
                    continue; // cannot be caught; accepted without effect like dash
                }
                // POSIX: ignored on entry to a non-interactive shell, it can
                // be neither trapped nor reset; no error is required.
                if !self.opts.interactive && self.ignored_on_entry & (1 << num) != 0 {
                    continue;
                }
                let handler = match action.as_deref() {
                    None => self.default_handler(num),
                    Some("") => SIG_IGN,
                    Some(_) => on_trapped_signal as *const () as usize,
                };
                self.save_signal(num);
                unsafe {
                    signal(num, handler);
                    // Ctrl-C must interrupt a read at the prompt, and a
                    // trapped signal the `wait` builtin (POSIX); other
                    // handlers (`set -b`'s SIGCHLD) restart system calls.
                    let interrupts = handler == on_sigint as *const () as usize || handler == on_trapped_signal as *const () as usize;
                    siginterrupt(num, interrupts as i32);
                }
            }
            match &action {
                None => {
                    self.traps.remove(&name);
                }
                Some(_) => {
                    self.traps.insert(name, action.clone());
                }
            }
        }
        Flow::normal(status)
    }

    /// The disposition `trap - SIG` restores: the shell's own handling of
    /// SIGINT / SIGQUIT / SIGTERM (interactive) and SIGTSTP (job control).
    fn default_handler(&self, num: i32) -> usize {
        match num {
            SIGINT if self.opts.interactive => on_sigint as *const () as usize,
            SIGQUIT | SIGTERM if self.opts.interactive => SIG_IGN,
            SIGTSTP if self.tstp_caught => on_sigtstp as *const () as usize,
            SIGCHLD if self.chld_caught => on_sigchld as *const () as usize,
            SIGTTIN | SIGTTOU if self.job_sigs => SIG_IGN,
            _ => SIG_DFL,
        }
    }

    /// `cd [-L|-P] [dir|-]`: logical by default (PWD keeps symlinks and `..`
    /// is resolved lexically), CDPATH lookup, OLDPWD/PWD updates.
    fn builtin_cd(&mut self, args: &[String], io: &Io) -> Flow {
        // `-L`/`-P` (the last wins) and `-e` (POSIX.1-2024: with -P, fail
        // when the new PWD cannot be determined); grouped as in `-Pe`.
        let (mut physical, mut check_pwd) = (false, false);
        let mut rest = args;
        while let Some(opt) = rest.first().filter(|a| a.starts_with('-') && a.len() > 1 && *a != "-") {
            rest = &rest[1..];
            if opt == "--" {
                break;
            }
            for c in opt[1..].chars() {
                match c {
                    'L' => physical = false,
                    'P' => physical = true,
                    'e' => check_pwd = true,
                    _ => {
                        self.error(&format!("cd: -{}: invalid option", c), io);
                        return Flow::normal(2);
                    }
                }
            }
        }
        let mut print = false;
        let mut dir = match rest.first().map(String::as_str) {
            None => match self.var("HOME") {
                Some(h) if !h.is_empty() => h,
                _ => {
                    self.error("cd: HOME not set", io);
                    return Flow::normal(1);
                }
            },
            Some("-") => match self.var("OLDPWD") {
                Some(o) => {
                    print = true;
                    o
                }
                None => {
                    self.error("cd: OLDPWD not set", io);
                    return Flow::normal(1);
                }
            },
            Some(d) => d.to_string(),
        };
        if !dir.starts_with('/') && !dir.starts_with('.') {
            if let Some(cdpath) = self.var("CDPATH") {
                for entry in cdpath.split(':') {
                    let candidate = if entry.is_empty() { dir.clone() } else { format!("{}/{}", entry.trim_end_matches('/'), dir) };
                    if std::path::Path::new(&*os(&candidate)).is_dir() {
                        print |= !entry.is_empty();
                        dir = candidate;
                        break;
                    }
                }
            }
        }
        let old = self.logical_pwd();
        let logical = if dir.starts_with('/') { normalize_path(&dir) } else { normalize_path(&format!("{}/{}", old, dir)) };
        let ok = if physical {
            std::env::set_current_dir(&*os(&dir))
        } else {
            std::env::set_current_dir(&*os(&logical)).or_else(|_| std::env::set_current_dir(&*os(&dir)))
        };
        if let Err(e) = ok {
            self.error(&format!("cd: {}: {}", dir, e), io);
            return Flow::normal(1);
        }
        let physical_now = std::env::current_dir().map(|p| from_os(p.as_os_str()));
        let unknown = physical && physical_now.is_err();
        let physical_now = physical_now.unwrap_or_default();
        let new = if physical || !same_dir(&logical, ".") { physical_now } else { logical };
        self.set_var("OLDPWD", old);
        self.set_var("PWD", new.clone());
        if print {
            self.write_str(io, &format!("{}\n", new));
        }
        Flow::normal(if unknown && check_pwd { 1 } else { 0 })
    }

    /// PWD when it is an absolute path without `.`/`..` naming the current
    /// directory, otherwise the real path. When the directory was removed
    /// (no real path), PWD as it is, like dash.
    fn logical_pwd(&self) -> String {
        let pwd = self.var("PWD").filter(|p| p.starts_with('/') && !p.split('/').any(|c| c == "." || c == ".."));
        match pwd {
            Some(p) if same_dir(&p, ".") => p,
            pwd => std::env::current_dir().map(|p| from_os(p.as_os_str())).ok().or(pwd).unwrap_or_default(),
        }
    }

    /// `getopts optstring name [arg...]`, with OPTIND/OPTARG and grouped
    /// options (`-ab`). A leading `:` in optstring selects silent errors.
    fn builtin_getopts(&mut self, args: &[String], io: &Io) -> Flow {
        let [optstring, name, rest @ ..] = args else {
            self.error("getopts: usage: getopts optstring name [arg...]", io);
            return Flow::normal(2);
        };
        let argv: Vec<String> = if rest.is_empty() { self.positional.clone() } else { rest.to_vec() };
        let mut optind: usize = self.var("OPTIND").and_then(|v| v.parse().ok()).unwrap_or(1).max(1);
        // A script resetting OPTIND restarts option parsing within a word.
        if self.getopts_state.0 != optind {
            self.getopts_state.1 = 0;
        }
        let mut pos = self.getopts_state.1;
        let silent = optstring.starts_with(':');
        let finish = |shell: &mut Shell, optind: usize, pos: usize, opt: &str, status: i32| {
            shell.set_var("OPTIND", optind.to_string());
            shell.getopts_state = (optind, pos);
            if !valid_name(name) {
                shell.error(&format!("getopts: {}: bad variable name", name), io);
                return Flow::normal(2);
            }
            shell.set_var(name, opt);
            Flow::normal(status)
        };
        // Past the last argument: OPTIND is $# + 1 (POSIX).
        let Some(arg) = argv.get(optind - 1) else {
            return finish(self, optind.min(argv.len() + 1), 0, "?", 1);
        };
        if pos == 0 {
            if arg == "--" {
                return finish(self, optind + 1, 0, "?", 1);
            }
            if !arg.starts_with('-') || arg == "-" {
                return finish(self, optind, 0, "?", 1);
            }
            pos = 1;
        }
        let chars: Vec<char> = arg.chars().collect();
        let c = chars[pos];
        pos += 1;
        let spec = optstring.trim_start_matches(':');
        let takes_arg = spec.find(c).filter(|_| c != ':').map(|i| spec[i + c.len_utf8()..].starts_with(':'));
        let mut opt = c.to_string();
        match takes_arg {
            None => {
                if silent {
                    self.set_var("OPTARG", c.to_string());
                } else {
                    self.error(&format!("getopts: illegal option -- {}", c), io);
                    self.globals.remove("OPTARG");
                }
                opt = "?".into();
            }
            Some(true) => {
                if pos < chars.len() {
                    self.set_var("OPTARG", chars[pos..].iter().collect::<String>());
                    pos = chars.len();
                } else if let Some(next) = argv.get(optind) {
                    self.set_var("OPTARG", next.clone());
                    optind += 1;
                    pos = chars.len();
                } else if silent {
                    self.set_var("OPTARG", c.to_string());
                    opt = ":".into();
                } else {
                    self.error(&format!("getopts: option requires an argument -- {}", c), io);
                    self.globals.remove("OPTARG");
                    opt = "?".into();
                }
            }
            Some(false) => {
                self.globals.remove("OPTARG");
            }
        }
        if pos >= chars.len() {
            optind += 1;
            pos = 0;
        }
        finish(self, optind, pos, &opt, 0)
    }

    /// `umask [-S] [mask]`: octal or symbolic (`u=rwx,g-w,o=`) masks;
    /// `-S` prints the allowed permissions symbolically.
    fn builtin_umask(&mut self, args: &[String], io: &Io) -> Flow {
        // Options end at `--` or the first operand: `umask -wx` is an error,
        // `umask -- -wx` a mode.
        let mut symbolic_out = false;
        let mut rest = args;
        while let Some(a) = rest.first() {
            match a.as_str() {
                "-S" => symbolic_out = true,
                "--" => {
                    rest = &rest[1..];
                    break;
                }
                s if s.len() > 1 && s.starts_with('-') => {
                    self.error(&format!("umask: {}: invalid option", s), io);
                    return Flow::normal(2);
                }
                _ => break,
            }
            rest = &rest[1..];
        }
        if rest.len() > 1 {
            self.error("umask: too many arguments", io);
            return Flow::normal(2);
        }
        // POSIX has no read-only umask: query by setting a temporary mask and
        // immediately restoring it.
        let old = unsafe { umask(0o777) };
        unsafe { umask(old) };
        let Some(spec) = rest.first() else {
            let out = if symbolic_out {
                let allowed = !old & 0o777;
                let class = |shift: u32| {
                    let bits = (allowed >> shift) & 7;
                    ["r", "w", "x"].iter().zip([4, 2, 1]).filter(|(_, b)| bits & b != 0).map(|(c, _)| *c).collect::<String>()
                };
                format!("u={},g={},o={}\n", class(6), class(3), class(0))
            } else {
                format!("{:04o}\n", old)
            };
            self.write_str(io, &out);
            return Flow::normal(0);
        };
        let new = if !spec.is_empty() && spec.chars().all(|c| c.is_digit(8)) {
            u32::from_str_radix(spec, 8).ok().map(|m| m & 0o777)
        } else {
            symbolic_umask(old, spec)
        };
        match new {
            Some(mask) => {
                unsafe { umask(mask) };
                Flow::normal(0)
            }
            None => {
                self.error(&format!("umask: invalid mask '{}'", spec), io);
                Flow::normal(1)
            }
        }
    }

    fn builtin_times(&self, io: &Io) -> Flow {
        let mut buf = Tms { utime: 0, stime: 0, cutime: 0, cstime: 0 };
        unsafe { times(&mut buf) };
        let ticks = unsafe { sysconf(_SC_CLK_TCK) };
        let ticks = if ticks > 0 { ticks as f64 } else { 100.0 };
        // POSIX: "%dm%fs %dm%fs\n%dm%fs %dm%fs\n" (shell, then children).
        let time = |v: i64| {
            let s = v as f64 / ticks;
            let m = (s / 60.0).floor();
            format!("{}m{:.6}s", m, s - m * 60.0)
        };
        let line = format!("{} {}\n{} {}\n", time(buf.utime), time(buf.stime), time(buf.cutime), time(buf.cstime));
        self.write_str(io, &line);
        Flow::normal(0)
    }

    /// `wait [pid|%job...]`: without operands wait for every job and return 0;
    /// otherwise return the last operand's status (127 if unknown).
    fn builtin_wait(&mut self, args: &[String], io: &Io) -> Flow {
        if args.is_empty() {
            while !self.jobs.is_empty() {
                let status = self.wait_job(0, false);
                if status == 130 && INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst) {
                    return Flow::normal(130);
                }
                if status > 128 && pending_trap_signal().is_some() {
                    return Flow::normal(status);
                }
            }
            return Flow::normal(0);
        }
        let mut status = 0;
        for a in args {
            let found = if a.starts_with('%') {
                self.find_job(a)
            } else if let Ok(pid) = a.parse::<i32>() {
                self.jobs.iter().position(|j| j.pids().any(|p| p == pid)).ok_or_else(|| format!("{}: not a child of this shell", a))
            } else {
                self.error(&format!("wait: Illegal number: {}", a), io);
                status = 2;
                continue;
            };
            status = match found {
                Ok(k) => self.wait_job(k, false),
                Err(e) => {
                    self.error(&format!("wait: {}", e), io);
                    127
                }
            };
            if status > 128 && pending_trap_signal().is_some() {
                break;
            }
        }
        Flow::normal(status)
    }

    /// Follow `set -m`: Ctrl-Z is caught, to refuse it while the shell itself
    /// runs (spec §2). On a terminal SIGTTIN / SIGTTOU are ignored as well, so
    /// the shell can hand the terminal to a job and take it back.
    pub fn sync_monitor(&mut self) {
        let on = self.job_control();
        if self.tstp_caught != on {
            self.save_signal(SIGTSTP);
            unsafe { signal(SIGTSTP, if on { on_sigtstp as *const () as usize } else { SIG_DFL }) };
            self.tstp_caught = on;
        }
        let tty = on && unsafe { isatty(0) } == 1;
        if self.job_sigs != tty {
            for s in [SIGTTIN, SIGTTOU] {
                self.save_signal(s);
                unsafe { signal(s, if tty { SIG_IGN } else { SIG_DFL }) };
            }
            self.job_sigs = tty;
            if tty && self.tty_fd < 0 {
                self.tty_fd = unsafe { fcntl(0, F_DUPFD_CLOEXEC, 10) };
            }
        }
        // `set -b`: SIGCHLD wakes the line editor and foreground waits so
        // they can report other jobs at once (a CHLD trap's handler does too).
        let notify = on && self.opts.notify;
        if self.chld_caught != notify {
            if !self.traps.contains_key("CHLD") {
                self.save_signal(SIGCHLD);
                unsafe {
                    signal(SIGCHLD, if notify { on_sigchld as *const () as usize } else { SIG_DFL });
                    siginterrupt(SIGCHLD, 0);
                }
            }
            self.chld_caught = notify;
        }
    }

    fn next_job_id(&self) -> usize {
        self.jobs.iter().map(|j| j.id).max().unwrap_or(0) + 1
    }

    /// Reap the processes of finished in-process subshells that have ended.
    fn reap_orphans(&mut self) {
        let mut raw = 0;
        self.orphans.retain(|&pid| unsafe { waitpid(pid, &mut raw, WNOHANG) } == 0);
    }

    /// Record job status changes without blocking. A job that stops becomes
    /// the current job. `skip`: the ID of a job being waited for.
    fn reap_jobs(&mut self, skip: Option<usize>) {
        if !self.orphans.is_empty() {
            self.reap_orphans();
        }
        let mut stopped = Vec::new();
        for (k, j) in self.jobs.iter_mut().enumerate() {
            if Some(j.id) == skip {
                continue;
            }
            let before = j.state();
            for p in j.procs.iter_mut().filter(|p| p.0 > 0 && !matches!(p.1, JobState::Done(_))) {
                let mut raw = 0;
                if unsafe { waitpid(p.0, &mut raw, WNOHANG | WUNTRACED | WCONTINUED) } > 0 {
                    p.1 = job_state(raw);
                }
            }
            let after = j.state();
            if after != before && after != JobState::Running {
                j.changed = true;

                if after == JobState::Stopped {
                    stopped.push(k);
                }
            }
        }
        for (n, k) in stopped.into_iter().enumerate() {
            let j = self.jobs.remove(k - n);
            self.jobs.push(j);
        }
    }

    /// Block until job `k` ends (or, with `untraced`, stops). A finished job
    /// leaves the table. Returns its status (148 when stopped; 130 when
    /// Ctrl-C interrupts an interactive shell's wait).
    fn wait_job(&mut self, k: usize, untraced: bool) -> i32 {
        let interactive = self.opts.interactive;
        // By ID: `set -b` reports may reorder or drop other jobs meanwhile.
        let id = self.jobs[k].id;
        let pids: Vec<i32> = self.jobs[k].procs.iter().filter(|p| p.0 > 0 && !matches!(p.1, JobState::Done(_))).map(|p| p.0).collect();
        for pid in pids {
            let mut raw = 0;
            let state = loop {
                if self.wait_reporting(pid, &mut raw, if untraced { WUNTRACED } else { 0 }, Some(id)) >= 0 {
                    break job_state(raw);
                }
                if io::Error::last_os_error().raw_os_error() != Some(EINTR) {
                    break JobState::Done(1 << 8); // ECHILD: in a subshell the job is a sibling
                }
                if interactive && INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst) {
                    return 130;
                }
                // POSIX: a trapped signal makes `wait` return at once with
                // a status above 128; the trap runs right after it.
                if !untraced {
                    if let Some(sig) = pending_trap_signal() {
                        return 128 + sig;
                    }
                }
            };
            let j = self.jobs.iter_mut().find(|j| j.id == id).unwrap();
            if let Some(p) = j.procs.iter_mut().find(|p| p.0 == pid) {
                p.1 = state;
            }
        }
        let k = self.jobs.iter().position(|j| j.id == id).unwrap();
        match self.jobs[k].state() {
            JobState::Done(raw) => {
                self.jobs.remove(k);
                wait_status(raw)
            }
            _ => {
                let j = self.jobs.remove(k);
                self.jobs.push(j);
                128 + SIGTSTP
            }
        }
    }

    /// Before a prompt (POSIX 2.11): report jobs that finished or changed
    /// state, then forget the finished ones.
    fn notify_jobs(&mut self) {
        let out = self.job_reports(None);
        let _ = io::stderr().write_all(&out);
    }

    /// Before a primary prompt (POSIX MAIL, MAILPATH, MAILCHECK): at most
    /// every MAILCHECK seconds (600 by default, 0 for every prompt), tell
    /// which mail files were created or modified since the last check. A
    /// file seen for the first time is only remembered.
    fn check_mail(&mut self) {
        let every = self.var("MAILCHECK").and_then(|v| v.parse::<u64>().ok()).unwrap_or(600);
        if self.mail_checked.is_some_and(|t| t.elapsed().as_secs() < every) {
            return;
        }
        self.mail_checked = Some(Instant::now());
        let files: Vec<(String, Option<String>)> = match (self.var("MAILPATH"), self.var("MAIL")) {
            (Some(list), _) => list.split(':').filter(|e| !e.is_empty()).map(mail_entry).collect(),
            (None, Some(mail)) if !mail.is_empty() => vec![(mail, None)],
            _ => Vec::new(),
        };
        let mut stamps = HashMap::default();
        for (path, message) in files {
            let now = std::fs::metadata(&*os(&path)).and_then(|m| m.modified()).ok();
            if self.mail_stamps.get(&path).is_some_and(|then| now.is_some() && now != *then) {
                // The `%` message is expanded like a prompt.
                let text = match message {
                    Some(m) => self.expand_here_doc(&m, &Io::default()).unwrap_or(m),
                    None => format!("zrsh: {} に新しいメールがあります", path),
                };
                let _ = io::stderr().write_all(&encode(&format!("{}\n", text)));
            }
            stamps.insert(path, now);
        }
        self.mail_stamps = stamps;
    }

    /// `jobs` lines for the jobs that finished or changed state since they
    /// were last reported; the finished ones are then forgotten. `skip`: the
    /// ID of a job being waited for, left alone.
    pub(crate) fn job_reports(&mut self, skip: Option<usize>) -> Vec<u8> {
        self.reap_jobs(skip);
        let mut out = String::new();
        for k in 0..self.jobs.len() {
            if self.jobs[k].changed {
                out.push_str(&self.job_line(k, false));
                self.jobs[k].changed = false;
            }
        }
        self.jobs.retain(|j| Some(j.id) == skip || !matches!(j.state(), JobState::Done(_)));
        encode(&out).into_owned()
    }

    /// `set -b` reports due, if a child changed state since the last ones.
    pub(crate) fn async_reports(&mut self) -> Option<Vec<u8>> {
        if !self.chld_caught || !CHILD.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        Some(self.job_reports(None)).filter(|r| !r.is_empty())
    }

    /// `waitpid`, retried when a signal interrupts it. `None` when there is
    /// no such child (ECHILD).
    fn wait_pid(&mut self, pid: i32, flags: i32) -> Option<i32> {
        let mut raw = 0;
        loop {
            if self.wait_reporting(pid, &mut raw, flags, None) >= 0 {
                return Some(raw);
            }
            if io::Error::last_os_error().raw_os_error() != Some(EINTR) {
                return None;
            }
        }
    }

    /// `waitpid`, reporting other jobs as they change meanwhile under
    /// `set -b`. Like `waitpid` it fails with EINTR when another signal is
    /// caught, so callers keep their own handling of Ctrl-C and traps.
    fn wait_reporting(&mut self, pid: i32, raw: &mut i32, flags: i32, skip: Option<usize>) -> i32 {
        if !self.chld_caught {
            return unsafe { waitpid(pid, raw, flags) };
        }
        // SIGCHLD stays blocked between the check and the sleep, so a child
        // that ends in between still wakes `sigsuspend`.
        let mut block = [0u64; 16];
        block[0] = 1 << (SIGCHLD - 1);
        let mut old = [0u64; 16];
        unsafe { sigprocmask(SIG_BLOCK, &block, &mut old) };
        let r = loop {
            let r = unsafe { waitpid(pid, raw, flags | WNOHANG) };
            if r != 0 {
                break r;
            }
            if CHILD.swap(false, std::sync::atomic::Ordering::SeqCst) {
                let out = self.job_reports(skip);
                let _ = io::stderr().write_all(&out);
                continue;
            }
            let before = (INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst), pending_trap_signal());
            unsafe { sigsuspend(&old) };
            // Another signal: EINTR from sigsuspend, also when a child ended
            // at the same time (a Ctrl-C or trap must not be missed).
            let after = (INTERRUPTED.load(std::sync::atomic::Ordering::SeqCst), pending_trap_signal());
            if after != before || !CHILD.load(std::sync::atomic::Ordering::SeqCst) {
                break -1;
            }
        };
        let errno = io::Error::last_os_error();
        unsafe { sigprocmask(SIG_SETMASK, &old, std::ptr::null_mut()) };
        if r < 0 {
            set_errno(errno.raw_os_error().unwrap_or(EINTR));
        }
        r
    }

    /// Resolve a job ID (POSIX XCU 3 "Job Control Job ID") to a table index.
    fn find_job(&self, spec: &str) -> Result<usize, String> {
        let rest = spec.strip_prefix('%').unwrap_or(spec);
        let found = match rest {
            "" | "%" | "+" => return self.current_job(0).ok_or_else(|| "no current job".to_string()),
            "-" => return self.current_job(1).ok_or_else(|| "no previous job".to_string()),
            _ if rest.bytes().all(|b| b.is_ascii_digit()) => self.jobs.iter().position(|j| j.id.to_string() == rest),
            _ => {
                let matches: Vec<usize> = match rest.strip_prefix('?') {
                    Some(s) => (0..self.jobs.len()).filter(|&k| self.jobs[k].cmd.contains(s)).collect(),
                    None => (0..self.jobs.len()).filter(|&k| self.jobs[k].cmd.starts_with(rest)).collect(),
                };
                if matches.len() > 1 {
                    return Err(format!("{}: ambiguous", spec));
                }
                matches.first().copied()
            }
        };
        found.ok_or_else(|| format!("{}: no such job", spec))
    }

    /// The current (`nth` 0) or previous (1) job: stopped jobs first, then the
    /// rest, most recent first.
    fn current_job(&self, nth: usize) -> Option<usize> {
        let by_state = |stopped: bool| (0..self.jobs.len()).rev().filter(move |&k| (self.jobs[k].state() == JobState::Stopped) == stopped);
        by_state(true).chain(by_state(false)).nth(nth)
    }

    /// One `jobs` line for job `k` (`long`: with the process group leader).
    fn job_line(&self, k: usize, long: bool) -> String {
        let j = &self.jobs[k];
        let mark = if Some(k) == self.current_job(0) {
            '+'
        } else if Some(k) == self.current_job(1) {
            '-'
        } else {
            ' '
        };
        let mut line = format!("[{}] {} ", j.id, mark);
        if long {
            line.push_str(&format!("{} ", j.pids().next().unwrap_or(0)));
        }
        line.push_str(&match j.state() {
            JobState::Running => "Running".to_string(),
            JobState::Stopped => "Stopped".to_string(),
            JobState::Done(raw) if raw & 0x7f != 0 => format!("SIG{}", SIGNALS.iter().find(|s| s.1 == raw & 0x7f).map_or("?", |s| s.0)),
            JobState::Done(0) => "Done".to_string(),
            JobState::Done(raw) => format!("Done({})", wait_status(raw)),
        });
        // dash's layout: the command starts in column 33.
        format!("{:<32} {}\n", line, j.cmd)
    }

    /// `jobs [-l|-p] [job...]`: report jobs; finished ones are then forgotten.
    fn builtin_jobs(&mut self, args: &[String], io: &Io) -> Flow {
        self.reap_jobs(None);
        let (mut long, mut pids, mut i) = (false, false, 0);
        while let Some(a) = args.get(i).filter(|a| a.starts_with('-') && a.len() > 1) {
            i += 1;
            if a == "--" {
                break;
            }
            for c in a[1..].chars() {
                match c {
                    'l' => long = true,
                    'p' => pids = true,
                    _ => {
                        self.error(&format!("jobs: -{}: invalid option", c), io);
                        return Flow::normal(2);
                    }
                }
            }
        }
        let mut status = 0;
        let mut selected = Vec::new();
        if args[i..].is_empty() {
            selected.extend(0..self.jobs.len());
        }
        for a in &args[i..] {
            match self.find_job(a) {
                Ok(k) => selected.push(k),
                Err(e) => {
                    self.error(&format!("jobs: {}", e), io);
                    status = 1;
                }
            }
        }
        let mut out = String::new();
        for &k in &selected {
            if pids {
                out.push_str(&format!("{}\n", self.jobs[k].pids().next().unwrap_or(0)));
            } else {
                out.push_str(&self.job_line(k, long));
            }
            self.jobs[k].changed = false;
        }
        self.write_str(io, &out);
        let reported: Vec<usize> = selected.iter().filter(|&&k| matches!(self.jobs[k].state(), JobState::Done(_))).map(|&k| self.jobs[k].id).collect();
        self.jobs.retain(|j| !reported.contains(&j.id));
        Flow::normal(status)
    }

    /// Send SIGCONT to job `k`'s process group and mark it running.
    fn continue_job(&mut self, k: usize) {
        unsafe { kill(-self.jobs[k].pgid, SIGCONT) };
        for p in &mut self.jobs[k].procs {
            if p.1 == JobState::Stopped {
                p.1 = JobState::Running;
            }
        }
    }

    /// `fg [job]` / `bg [job...]`, only under `set -m`.
    fn builtin_fg_bg(&mut self, name: &str, args: &[String], io: &Io) -> Flow {
        if !self.job_control() {
            self.error(&format!("{}: no job control", name), io);
            return Flow::normal(2);
        }
        self.reap_jobs(None);
        let current = ["%%".to_string()];
        let specs = if args.is_empty() { &current[..] } else { args };
        let mut status = 0;
        for spec in specs {
            let found = self.find_job(spec).and_then(|k| match self.jobs[k].pgid {
                0 => Err(format!("{}: job not created under job control", spec)),
                _ => Ok(k),
            });
            let k = match found {
                Ok(k) => k,
                Err(e) => {
                    self.error(&format!("{}: {}", name, e), io);
                    status = 2;
                    continue;
                }
            };
            let (id, pgid, cmd) = (self.jobs[k].id, self.jobs[k].pgid, self.jobs[k].cmd.clone());
            if name == "bg" {
                self.continue_job(k);
                self.write_str(io, &format!("[{}] {}\n", id, cmd));
                continue;
            }
            self.write_str(io, &format!("{}\n", cmd));
            // The shell ignores SIGTTOU (`sync_monitor`), so it can take the
            // terminal back after the job.
            let tty = self.tty_fd;
            if tty >= 0 {
                unsafe { tcsetpgrp(tty, pgid) };
            }
            self.continue_job(k);
            status = self.wait_job(k, true);
            if tty >= 0 {
                unsafe { tcsetpgrp(tty, getpgrp()) };
            }
            if status == 128 + SIGTSTP {
                self.report_stopped();
            }
            return Flow::normal(status);
        }
        Flow::normal(status)
    }

    /// `kill [-s sig | -n num | -SIG | -NUM] pid|%job...` and `kill -l [status...]`.
    fn builtin_kill(&mut self, args: &[String], io: &Io) -> Flow {
        if args.first().is_some_and(|a| a == "-l") {
            if args.len() == 1 {
                let names: String = SIGNALS.iter().map(|(n, _)| format!("{}\n", n)).collect();
                self.write_str(io, &names);
                return Flow::normal(0);
            }
            let mut status = 0;
            for a in &args[1..] {
                // A number is a signal or an exit status (128 + signal);
                // a name is translated to its number.
                let line = match a.parse::<i32>() {
                    Ok(n) => {
                        let n = if n > 128 { n - 128 } else { n };
                        if n == 0 { Some("EXIT".to_string()) } else { SIGNALS.iter().find(|s| s.1 == n).map(|s| s.0.to_string()) }
                    }
                    Err(_) => normalize_signal(a).map(|name| signal_number(&name).unwrap_or(0).to_string()),
                };
                match line {
                    Some(l) => {
                        self.write_str(io, &format!("{}\n", l));
                    }
                    None => {
                        self.error(&format!("kill: {}: invalid signal specification", a), io);
                        status = 1;
                    }
                }
            }
            return Flow::normal(status);
        }
        let (spec, pids) = match args.first().map(String::as_str) {
            Some("-s" | "-n") if args.len() > 1 => (Some(args[1].as_str()), &args[2..]),
            Some("-s" | "-n") => (None, &args[1..]),
            Some("--") => (Some("TERM"), &args[1..]),
            Some(a) if a.starts_with('-') && a.len() > 1 => (Some(&a[1..]), &args[1..]),
            _ => (Some("TERM"), args),
        };
        let (Some(spec), false) = (spec, pids.is_empty()) else {
            self.error("kill: usage: kill [-s sigspec | -signum] pid... or kill -l [exit_status]", io);
            return Flow::normal(2);
        };
        // Numbers pass through for signals without a name in the table;
        // `EXIT` (or 0) is the null signal.
        let sig = match spec.parse::<i32>() {
            Ok(n) if (0..=64).contains(&n) => Some(n),
            Ok(_) => None,
            Err(_) => normalize_signal(spec).map(|name| signal_number(&name).unwrap_or(0)),
        };
        let Some(sig) = sig else {
            self.error(&format!("kill: {}: invalid signal specification", spec), io);
            return Flow::normal(1);
        };
        let mut status = 0;
        for p in pids {
            // A job under `set -m` is signalled as a whole process group.
            // Without a process group, every process of the job.
            let targets = if p.starts_with('%') {
                self.find_job(p).map(|k| match self.jobs[k].pgid {
                    0 => self.jobs[k].pids().collect(),
                    pgid => vec![-pgid],
                })
            } else {
                p.parse::<i32>().map(|pid| vec![pid]).map_err(|_| format!("{}: arguments must be process IDs", p))
            };
            // A stopped job is continued too, so that it receives the signal now.
            let wake = p.starts_with('%')
                && !matches!(sig, 0 | SIGCONT | SIGTSTP | SIGTTIN | SIGTTOU | SIGSTOP)
                && self.find_job(p).is_ok_and(|k| self.jobs[k].state() == JobState::Stopped);
            let err = match targets {
                Ok(t) if t.iter().map(|&pid| unsafe { kill(pid, sig) == 0 && (!wake || kill(pid, SIGCONT) == 0) }).fold(true, |a, b| a & b) => continue,
                Ok(_) => format!("kill: {}: {}", p, std::io::Error::last_os_error()),
                Err(e) => format!("kill: {}", e),
            };
            self.error(&err, io);
            status = 1;
        }
        Flow::normal(status)
    }

    fn builtin_ulimit(&mut self, args: &[String], io: &Io) -> Flow {
        const LIMITS: &[(&str, i32, &str, u64)] = &[
            ("-c", RLIMIT_CORE, "core file size (blocks)", 512),
            ("-d", RLIMIT_DATA, "data seg size (bytes)", 1),
            ("-f", RLIMIT_FSIZE, "file size (blocks)", 512),
            ("-l", RLIMIT_MEMLOCK, "max locked memory (bytes)", 1),
            ("-m", RLIMIT_RSS, "resident set size (bytes)", 1),
            ("-n", RLIMIT_NOFILE, "open files", 1),
            ("-s", RLIMIT_STACK, "stack size (bytes)", 1),
            ("-t", RLIMIT_CPU, "cpu time (seconds)", 1),
            ("-u", RLIMIT_NPROC, "max user processes", 1),
            ("-v", RLIMIT_AS, "virtual memory (bytes)", 1),
        ];
        let (mut hard, mut soft) = (false, false);
        let mut all = false;
        let mut selected: Option<usize> = None;
        let mut value: Option<String> = None;
        for a in args {
            match a.as_str() {
                "-H" => hard = true,
                "-S" => soft = true,
                "-a" => all = true,
                s if s.starts_with('-') => {
                    match LIMITS.iter().position(|(flag, _, _, _)| *flag == s) {
                        Some(i) => selected = Some(i),
                        None => {
                            self.error(&format!("ulimit: invalid option '{}'", s), io);
                            return Flow::normal(2);
                        }
                    }
                }
                s => {
                    if value.is_some() {
                        self.error("ulimit: too many arguments", io);
                        return Flow::normal(2);
                    }
                    value = Some(s.to_string());
                }
            }
        }
        let show = |v: u64, scale: u64| -> String {
            if v == RLIM_INFINITY {
                "unlimited".to_string()
            } else {
                (v / scale).to_string()
            }
        };
        // Reports show the soft limit unless only -H is given.
        let report_hard = hard && !soft;
        if all {
            if value.is_some() {
                self.error("ulimit: -a takes no limit", io);
                return Flow::normal(2);
            }
            for (_, res, desc, scale) in LIMITS {
                let mut r = Rlimit { cur: 0, max: 0 };
                if unsafe { getrlimit(*res, &mut r) } != 0 {
                    self.error("ulimit: getrlimit failed", io);
                    return Flow::normal(1);
                }
                let v = if report_hard { r.max } else { r.cur };
                self.write_str(io, &format!("{}: {}\n", desc, show(v, *scale)));
            }
            return Flow::normal(0);
        }
        let idx = selected.unwrap_or(1); // POSIX default is `-f`.
        let (_, res, _, scale) = LIMITS[idx];
        let mut r = Rlimit { cur: 0, max: 0 };
        if unsafe { getrlimit(res, &mut r) } != 0 {
            self.error("ulimit: getrlimit failed", io);
            return Flow::normal(1);
        }
        let Some(v) = value else {
            let current = if report_hard { r.max } else { r.cur };
            self.write_str(io, &format!("{}\n", show(current, scale)));
            return Flow::normal(0);
        };
        let new = match v.as_str() {
            "unlimited" => RLIM_INFINITY,
            "hard" => r.max,
            "soft" => r.cur,
            s => match s.parse::<u64>() {
                Ok(n) => n.saturating_mul(scale),
                Err(_) => {
                    self.error(&format!("ulimit: invalid number '{}'", s), io);
                    return Flow::normal(1);
                }
            },
        };
        // POSIX: with neither -H nor -S a new limit sets both. A soft limit
        // above the hard one, or raising the hard one, fails in setrlimit.
        let old = r;
        self.undo_later(|| Undo::Limit(res, old), |u| matches!(u, Undo::Limit(n, _) if *n == res));
        if hard || !soft {
            r.max = new;
        }
        if soft || !hard {
            r.cur = new;
        }
        if unsafe { setrlimit(res, &r) } != 0 {
            self.error("ulimit: setrlimit failed", io);
            return Flow::normal(1);
        }
        Flow::normal(0)
    }

    /// `set`: no arguments lists variables; `-o`/`+o` alone list options;
    /// `-x`, `-o name`, `+x`, `+o name` toggle; other words (or anything
    /// after `--`) become the positional parameters.
    fn builtin_set(&mut self, args: &[String], io: &Io) -> Flow {
        if args.is_empty() {
            // Visible values (locals included); only valid names, so the
            // output reads back through eval.
            let mut names: Vec<&String> = self.globals.keys().chain(self.locals.iter().flat_map(|f| f.keys())).filter(|k| valid_name(k)).collect();
            names.sort();
            names.dedup();
            let out: String = names.iter().filter_map(|k| Some(format!("{}={}\n", k, quote_value(&self.var(k)?)))).collect();
            self.write_str(io, &out);
            return Flow::normal(0);
        }
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a == "--" {
                self.positional = args[i + 1..].to_vec();
                return Flow::normal(0);
            }
            if a == "-" {
                // POSIX: turn off -x and -v; the rest are operands.
                self.opts.xtrace = false;
                self.opts.verbose = false;
                self.positional = args[i + 1..].to_vec();
                return Flow::normal(0);
            }
            let Some(enable) = (if a.starts_with('-') { Some(true) } else if a.starts_with('+') { Some(false) } else { None }) else {
                self.positional = args[i..].to_vec();
                return Flow::normal(0);
            };
            for c in a[1..].chars() {
                if c == 'o' {
                    i += 1;
                    let Some(name) = args.get(i) else {
                        self.print_options(enable, io);
                        return Flow::normal(0);
                    };
                    let Some(flag) = self.option_by_name(name) else {
                        self.error(&format!("set: {}: invalid option name", name), io);
                        return self.fatal(2);
                    };
                    *flag = enable;
                    // One editing mode at a time (POSIX: vi turns the others off).
                    match (name.as_str(), enable) {
                        ("vi", true) => self.opts.emacs = false,
                        ("emacs", true) => self.opts.vi = false,
                        _ => {}
                    }
                    continue;
                }
                let Some(flag) = self.option_by_letter(c) else {
                    self.error(&format!("set: -{}: invalid option", c), io);
                    return self.fatal(2);
                };
                *flag = enable;
            }
            i += 1;
        }
        Flow::normal(0)
    }

    /// The flag behind a `set -e`-style letter (also `zrsh -e`).
    pub fn option_by_letter(&mut self, c: char) -> Option<&mut bool> {
        let name = match c {
            'e' => "errexit",
            'u' => "nounset",
            'f' => "noglob",
            'x' => "xtrace",
            'a' => "allexport",
            'C' => "noclobber",
            'n' => "noexec",
            'v' => "verbose",
            'm' => "monitor",
            'b' => "notify",
            'h' => "hashall",
            _ => return None,
        };
        self.option_by_name(name)
    }

    pub fn option_by_name(&mut self, name: &str) -> Option<&mut bool> {
        let o = &mut self.opts;
        Some(match name {
            "errexit" => &mut o.errexit,
            "nounset" => &mut o.nounset,
            "noglob" => &mut o.noglob,
            "xtrace" => &mut o.xtrace,
            "pipefail" => &mut o.pipefail,
            "allexport" => &mut o.allexport,
            "noclobber" => &mut o.noclobber,
            "noexec" => &mut o.noexec,
            "verbose" => &mut o.verbose,
            "monitor" => &mut o.monitor,
            "notify" => &mut o.notify,
            "hashall" => &mut o.hashall,
            "ignoreeof" => &mut o.ignoreeof,
            "nolog" => &mut o.nolog,
            "vi" => &mut o.vi,
            "emacs" => &mut o.emacs,
            _ => return None,
        })
    }

    /// `set -o` (human-readable) or `set +o` (commands that restore them).
    fn print_options(&mut self, human: bool, io: &Io) {
        let names = [
            "allexport", "emacs", "errexit", "hashall", "ignoreeof", "monitor", "noclobber", "noexec", "noglob", "nolog", "notify", "nounset",
            "pipefail", "verbose", "vi", "xtrace",
        ];
        let mut out = String::new();
        for name in names {
            let on = *self.option_by_name(name).unwrap();
            if human {
                out.push_str(&format!("{:<15}{}\n", name, if on { "on" } else { "off" }));
            } else {
                out.push_str(&format!("set {}o {}\n", if on { '-' } else { '+' }, name));
            }
        }
        self.write_str(io, &out);
    }

    /// `$-`: the single-letter options that are on.
    fn option_letters(&self) -> String {
        let o = &self.opts;
        [(o.allexport, 'a'), (o.notify, 'b'), (o.noclobber, 'C'), (o.errexit, 'e'), (o.noglob, 'f'), (o.hashall, 'h'),
 (o.interactive, 'i'), (o.monitor, 'm'), (o.noexec, 'n'), (o.stdin, 's'), (o.nounset, 'u'), (o.verbose, 'v'), (o.xtrace, 'x')]
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, c)| *c)
            .collect()
    }

    /// NUL-delimited stdin → array. A trailing NUL terminates the last field
    /// and does not create an extra empty element; empty input yields [].
    fn builtin_collect(&mut self, args: &[String], io: &Io) -> Flow {
        let Some(name) = args.first() else {
            self.error("collect: missing variable name", io);
            return Flow::normal(1);
        };
        if !valid_name(name) {
            self.error(&format!("collect: invalid variable name '{}'", name), io);
            return Flow::normal(1);
        }
        let mut input = io.stdin.clone();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = match &mut input {
                InputStream::Inherit => read_fd0(&mut chunk),
                InputStream::File(f) => f.read(&mut chunk),
                InputStream::Pipe(s) => s.read(&mut chunk),
                InputStream::Bytes(c) => c.borrow_mut().read(&mut chunk),
            };
            match n {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.error(&format!("collect: {}", e), io);
                    return Flow::normal(1);
                }
            }
        }
        let mut values: Vec<String> = buf
            .split(|&b| b == 0)
            .map(decode)
            .collect();
        if buf.ends_with(&[0]) {
            values.pop();
        }
        if buf.is_empty() {
            values.clear();
        }
        self.set_array(name, values);
        Flow::normal(0)
    }

    /// `read [-r] [name...]`: one logical line (backslash-newline joins lines
    /// unless -r), split by IFS; the last name gets the rest of the line.
    /// Status 1 only at end of input.
    /// `read [-r] [-d delim] [name...]`; `-d ''` reads up to a NUL byte
    /// (POSIX.1-2024).
    fn builtin_read(&mut self, args: &[String], io: &Io) -> Flow {
        let mut raw = false;
        let mut delim = b'\n';
        let mut names = args;
        while let Some(opt) = names.first() {
            if opt == "--" {
                names = &names[1..];
                break;
            }
            if !opt.starts_with('-') || opt == "-" {
                break;
            }
            let mut skip = 1;
            let mut letters = opt[1..].chars();
            while let Some(c) = letters.next() {
                match c {
                    'r' => raw = true,
                    'd' => {
                        let attached: String = letters.by_ref().collect();
                        let value = if !attached.is_empty() {
                            attached
                        } else if let Some(next) = names.get(1) {
                            skip = 2;
                            next.clone()
                        } else {
                            self.error("read: -d: option requires an argument", io);
                            return Flow::normal(2);
                        };
                        delim = encode(&value).first().copied().unwrap_or(0);
                    }
                    _ => {
                        self.error(&format!("read: -{}: invalid option", c), io);
                        return Flow::normal(2);
                    }
                }
            }
            names = &names[skip..];
        }
        if let Some(bad) = names.iter().find(|n| !valid_name(n)) {
            self.error(&format!("read: {}: bad variable name", bad), io);
            return Flow::normal(2);
        }
        let default_name = ["REPLY".to_string()];
        let names = if names.is_empty() { &default_name[..] } else { names };
        // (char, escaped) pairs; escaped characters never split.
        let mut line: Vec<(char, bool)> = Vec::new();
        let mut bytes = Vec::new();
        let mut eof = false;
        let mut input = io.stdin.clone();
        let mut escape = false;
        loop {
            let mut byte = [0u8; 1];
            let n = match &mut input {
                InputStream::Inherit => read_fd0(&mut byte),
                InputStream::File(f) => f.read(&mut byte),
                InputStream::Pipe(s) => s.read(&mut byte),
                InputStream::Bytes(c) => c.borrow_mut().read(&mut byte),
            };
            match n {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Flow::normal(2),
            }
            if escape {
                escape = false;
                if byte[0] == b'\n' {
                    continue; // line continuation
                }
                if byte[0] != 0 {
                    bytes.push((byte[0], true));
                }
                continue;
            }
            match byte[0] {
                b if b == delim => break,
                0 => continue, // shell strings hold no NUL (bash drops it too)
                b'\\' if !raw => escape = true,
                b => bytes.push((b, false)),
            }
        }
        // Decode UTF-8 while keeping the escaped flags.
        let text: Vec<u8> = bytes.iter().map(|(b, _)| *b).collect();
        let decoded = decode(&text);
        let mut flags = bytes.iter().map(|(_, e)| *e);
        for c in decoded.chars() {
            let escaped = flags.next().unwrap_or(false);
            for _ in 1..if char_byte(c).is_some() { 1 } else { c.len_utf8() } {
                flags.next();
            }
            line.push((c, escaped));
        }
        let ifs = self.var("IFS").unwrap_or_else(|| " \t\n".into());
        let is_ws = |&(c, esc): &(char, bool)| !esc && ifs.contains(c) && c.is_whitespace();
        let is_nws = |&(c, esc): &(char, bool)| !esc && ifs.contains(c) && !c.is_whitespace();
        let mut i = 0;
        while i < line.len() && is_ws(&line[i]) {
            i += 1;
        }
        for (k, name) in names.iter().enumerate() {
            let value: String = if k + 1 == names.len() {
                let mut end = line.len();
                while end > i && is_ws(&line[end - 1]) {
                    end -= 1;
                }
                line[i.min(end)..end].iter().map(|(c, _)| *c).collect()
            } else {
                let start = i;
                while i < line.len() && !is_ws(&line[i]) && !is_nws(&line[i]) {
                    i += 1;
                }
                let field = line[start..i].iter().map(|(c, _)| *c).collect();
                while i < line.len() && is_ws(&line[i]) {
                    i += 1;
                }
                if i < line.len() && is_nws(&line[i]) {
                    i += 1;
                    while i < line.len() && is_ws(&line[i]) {
                        i += 1;
                    }
                }
                field
            };
            self.set_var(name, value);
        }
        Flow::normal(if eof { 1 } else { 0 })
    }

    /// Whether the write succeeded (`echo hi >/dev/full` fails).
    fn write_out(&self, io: &Io, bytes: &[u8]) -> bool {
        let res = match &io.stdout {
            // Straight to fd 1: Rust's stdout treats EBADF (fd 1 closed by
            // `exec >&-`) as success.
            OutputStream::Inherit => (&*std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(1) })).write_all(bytes),
            OutputStream::File(f) => (&*f).write_all(bytes),
            OutputStream::Pipe(s) => (&*s).write_all(bytes),
            OutputStream::Capture(buf) => {
                buf.borrow_mut().extend_from_slice(bytes);
                Ok(())
            }
        };
        // Rust ignores SIGPIPE and sockets write with MSG_NOSIGNAL, so a
        // closed reader shows up as EPIPE. Die the way a POSIX shell would
        // (status 141) instead of looping on writes nobody reads.
        if res.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::BrokenPipe) {
            unsafe {
                signal(SIGPIPE, SIG_DFL);
                raise(SIGPIPE);
            }
        }
        if res.is_err() {
            self.write_failed.set(true);
        }
        res.is_ok()
    }

    /// `write_out` for a shell string (escaped bytes written as bytes).
    fn write_str(&self, io: &Io, s: &str) -> bool {
        self.write_out(io, &encode(s))
    }

    fn error(&self, msg: &str, io: &Io) {
        self.write_err(io, &format!("zrsh: {}\n", msg));
    }

    fn write_err(&self, io: &Io, line: &str) {
        let line = encode(line);
        match &io.stderr {
            OutputStream::Inherit => {
                let _ = io::stderr().write_all(&line);
            }
            OutputStream::File(f) => {
                let _ = (&*f).write_all(&line);
            }
            OutputStream::Pipe(s) => {
                let _ = (&*s).write_all(&line);
            }
            OutputStream::Capture(buf) => buf.borrow_mut().extend_from_slice(&line),
        }
    }
}

#[derive(Clone)]
enum Expansion {
    Scalar(String),
    Multi(Vec<String>),
    /// `$@` (star = false) or `$*` (star = true): POSIX positional rules,
    /// unlike zrsh arrays.
    Positional { values: Vec<String>, star: bool },
    /// Already-expanded word parts (the word of `${x:-word}` outside quotes).
    Pieces(Vec<Piece>),
}

#[derive(Clone)]
struct Piece {
    text: String,
    split: bool,
    glob: bool,
    array: Option<Vec<String>>,
    /// `$@`-style elements and whether they were inside double quotes.
    positional: Option<(Vec<String>, bool)>,
}

impl Piece {
    fn literal(text: String) -> Self {
        Piece { text, split: false, glob: true, array: None, positional: None }
    }
    fn quoted(text: String) -> Self {
        Piece { text, split: false, glob: false, array: None, positional: None }
    }
    fn expansion(text: String) -> Self {
        Piece { text, split: true, glob: true, array: None, positional: None }
    }
    fn array(values: Vec<String>) -> Self {
        Piece { text: String::new(), split: false, glob: false, array: Some(values), positional: None }
    }
}

#[derive(Clone)]
struct Field {
    text: String,
    glob: bool,
    /// `text` as a glob pattern: characters that were quoted are escaped.
    pattern: String,
}

impl Field {
    fn literal(text: String) -> Self {
        Field { pattern: String::new(), text, glob: false }
    }
}

fn split_fields(pieces: &[Piece], ifs: &str) -> Vec<Field> {
    let mut s = Splitter {
        ifs,
        fields: Vec::new(),
        cur: String::new(),
        pattern: String::new(),
        glob: false,
        have: false,
        after_nws: true,
        after_ws: false,
    };
    for p in pieces {
        if let Some(values) = &p.array {
            s.end_field();
            // Array elements are fields on their own, even when empty.
            for v in values {
                s.fields.push(Field::literal(v.clone()));
            }
            continue;
        }
        if let Some((values, quoted)) = &p.positional {
            // `$@` / `$*`: element boundaries are field boundaries; the first
            // element joins what came before and the last what comes after.
            for (k, v) in values.iter().enumerate() {
                if k > 0 {
                    if *quoted {
                        s.have = true;
                    }
                    s.end_field();
                    s.after_nws = false;
                    s.after_ws = true;
                }
                if *quoted {
                    v.chars().for_each(|c| s.push_char(c, false));
                    s.have = true;
                } else {
                    s.split_text(v, true);
                }
            }
            continue;
        }
        if !p.split {
            p.text.chars().for_each(|c| s.push_char(c, p.glob));
            s.have = true;
            continue;
        }
        s.split_text(&p.text, p.glob);
    }
    if s.have || !s.cur.is_empty() {
        s.fields.push(Field { text: s.cur, glob: s.glob, pattern: s.pattern });
    }
    s.fields
}

/// IFS field splitting state. After a non-whitespace IFS delimiter (or at
/// the start) another one produces an empty field (`a::b` -> a, "", b); a
/// whitespace run next to it is part of the same delimiter.
struct Splitter<'a> {
    ifs: &'a str,
    fields: Vec<Field>,
    cur: String,
    pattern: String,
    glob: bool,
    have: bool,
    after_nws: bool,
    after_ws: bool,
}

impl Splitter<'_> {
    fn push_char(&mut self, c: char, glob: bool) {
        self.cur.push(c);
        if !glob && pattern_special(c) {
            self.pattern.push('\\');
        }
        self.pattern.push(c);
        self.glob |= glob;
    }

    fn end_field(&mut self) {
        if self.have {
            let text = std::mem::take(&mut self.cur);
            let pattern = std::mem::take(&mut self.pattern);
            self.fields.push(Field { text, glob: self.glob, pattern });
            self.have = false;
            self.glob = false;
        }
    }

    fn split_text(&mut self, text: &str, glob: bool) {
        for c in text.chars() {
            if !self.ifs.contains(c) {
                self.push_char(c, glob);
                self.have = true;
                self.after_nws = false;
                self.after_ws = false;
                continue;
            }
            let ws = c.is_whitespace();
            if self.have {
                self.end_field();
                self.after_nws = !ws;
                self.after_ws = ws;
            } else if !ws {
                if self.after_nws && !self.after_ws {
                    self.fields.push(Field::literal(String::new()));
                }
                self.after_nws = true;
                self.after_ws = false;
            }
        }
    }
}

fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}
fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn array_literal_parts(raw: &str) -> Option<(String, bool, Vec<Word>)> {
    let body = raw.strip_suffix(')')?;
    let (lhs, inner) = body.split_once('(')?;
    if !lhs.ends_with('=') {
        return None;
    }
    let name = &lhs[..lhs.len() - 1];
    if !valid_name(name) {
        return None;
    }
    let mut items = Vec::new();
    for tok in crate::parser::token_stream(inner) {
        match tok {
            crate::parser::Tok::Word(w) => items.push(w),
            crate::parser::Tok::Nl => {}
            _ => return None,
        }
    }
    let assoc = items.first().is_some_and(|w| w.raw.starts_with('[') && w.raw.contains("]="));
    Some((name.to_string(), assoc, items))
}

fn method_parts(raw: &str) -> Option<(String, String, Vec<Word>)> {
    let body = raw.strip_suffix(')')?;
    let (lhs, inner) = body.split_once('(')?;
    let (var, method) = lhs.split_once('.')?;
    if !valid_name(var) || !valid_name(method) {
        return None;
    }
    let mut args = Vec::new();
    for tok in crate::parser::token_stream(inner) {
        match tok {
            crate::parser::Tok::Word(w) => args.push(w),
            crate::parser::Tok::Nl => {}
            _ => return None,
        }
    }
    Some((var.to_string(), method.to_string(), args))
}

fn valid_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if is_name_start(c) => {}
        _ => return false,
    }
    chars.all(is_name_char)
}

/// Quote a variable value for `set` / `export -p` / `readonly -p`. Control
/// characters are written as `$'\n'` (POSIX.1-2024, as zsh does), so each
/// variable stays on one line; other values as `single_quote`.
/// A word in `set -x` output: as it is when nothing in it is special.
fn trace_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || "-_./:=+,%@".contains(c)) {
        s.to_string()
    } else {
        quote_value(s)
    }
}

fn quote_value(s: &str) -> String {
    if !s.chars().any(|c| c.is_ascii_control()) {
        return single_quote(s);
    }
    let mut out = String::from("$'");
    for c in s.chars() {
        match c {
            '\\' | '\'' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_ascii_control() => out.push_str(&format!("\\{:03o}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// A MAILPATH entry: the path (where `\%` is a `%`) and the message after
/// the first other `%`.
fn mail_entry(entry: &str) -> (String, Option<String>) {
    let mut path = String::new();
    let mut chars = entry.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' if chars.peek().is_some_and(|&(_, n)| n == '%') => {
                path.push('%');
                chars.next();
            }
            '%' => return (path, Some(entry[i + 1..].to_string())),
            _ => path.push(c),
        }
    }
    (path, None)
}

/// Quote a word the way dash does: `a'b` becomes `'a'"'"'b'`.
fn single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    let mut rest = s;
    loop {
        let n = rest.find('\'').unwrap_or(rest.len());
        out.push('\'');
        out.push_str(&rest[..n]);
        out.push('\'');
        rest = &rest[n..];
        if rest.is_empty() {
            return out;
        }
        let n = rest.len() - rest.trim_start_matches('\'').len();
        out.push('"');
        out.push_str(&rest[..n]);
        out.push('"');
        rest = &rest[n..];
        if rest.is_empty() {
            return out;
        }
    }
}

fn is_assignment_word(w: &Word) -> bool {
    w.raw.split_once('=').is_some_and(|(name, _)| valid_name(name))
}

/// Whether expanding the command may assign a variable: `${x=...}`,
/// `${x:=...}` or arithmetic (`$((x=1))`), in its words, redirection
/// targets or here-documents.
fn assigns_when_expanded(stage: &Stmt) -> bool {
    let Stmt::Simple(cmd) = stage else {
        return false; // forked anyway
    };
    let targets = cmd.redirects.iter().filter_map(|r| match &r.target {
        RedirectTarget::Word(w) => Some(w.raw.as_str()),
        RedirectTarget::HereDoc { body, expand: true, .. } => Some(body.as_str()),
        RedirectTarget::HereDoc { .. } => None,
    });
    cmd.words.iter().map(|w| w.raw.as_str()).chain(targets).any(|raw| {
        let chars: Vec<char> = raw.chars().collect();
        raw.contains("$((")
            || (0..chars.len()).any(|i| {
                chars[i] == '$' && chars.get(i + 1) == Some(&'{') && {
                    let op = crate::parser::brace_operator(&chars, i + 2);
                    op.starts_with('=') || op == ":="
                }
            })
    })
}

fn assignment_parts(w: &Word) -> Result<(String, String), String> {
    let (key, value) = w.raw.split_once('=').ok_or_else(|| format!("{}: not an assignment", w.raw))?;
    Ok((key.to_string(), value.to_string()))
}

fn find_on_path(name: &str, path: &str) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    if name.contains('/') {
        let p = os(name);
        let executable = std::fs::metadata(&*p)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
        return executable.then(|| name.to_string());
    }
    for dir in path.split(':') {
        let dir = if dir.is_empty() { "." } else { dir };
        let candidate = std::path::Path::new(&*os(dir)).join(&*os(name));
        let executable = std::fs::metadata(&candidate)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
        if executable {
            return Some(from_os(candidate.as_os_str()));
        }
    }
    None
}

/// Linux signal numbers (x86_64 and aarch64 agree on these).
const SIGNALS: &[(&str, i32)] = &[
    ("HUP", 1), ("INT", 2), ("QUIT", 3), ("ILL", 4), ("TRAP", 5), ("ABRT", 6), ("BUS", 7), ("FPE", 8),
    ("KILL", 9), ("USR1", 10), ("SEGV", 11), ("USR2", 12), ("PIPE", 13), ("ALRM", 14), ("TERM", 15),
    ("STKFLT", 16), ("CHLD", 17), ("CONT", 18), ("STOP", 19), ("TSTP", 20), ("TTIN", 21), ("TTOU", 22),
    ("URG", 23), ("XCPU", 24), ("XFSZ", 25), ("VTALRM", 26), ("PROF", 27), ("WINCH", 28), ("IO", 29),
    ("PWR", 30), ("SYS", 31),
];

/// Signals ignored when the shell started, as a bit mask: a non-interactive
/// shell cannot trap or reset them (POSIX `trap`).
fn ignored_on_entry() -> u32 {
    let mut mask = 0;
    for &(name, num) in SIGNALS {
        // Rust ignores SIGPIPE before main: how it was inherited is unknown.
        if matches!(name, "KILL" | "STOP" | "PIPE") {
            continue;
        }
        // Query only: changing a disposition, even for a moment, would race
        // with other threads (SIGCHLD ignored reaps their children).
        let mut old = SigAction { handler: 0, mask: [0; 16], flags: 0, restorer: 0 };
        if unsafe { sigaction(num, std::ptr::null(), &mut old) } == 0 && old.handler == SIG_IGN {
            mask |= 1 << num;
        }
    }
    mask
}

/// Canonical trap condition name: `EXIT` or a signal name without `SIG`.
fn normalize_signal(s: &str) -> Option<String> {
    let up = s.to_ascii_uppercase();
    let up = up.strip_prefix("SIG").unwrap_or(&up);
    if up == "0" || up == "EXIT" {
        return Some("EXIT".to_string());
    }
    SIGNALS
        .iter()
        .find(|(name, num)| *name == up || up.parse::<i32>() == Ok(*num))
        .map(|(name, _)| name.to_string())
}

fn signal_number(name: &str) -> Option<i32> {
    SIGNALS.iter().find(|(n, _)| *n == name).map(|(_, num)| *num)
}

/// Signals caught by a trap, set by the handler and consumed between commands.
static PENDING_SIGNALS: [std::sync::atomic::AtomicBool; 32] = [const { std::sync::atomic::AtomicBool::new(false) }; 32];

/// A signal caught by a trap whose action has not run yet.
fn pending_trap_signal() -> Option<i32> {
    (1..32).find(|&s| PENDING_SIGNALS[s].load(std::sync::atomic::Ordering::SeqCst)).map(|s| s as i32)
}

extern "C" fn on_trapped_signal(sig: i32) {
    if let Some(flag) = PENDING_SIGNALS.get(sig as usize) {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    if sig == SIGCHLD {
        on_sigchld(sig); // a CHLD trap keeps `set -b` reports going
    }
}

/// Every builtin, for completion; `is_builtin` stays a `match` because it
/// runs on every command. Keep the two in sync (a test checks this side).
pub(crate) const BUILTIN_NAMES: &[&str] = &[
    ":", ".", "break", "cd", "continue", "eval", "exec", "exit", "export", "false", "local", "printf", "pwd", "read",
    "readonly", "return", "set", "shift", "test", "[", "times", "trap", "true", "type", "ulimit", "umask", "unset",
    "wait", "echo", "command", "collect", "getopts", "alias", "unalias", "kill", "builtin", "jobs", "fg", "bg", "hash", "fc",
];

pub(crate) fn is_builtin(name: &str) -> bool {
    matches!(
        name,
        ":" | "." | "break" | "cd" | "continue" | "eval" | "exec" | "exit" | "export"
            | "false" | "local" | "printf" | "pwd" | "read" | "readonly" | "return"
            | "set" | "shift" | "test" | "[" | "times" | "trap" | "true" | "type"
            | "ulimit" | "umask" | "unset" | "wait" | "echo" | "command" | "collect" | "getopts" | "alias" | "unalias" | "kill" | "builtin" | "jobs" | "fg" | "bg" | "hash" | "fc"
    )
}

/// `raw` is `name` once quoting is removed (`\command`, `'export'`).
fn unquoted_is(raw: &str, name: &str) -> bool {
    let mut want = name.chars();
    let mut it = raw.chars();
    while let Some(c) = it.next() {
        let c = match c {
            '\'' | '"' => continue,
            '\\' => match it.next() {
                Some(c) => c,
                None => return false,
            },
            c => c,
        };
        if want.next() != Some(c) {
            return false;
        }
    }
    want.next().is_none()
}

/// One or two hex digits at `b[*i]` as a byte (past them after).
fn hex_byte(b: &[u8], i: &mut usize) -> u8 {
    let mut v = 0u8;
    let end = (*i + 2).min(b.len());
    while *i < end && b[*i].is_ascii_hexdigit() {
        v = v * 16 + (b[*i] as char).to_digit(16).unwrap() as u8;
        *i += 1;
    }
    v
}

/// dash `echo` escapes (the same set as `printf %b`): `\0ddd` and `\ddd`
/// are octal bytes (mod 256), unknown escapes stay as written. Returns
/// true at `\c`, which ends all output.
fn echo_escapes(s: &str, out: &mut Vec<u8>) -> bool {
    let b = encode(s);
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        i += 1;
        if c != b'\\' || i == b.len() {
            out.push(c);
            continue;
        }
        let e = b[i];
        i += 1;
        let byte = match e {
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            b'a' => 0x07,
            b'b' => 0x08,
            b'f' => 0x0c,
            b'v' => 0x0b,
            b'\\' => b'\\',
            b'c' => return true,
            b'0'..=b'7' => {
                // `\0` takes up to three more digits, `\1`-`\7` up to two.
                let end = (i + if e == b'0' { 3 } else { 2 }).min(b.len());
                let mut v = (e - b'0') as u32;
                while i < end && (b'0'..=b'7').contains(&b[i]) {
                    v = v * 8 + (b[i] - b'0') as u32;
                    i += 1;
                }
                v as u8
            }
            // `\xHH`: not POSIX, but dash, bash and zsh read it.
            b'x' if b.get(i).is_some_and(|c| c.is_ascii_hexdigit()) => hex_byte(&b, &mut i),
            _ => {
                out.push(b'\\');
                e
            }
        };
        out.push(byte);
    }
    false
}

fn expand_escapes(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            match chars[i + 1] {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'a' => out.push('\x07'),
                'b' => out.push('\x08'),
                'f' => out.push('\x0c'),
                'v' => out.push('\x0b'),
                '\\' => out.push('\\'),
                '0' => {
                    let mut val = 0u32;
                    let mut j = i + 2;
                    while j < chars.len() && j < i + 5 && chars[j].is_digit(8) {
                        val = val * 8 + chars[j].to_digit(8).unwrap();
                        j += 1;
                    }
                    if let Some(ch) = char::from_u32(val) {
                        out.push(ch);
                    }
                    i = j;
                    continue;
                }
                c => {
                    out.push('\\');
                    out.push(c);
                }
            }
            i += 2;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// POSIX printf: `%[flags][width][.precision]conv` with flags `-+ #0`,
/// `*` widths, conversions d i o u x X c s b e E f F g G, and format reuse
/// while arguments remain. Output is bytes: `\ooo` is one byte, and widths,
/// precisions and `%c` count bytes, as in C.
fn printf_format(fmt: &str, args: &[String]) -> (Vec<u8>, Option<String>) {
    // First error (invalid number or conversion); printing goes on except
    // after an invalid conversion or `\c` in %b.
    let mut error: Option<String> = None;
    let mut stop = false;
    let chars: Vec<char> = fmt.chars().collect();
    let mut out = Vec::new();
    // `%2$s` and `*2$` take an argument by number (POSIX.1-2024), counted
    // from `base`, the first argument of this pass over the format; others
    // take the next one in order. `end` is past the last one this pass used.
    let mut base = 0;
    let numbered = |i: &mut usize| -> Option<usize> {
        let digits = chars[*i..].iter().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 || chars.get(*i + digits) != Some(&'$') {
            return None;
        }
        let n = chars[*i..*i + digits].iter().collect::<String>().parse::<usize>().ok().filter(|&n| n >= 1)?;
        *i += digits + 1;
        Some(n)
    };
    loop {
        let (mut next, mut end) = (base, base);
        let mut i = 0;
        while i < chars.len() {
            if chars[i] == '\\' && i + 1 < chars.len() {
                // `\ooo` takes up to three octal digits here (not `\0ooo`).
                if chars[i + 1].is_digit(8) {
                    let mut val = 0u32;
                    let mut j = i + 1;
                    while j < chars.len() && j < i + 4 && chars[j].is_digit(8) {
                        val = val * 8 + chars[j].to_digit(8).unwrap();
                        j += 1;
                    }
                    out.push(val as u8);
                    i = j;
                } else if chars[i + 1] == 'x' && chars.get(i + 2).is_some_and(|c| c.is_ascii_hexdigit()) {
                    // `\xHH`, as in echo and %b.
                    let digits: Vec<u8> = chars[i + 2..(i + 4).min(chars.len())].iter().map(|&c| if c.is_ascii() { c as u8 } else { 0 }).collect();
                    let mut k = 0;
                    out.push(hex_byte(&digits, &mut k));
                    i += 2 + k;
                } else {
                    out.extend_from_slice(expand_escapes(&chars[i..i + 2].iter().collect::<String>()).as_bytes());
                    i += 2;
                }
                continue;
            }
            if chars[i] != '%' {
                crate::bytes::push_char(&mut out, chars[i]);
                i += 1;
                continue;
            }
            i += 1;
            if chars.get(i) == Some(&'%') {
                out.push(b'%');
                i += 1;
                continue;
            }
            let arg_no = numbered(&mut i);
            let mut flags = String::new();
            while i < chars.len() && "-+ #0".contains(chars[i]) {
                flags.push(chars[i]);
                i += 1;
            }
            let number = |i: &mut usize, next: &mut usize, end: &mut usize| -> Option<i64> {
                if chars.get(*i) == Some(&'*') {
                    *i += 1;
                    let n = numbered(i);
                    let arg = printf_arg(args, base, n, next, end);
                    return Some(arg.map_or(0, |a| printf_int(a).0.clamp(i64::MIN as i128, i64::MAX as i128) as i64));
                }
                let start = *i;
                while *i < chars.len() && chars[*i].is_ascii_digit() {
                    *i += 1;
                }
                (*i > start).then(|| chars[start..*i].iter().collect::<String>().parse().unwrap_or(0))
            };
            let mut width = number(&mut i, &mut next, &mut end);
            if width.is_some_and(|w| w < 0) {
                flags.push('-');
                width = width.map(|w| -w);
            }
            let precision = if chars.get(i) == Some(&'.') {
                i += 1;
                Some(number(&mut i, &mut next, &mut end).unwrap_or(0).max(0) as usize)
            } else {
                None
            };
            let Some(&conv) = chars.get(i) else { break };
            i += 1;
            let arg = printf_arg(args, base, arg_no, &mut next, &mut end).map(String::as_str).unwrap_or("");
            let cut = |b: &[u8]| b[..b.len().min(precision.unwrap_or(usize::MAX))].to_vec();
            let body: Vec<u8> = match conv {
                's' => cut(&encode(arg)),
                // %b takes the echo escapes (\0ddd and \ddd); `\c` ends all output.
                'b' => {
                    let mut text = Vec::new();
                    stop = echo_escapes(arg, &mut text);
                    cut(&text)
                }
                'c' => encode(arg).first().map(|&b| vec![b]).unwrap_or_default(),
                'd' | 'i' | 'u' | 'o' | 'x' | 'X' => {
                    let (v, ok) = printf_int(arg);
                    let signed = matches!(conv, 'd' | 'i');
                    // Out of range: clamp and fail, as dash (strtoimax/strtoumax) does.
                    let (lo, hi) = if signed { (i64::MIN as i128, i64::MAX as i128) } else { (-(u64::MAX as i128), u64::MAX as i128) };
                    if !ok {
                        error.get_or_insert(format!("{}: invalid number", arg));
                    } else if v < lo || v > hi {
                        error.get_or_insert(format!("{}: Numerical result out of range", arg));
                    }
                    if signed {
                        printf_signed(v.clamp(lo, hi) as i64, &flags, precision)
                    } else {
                    let n = if v < lo || v > hi { u64::MAX } else { v as u64 };
                    let digits = match conv {
                        'u' => n.to_string(),
                        'o' => format!("{:o}", n),
                        'x' => format!("{:x}", n),
                        _ => format!("{:X}", n),
                    };
                    let digits = zero_extend(digits, precision);
                    match (flags.contains('#'), conv) {
                        (true, 'o') if !digits.starts_with('0') => format!("0{}", digits),
                        (true, 'x') if n != 0 => format!("0x{}", digits),
                        (true, 'X') if n != 0 => format!("0X{}", digits),
                        _ => digits,
                    }
                    }
                    .into_bytes()
                }
                'e' | 'E' | 'f' | 'F' | 'g' | 'G' => {
                    let v: f64 = arg.trim().parse().unwrap_or(0.0);
                    let s = printf_float(v.abs(), conv, precision.unwrap_or(6), flags.contains('#'));
                    let sign = if v.is_sign_negative() && v != 0.0 { "-" } else if flags.contains('+') { "+" } else if flags.contains(' ') { " " } else { "" };
                    format!("{}{}", sign, s).into_bytes()
                }
                other => {
                    error = Some(format!("%{}: invalid conversion", other));
                    return (out, error);
                }
            };
            out.extend_from_slice(&printf_pad(body, width.unwrap_or(0) as usize, &flags, conv, precision));
            if stop {
                return (out, error);
            }
        }
        // Reuse the format while arguments remain (only if it consumed some).
        if end == base || end >= args.len() {
            break;
        }
        base = end;
    }
    (out, error)
}

/// Index in `hist` of an `fc` operand: a command number, `-N` (N commands
/// back) or a prefix (the newest command starting with it). Numbers past
/// either end are clamped to the oldest or newest command (POSIX).
fn fc_index(hist: &[String], base: usize, spec: &str) -> Option<usize> {
    let last = hist.len().checked_sub(1)?;
    if let Some(back) = spec.strip_prefix('-').and_then(|n| n.parse::<usize>().ok()) {
        return Some(last.saturating_sub(back.saturating_sub(1)));
    }
    if let Ok(n) = spec.strip_prefix('+').unwrap_or(spec).parse::<usize>() {
        return Some(n.saturating_sub(base).min(last));
    }
    hist.iter().rposition(|h| h.starts_with(spec))
}

/// printf argument `n` (1-based, counted from `base`) or, without a number,
/// the next in order; `end` grows to just past the argument taken.
fn printf_arg<'a>(args: &'a [String], base: usize, n: Option<usize>, next: &mut usize, end: &mut usize) -> Option<&'a String> {
    let k = match n {
        Some(n) => base + n - 1,
        None => {
            *next += 1;
            *next - 1
        }
    };
    *end = (*end).max(k + 1);
    args.get(k)
}

/// Numeric printf operand: (value of the longest numeric prefix, whether
/// the whole operand was a number). Leading blanks are allowed; `'c` gives
/// the character code (0 with no character). The magnitude saturates just
/// above u64::MAX so callers can detect overflow.
fn printf_int(arg: &str) -> (i128, bool) {
    let a = arg.trim_start();
    if a.is_empty() {
        return (0, true);
    }
    if let Some(r) = a.strip_prefix(['\'', '"']) {
        return (r.chars().next().map_or(0, |c| c as i128), true);
    }
    let (neg, rest) = match a.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, a.strip_prefix('+').unwrap_or(a)),
    };
    let (radix, body) = if let Some(h) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
        (16, h)
    } else if rest.len() > 1 && rest.starts_with('0') {
        (8, &rest[1..])
    } else {
        (10, rest)
    };
    let n = body.chars().take_while(|c| c.is_digit(radix)).count();
    let v = if n == 0 { 0 } else { u64::from_str_radix(&body[..n], radix).map_or(u64::MAX as i128 + 1, i128::from) };
    let ok = n == body.len() && (n > 0 || radix == 8);
    (if neg { -v } else { v }, ok)
}

fn zero_extend(digits: String, precision: Option<usize>) -> String {
    match precision {
        Some(p) if digits.len() < p => format!("{}{}", "0".repeat(p - digits.len()), digits),
        _ => digits,
    }
}

fn printf_signed(n: i64, flags: &str, precision: Option<usize>) -> String {
    let digits = zero_extend(n.unsigned_abs().to_string(), precision);
    let sign = if n < 0 { "-" } else if flags.contains('+') { "+" } else if flags.contains(' ') { " " } else { "" };
    format!("{}{}", sign, digits)
}

/// C-style float text for a non-negative value.
fn printf_float(v: f64, conv: char, precision: usize, alt: bool) -> String {
    let exp_form = |p: usize| {
        let s = format!("{:.*e}", p, v);
        let (mant, exp) = s.split_once('e').unwrap();
        let exp: i32 = exp.parse().unwrap();
        format!("{}e{}{:02}", mant, if exp < 0 { '-' } else { '+' }, exp.abs())
    };
    let s = match conv.to_ascii_lowercase() {
        'f' if alt && precision == 0 => format!("{:.0}.", v),
        'f' => format!("{:.*}", precision, v),
        'e' => exp_form(precision),
        _ => {
            let p = precision.max(1);
            let exp = if v == 0.0 { 0 } else { v.log10().floor() as i32 };
            let s = if exp < -4 || exp >= p as i32 {
                exp_form(p - 1)
            } else {
                format!("{:.*}", (p as i32 - 1 - exp).max(0) as usize, v)
            };
            // %g drops trailing zeros (and a trailing point) from the fraction.
            let (num, exp_part) = match s.split_once('e') {
                Some((n, e)) => (n.to_string(), format!("e{}", e)),
                None => (s.clone(), String::new()),
            };
            // `#` keeps them.
            let num = if num.contains('.') && !alt { num.trim_end_matches('0').trim_end_matches('.').to_string() } else { num };
            format!("{}{}", num, exp_part)
        }
    };
    if conv.is_ascii_uppercase() { s.to_uppercase() } else { s }
}

fn printf_pad(mut body: Vec<u8>, width: usize, flags: &str, conv: char, precision: Option<usize>) -> Vec<u8> {
    if body.len() >= width {
        return body;
    }
    let fill = width - body.len();
    if flags.contains('-') {
        body.resize(width, b' ');
        return body;
    }
    let numeric = "diouxXeEfFgG".contains(conv);
    // `0` pads after the sign; ignored for integers with a precision.
    let zero = flags.contains('0') && numeric && !(precision.is_some() && "diouxX".contains(conv));
    let at = if zero {
        body.iter().take_while(|c| b"+- ".contains(c)).count()
            + if body.starts_with(b"0x") || body.starts_with(b"0X") { 2 } else { 0 }
    } else {
        0
    };
    body.splice(at..at, std::iter::repeat_n(if zero { b'0' } else { b' ' }, fill));
    body
}

// ---------- glob modifiers (spec §4) ----------

#[derive(Clone)]
enum Cond {
    File,
    Dir,
    Link,
    Exec,
    Fifo,
    Socket,
    Empty,
    Readable,
    Writable,
    Owner(String),
    Compare { kind: CompareKind, op: Op, value: f64 },
}

#[derive(Clone, Copy)]
enum CompareKind {
    Size,
    Age,
}

#[derive(Clone, Copy)]
enum Op {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
}

#[derive(Clone)]
enum Node {
    Atom(Cond),
    Not(Box<Node>),
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
}

struct ModParser {
    toks: Vec<String>,
    pos: usize,
}

impl ModParser {
    fn new(src: &str) -> Self {
        let mut toks = Vec::new();
        let mut word = String::new();
        for c in src.chars() {
            if c.is_whitespace() {
                if !word.is_empty() {
                    toks.push(std::mem::take(&mut word));
                }
            } else if "!&|()><".contains(c) {
                if !word.is_empty() {
                    toks.push(std::mem::take(&mut word));
                }
                toks.push(c.to_string());
            } else {
                word.push(c);
            }
        }
        if !word.is_empty() {
            toks.push(word);
        }
        ModParser { toks, pos: 0 }
    }

    fn peek(&self) -> Option<&str> {
        self.toks.get(self.pos).map(String::as_str)
    }

    fn take(&mut self) -> Option<String> {
        let t = self.toks.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn parse_or(&mut self) -> Result<Node, String> {
        let mut left = self.parse_and()?;
        while self.peek() == Some("|") {
            self.pos += 1;
            let right = self.parse_and()?;
            left = Node::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Node, String> {
        let mut left = self.parse_not()?;
        while self.peek() == Some("&") {
            self.pos += 1;
            let right = self.parse_not()?;
            left = Node::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Node, String> {
        if self.peek() == Some("!") {
            self.pos += 1;
            return Ok(Node::Not(Box::new(self.parse_not()?)));
        }
        if self.peek() == Some("(") {
            self.pos += 1;
            let node = self.parse_or()?;
            if self.peek() != Some(")") {
                return Err("unclosed '(' in glob condition".into());
            }
            self.pos += 1;
            return Ok(node);
        }
        self.parse_atom()
    }

    fn parse_atom(&mut self) -> Result<Node, String> {
        let tok = self.take().ok_or_else(|| "missing glob condition".to_string())?;
        let cond = match tok.as_str() {
            "file" => Cond::File,
            "dir" => Cond::Dir,
            "link" => Cond::Link,
            "exec" => Cond::Exec,
            "fifo" => Cond::Fifo,
            "socket" => Cond::Socket,
            "empty" => Cond::Empty,
            "readable" => Cond::Readable,
            "writable" => Cond::Writable,
            "owner:" => Cond::Owner(self.take().ok_or("owner: needs a name")?),
            "size" | "age" => {
                let kind = if tok == "size" { CompareKind::Size } else { CompareKind::Age };
                let op = match self.take().as_deref() {
                    Some("<") => Op::Lt,
                    Some("<=") => Op::Le,
                    Some(">") => Op::Gt,
                    Some(">=") => Op::Ge,
                    Some("=") => Op::Eq,
                    other => return Err(format!("bad comparison operator {:?}", other)),
                };
                let raw = self.take().ok_or("comparison needs a value")?;
                let value = parse_compare_value(&raw, kind)?;
                Cond::Compare { kind, op, value }
            }
            other => return Err(format!("unknown glob condition '{}'", other)),
        };
        Ok(Node::Atom(cond))
    }
}

fn parse_compare_value(raw: &str, kind: CompareKind) -> Result<f64, String> {
    let split = raw.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(raw.len());
    let num: f64 = raw[..split].parse().map_err(|_| format!("bad number '{}'", raw))?;
    let unit = &raw[split..];
    let mult = match kind {
        CompareKind::Size => match unit {
            "B" | "" => 1.0,
            "KiB" => 1024.0,
            "MiB" => 1024.0 * 1024.0,
            "GiB" => 1024.0_f64.powi(3),
            "TiB" => 1024.0_f64.powi(4),
            "KB" => 1_000.0,
            "MB" => 1_000_000.0,
            "GB" => 1_000_000_000.0,
            "TB" => 1_000_000_000_000.0,
            _ => return Err(format!("unknown size unit '{}' (use B/KiB/MiB/... or KB/MB/...)", unit)),
        },
        CompareKind::Age => match unit {
            "s" => 1.0,
            "min" => 60.0,
            "h" => 3600.0,
            "d" => 86_400.0,
            "w" => 604_800.0,
            _ => return Err(format!("unknown age unit '{}' (use s/min/h/d/w)", unit)),
        },
    };
    Ok(num * mult)
}

fn compare(op: Op, actual: f64, expected: f64) -> bool {
    match op {
        Op::Lt => actual < expected,
        Op::Le => actual <= expected,
        Op::Gt => actual > expected,
        Op::Ge => actual >= expected,
        Op::Eq => (actual - expected).abs() < f64::EPSILON,
    }
}

fn uid_of(name: &str) -> Option<u32> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        if fields.next() == Some(name) {
            fields.next()?.parse().ok()
        } else {
            None
        }
    })
}

fn eval_node(node: &Node, path: &str) -> bool {
    match node {
        Node::Not(inner) => !eval_node(inner, path),
        Node::And(a, b) => eval_node(a, path) && eval_node(b, path),
        Node::Or(a, b) => eval_node(a, path) || eval_node(b, path),
        Node::Atom(cond) => {
            let Ok(meta) = std::fs::symlink_metadata(&*os(path)) else { return false };
            let ft = meta.file_type();
            match cond {
                Cond::File => ft.is_file() && !ft.is_symlink(),
                Cond::Dir => ft.is_dir() && !ft.is_symlink(),
                Cond::Link => ft.is_symlink(),
                Cond::Exec => ft.is_file() && meta.permissions().mode() & 0o111 != 0,
                Cond::Fifo => ft.is_fifo(),
                Cond::Socket => ft.is_socket(),
                Cond::Empty => {
                    if ft.is_dir() {
                        std::fs::read_dir(&*os(path)).map(|mut d| d.next().is_none()).unwrap_or(false)
                    } else {
                        meta.len() == 0
                    }
                }
                Cond::Readable => meta.permissions().mode() & 0o444 != 0,
                Cond::Writable => meta.permissions().mode() & 0o222 != 0,
                Cond::Owner(name) => uid_of(name).is_some_and(|uid| uid == meta.uid()),
                Cond::Compare { kind, op, value } => {
                    let actual = match kind {
                        CompareKind::Size => meta.len() as f64,
                        CompareKind::Age => {
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs() as f64)
                                .unwrap_or(0.0);
                            now - meta.mtime() as f64
                        }
                    };
                    compare(*op, actual, *value)
                }
            }
        }
    }
}

fn glob_candidates(pattern: &str, dotfiles: bool) -> Vec<String> {
    let (dir, base) = match pattern.rfind('/') {
        Some(i) => (&pattern[..i + 1], &pattern[i + 1..]),
        None => ("", pattern),
    };
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&*os(if dir.is_empty() { "." } else { dir })) {
        for entry in entries.flatten() {
            let name = from_os(&entry.file_name());
            if name == "." || name == ".." {
                continue;
            }
            if name.starts_with('.') && !dotfiles && !base.starts_with('.') {
                continue;
            }
            if glob_match(base, &name) {
                out.push(format!("{}{}", dir, name));
            }
        }
    }
    out
}

fn glob_modifier_parts(raw: &str, quoted: QuoteKind) -> Option<(&str, &str)> {
    if quoted == QuoteKind::Single || quoted == QuoteKind::Double || !raw.ends_with(')') {
        return None;
    }
    let open = raw.find('(')?;
    let pattern = &raw[..open];
    if !contains_glob(pattern) || pattern.contains(['\'', '"', '\\']) {
        return None;
    }
    Some((pattern, &raw[open + 1..raw.len() - 1]))
}

fn glob_modified(pattern: &str, mods: &str) -> Result<Vec<String>, String> {
    let segments: Vec<&str> = mods.split(';').collect();
    let op_keywords = ["dotfiles", "sort", "take", "nomatch"];
    let (cond_src, op_srcs): (&str, &[&str]) = if segments.first().is_some_and(|s| {
        s.trim().split_whitespace().next().is_some_and(|w| op_keywords.contains(&w))
    }) {
        ("", &segments)
    } else if segments.is_empty() || segments[0].trim().is_empty() {
        ("", &segments[1..])
    } else {
        (segments[0], &segments[1..])
    };

    let mut dotfiles = false;
    let mut nomatch_empty = false;
    let mut sorts: Vec<(char, bool)> = Vec::new(); // ('a'|'s'|'n', descending)
    let mut takes: Vec<(usize, usize)> = Vec::new();
    for op in op_srcs {
        let mut words = op.split_whitespace();
        match words.next() {
            Some("dotfiles") => dotfiles = true,
            Some("nomatch:") if words.next() == Some("empty") => nomatch_empty = true,
            Some("sort") => match words.next() {
                Some(key) => {
                    let (desc, key) = match key.strip_prefix('-') {
                        Some(k) => (true, k),
                        None => (false, key),
                    };
                    let k = match key {
                        "age" => 'a',
                        "size" => 's',
                        "name" => 'n',
                        other => return Err(format!("unknown sort key '{}'", other)),
                    };
                    sorts.push((k, desc));
                }
                None => return Err("sort needs a key".into()),
            },
            Some("take") => {
                let spec = words.next().ok_or("take needs a count")?;
                let range: Vec<&str> = spec.split("..").collect();
                let (lo, hi) = match range.as_slice() {
                    [n] => (1, n.parse::<usize>().map_err(|_| "bad take count")?),
                    [a, b] => (
                        a.parse::<usize>().map_err(|_| "bad take start")?,
                        b.parse::<usize>().map_err(|_| "bad take end")?,
                    ),
                    _ => return Err("bad take range".into()),
                };
                takes.push((lo, hi));
            }
            Some("") | None => {}
            Some(other) => return Err(format!("unknown glob operation '{}'", other)),
        }
    }

    let mut paths = glob_candidates(pattern, dotfiles);
    if !cond_src.trim().is_empty() {
        let mut parser = ModParser::new(cond_src);
        let node = parser.parse_or()?;
        if parser.pos != parser.toks.len() {
            return Err(format!("unexpected token '{}' in glob condition", parser.toks[parser.pos]));
        }
        paths.retain(|p| eval_node(&node, p));
    }
    for (key, desc) in sorts {
        paths.sort_by(|a, b| {
            let ord = match key {
                'n' => a.cmp(b),
                's' => {
                    let sa = std::fs::metadata(&*os(a)).map(|m| m.len()).unwrap_or(0);
                    let sb = std::fs::metadata(&*os(b)).map(|m| m.len()).unwrap_or(0);
                    sa.cmp(&sb)
                }
                _ => {
                    // sort age: newest first; -age: oldest first.
                    let ma = std::fs::metadata(&*os(a)).and_then(|m| m.modified()).ok();
                    let mb = std::fs::metadata(&*os(b)).and_then(|m| m.modified()).ok();
                    mb.cmp(&ma)
                }
            };
            if desc { ord.reverse() } else { ord }
        });
    }
    for (lo, hi) in takes {
        if lo == 0 || lo > hi {
            paths.clear();
        } else {
            paths = paths.into_iter().skip(lo - 1).take(hi - lo + 1).collect();
        }
    }
    if paths.is_empty() && !nomatch_empty {
        return Err(format!("{}: no match", pattern));
    }
    Ok(paths)
}

/// Whether `s` has an unescaped `*`, `?` or a complete `[...]` expression.
/// A lone `[` (the test command) is not a pattern, so no directory is read.
fn contains_glob(s: &str) -> bool {
    if !s.contains(['*', '?', '[']) {
        return false;
    }
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 1,
            '*' | '?' => return true,
            '[' if bracket(&chars[i..], '\0').is_some() => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

/// Pathname expansion. Every `/`-separated component may hold glob syntax;
/// `\x` is a literal x. Returns no paths when nothing matches.
pub(crate) fn glob_expand(pattern: &str) -> Vec<String> {
    let absolute = pattern.starts_with('/');
    let mut paths = vec![if absolute { "/".to_string() } else { String::new() }];
    let components: Vec<&str> = pattern.split('/').filter(|c| !c.is_empty()).collect();
    for (idx, comp) in components.iter().enumerate() {
        let last = idx + 1 == components.len();
        let mut next = Vec::new();
        for base in &paths {
            if !contains_glob(comp) {
                let path = format!("{}{}", base, unescape_glob(comp));
                if last || std::path::Path::new(&*os(&path)).is_dir() {
                    next.push(path);
                }
                continue;
            }
            let dir = if base.is_empty() { "." } else { base.as_str() };
            let Ok(entries) = std::fs::read_dir(&*os(dir)) else { continue };
            let mut names: Vec<String> = entries
                .flatten()
                .map(|e| from_os(&e.file_name()))
                .filter(|n| !n.starts_with('.') || comp.starts_with('.') || comp.starts_with("\\."))
                .filter(|n| glob_match(comp, n))
                .collect();
            names.sort();
            for n in names {
                let path = format!("{}{}", base, n);
                if last || std::path::Path::new(&*os(&path)).is_dir() {
                    next.push(path);
                }
            }
        }
        paths = next.into_iter().map(|p| if idx + 1 < components.len() { format!("{}/", p) } else { p }).collect();
        if paths.is_empty() {
            return Vec::new();
        }
    }
    if pattern.ends_with('/') {
        paths = paths.into_iter().map(|p| format!("{}/", p)).collect();
    }
    paths
}

/// Characters a quoted part escapes with `\` in a pattern, including the
/// ones special only inside brackets: a quoted `-` in `[C\-D]` is literal.
fn pattern_special(c: char) -> bool {
    matches!(c, '*' | '?' | '[' | ']' | '\\' | '-' | '!' | '^' | ':')
}

fn unescape_glob(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            out.extend(chars.next());
        } else {
            out.push(c);
        }
    }
    out
}

pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    fn m(p: &[char], t: &[char]) -> bool {
        if p.is_empty() {
            return t.is_empty();
        }
        match p[0] {
            '*' => m(&p[1..], t) || (!t.is_empty() && m(p, &t[1..])),
            '?' => !t.is_empty() && m(&p[1..], &t[1..]),
            '\\' if p.len() > 1 => !t.is_empty() && p[1] == t[0] && m(&p[2..], &t[1..]),
            '[' if !t.is_empty() => match bracket(p, t[0]) {
                Some((hit, len)) => hit && m(&p[len..], &t[1..]),
                None => t[0] == '[' && m(&p[1..], &t[1..]),
            },
            c => !t.is_empty() && c == t[0] && m(&p[1..], &t[1..]),
        }
    }
    m(&pattern.chars().collect::<Vec<_>>(), &text.chars().collect::<Vec<_>>())
}

/// A bracket expression at the start of `p`: whether `c` matches and how
/// many pattern chars it used, or None when `[` is not a valid expression.
/// Handles `!`/`^`, a leading `]`, ranges, `\x` and `[:class:]`.
fn bracket(p: &[char], c: char) -> Option<(bool, usize)> {
    let mut i = 1;
    let neg = matches!(p.get(1), Some('!' | '^'));
    if neg {
        i += 1;
    }
    let mut hit = false;
    let mut first = true;
    loop {
        let ch = *p.get(i)?;
        if ch == ']' && !first {
            return Some((hit != neg, i + 1));
        }
        first = false;
        if ch == '[' && p.get(i + 1) == Some(&':') {
            let close = (i + 2..p.len().saturating_sub(1)).find(|&k| p[k] == ':' && p[k + 1] == ']')?;
            let class: String = p[i + 2..close].iter().collect();
            hit |= match class.as_str() {
                "alpha" => c.is_alphabetic(),
                "digit" => c.is_ascii_digit(),
                "alnum" => c.is_alphanumeric(),
                "upper" => c.is_uppercase(),
                "lower" => c.is_lowercase(),
                "space" => c.is_whitespace(),
                "blank" => c == ' ' || c == '\t',
                "punct" => c.is_ascii_punctuation(),
                "print" => !c.is_control(),
                "graph" => !c.is_control() && !c.is_whitespace(),
                "cntrl" => c.is_control(),
                "xdigit" => c.is_ascii_hexdigit(),
                _ => false,
            };
            i = close + 2;
            continue;
        }
        let (lo, after) = if ch == '\\' && i + 1 < p.len() { (p[i + 1], i + 2) } else { (ch, i + 1) };
        i = after;
        if p.get(i) == Some(&'-') && p.get(i + 1).is_some_and(|&h| h != ']') {
            let (hi, after) = if p[i + 1] == '\\' && i + 2 < p.len() { (p[i + 2], i + 3) } else { (p[i + 1], i + 2) };
            hit |= lo <= c && c <= hi;
            i = after;
        } else {
            hit |= lo == c;
        }
    }
}

/// POSIX `test`: up to four arguments follow the fixed argument-count rules;
/// longer expressions use `!`, `-a` (binds tighter), `-o` and parentheses.
fn test_expr(args: &[String]) -> Result<bool, String> {
    let a: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    match a.as_slice() {
        [] => Ok(false),
        [x] => Ok(!x.is_empty()),
        ["!", x] => Ok(x.is_empty()),
        [op, x] if is_test_unary(op) => test_unary(op, x),
        [_, _] => Err(format!("{}: unary operator expected", a[0])),
        [x, op, y] if is_test_binary(op) => test_binary(x, op, y),
        // Three arguments: `-a`/`-o` in the middle are binary too (`[ -z -a -a ]`).
        [x, "-a", y] => Ok(!x.is_empty() && !y.is_empty()),
        [x, "-o", y] => Ok(!x.is_empty() || !y.is_empty()),
        ["!", x, y] => test_expr(&[x.to_string(), y.to_string()]).map(|v| !v),
        ["(", x, ")"] => Ok(!x.is_empty()),
        ["!", ..] if a.len() == 4 => test_expr(&args[1..]).map(|v| !v),
        ["(", x, y, ")"] => test_expr(&[x.to_string(), y.to_string()]),
        _ => {
            let mut p = TestParser { a: &a, pos: 0 };
            let v = p.or()?;
            if p.pos != a.len() {
                return Err(format!("{}: unexpected argument", a[p.pos]));
            }
            Ok(v)
        }
    }
}

struct TestParser<'a> {
    a: &'a [&'a str],
    pos: usize,
}

impl<'a> TestParser<'a> {
    fn peek(&self, k: usize) -> Option<&'a str> {
        self.a.get(self.pos + k).copied()
    }
    fn or(&mut self) -> Result<bool, String> {
        let mut v = self.and()?;
        while self.peek(0) == Some("-o") {
            self.pos += 1;
            v |= self.and()?;
        }
        Ok(v)
    }
    fn and(&mut self) -> Result<bool, String> {
        let mut v = self.not()?;
        while self.peek(0) == Some("-a") {
            self.pos += 1;
            v &= self.not()?;
        }
        Ok(v)
    }
    fn not(&mut self) -> Result<bool, String> {
        if self.peek(0) == Some("!") && self.peek(1).is_some() {
            self.pos += 1;
            return Ok(!self.not()?);
        }
        self.primary()
    }
    fn primary(&mut self) -> Result<bool, String> {
        let Some(first) = self.peek(0) else {
            return Err("argument expected".into());
        };
        if let (Some(op), Some(y)) = (self.peek(1), self.peek(2)) {
            if is_test_binary(op) {
                self.pos += 3;
                return test_binary(first, op, y);
            }
        }
        if first == "(" {
            self.pos += 1;
            let v = self.or()?;
            if self.peek(0) != Some(")") {
                return Err("')' expected".into());
            }
            self.pos += 1;
            return Ok(v);
        }
        if let (true, Some(x)) = (is_test_unary(first), self.peek(1)) {
            self.pos += 2;
            return test_unary(first, x);
        }
        self.pos += 1;
        Ok(!first.is_empty())
    }
}

fn is_test_unary(op: &str) -> bool {
    matches!(op, "-a" | "-b" | "-c" | "-d" | "-e" | "-f" | "-g" | "-h" | "-L" | "-n" | "-p" | "-r" | "-S" | "-s" | "-t" | "-u" | "-w" | "-x" | "-z")
}

fn is_test_binary(op: &str) -> bool {
    matches!(op, "=" | "!=" | "<" | ">" | "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" | "-nt" | "-ot" | "-ef")
}

fn test_unary(op: &str, x: &str) -> Result<bool, String> {
    let meta = || std::fs::metadata(&*os(x)).ok();
    let mode = || meta().map_or(0, |m| m.mode());
    let can = |how: i32| {
        let Ok(path) = std::ffi::CString::new(encode(x)) else { return false };
        unsafe { access(path.as_ptr() as *const u8, how) == 0 }
    };
    Ok(match op {
        "-n" => !x.is_empty(),
        "-z" => x.is_empty(),
        // `-a file`: not POSIX (unspecified), but as in ksh, bash and zsh.
        "-a" | "-e" => meta().is_some(),
        "-f" => meta().is_some_and(|m| m.is_file()),
        "-d" => meta().is_some_and(|m| m.is_dir()),
        "-b" => meta().is_some_and(|m| m.file_type().is_block_device()),
        "-c" => meta().is_some_and(|m| m.file_type().is_char_device()),
        "-p" => meta().is_some_and(|m| m.file_type().is_fifo()),
        "-S" => meta().is_some_and(|m| m.file_type().is_socket()),
        "-h" | "-L" => std::fs::symlink_metadata(&*os(x)).is_ok_and(|m| m.file_type().is_symlink()),
        "-s" => meta().is_some_and(|m| m.len() > 0),
        "-g" => mode() & 0o2000 != 0,
        "-u" => mode() & 0o4000 != 0,
        "-r" => can(4),
        "-w" => can(2),
        "-x" => can(1),
        "-t" => {
            let fd: i32 = x.trim().parse().map_err(|_| format!("{}: bad number", x))?;
            unsafe { isatty(fd) == 1 }
        }
        _ => unreachable!(),
    })
}

fn test_binary(x: &str, op: &str, y: &str) -> Result<bool, String> {
    let int = |s: &str| s.trim().parse::<i64>().map_err(|_| format!("{}: integer expression expected", s));
    let mtime = |p: &str| std::fs::metadata(&*os(p)).and_then(|m| m.modified()).ok();
    Ok(match op {
        "=" => x == y,
        "!=" => x != y,
        "<" => encode(x) < encode(y),
        ">" => encode(x) > encode(y),
        "-eq" => int(x)? == int(y)?,
        "-ne" => int(x)? != int(y)?,
        "-lt" => int(x)? < int(y)?,
        "-le" => int(x)? <= int(y)?,
        "-gt" => int(x)? > int(y)?,
        "-ge" => int(x)? >= int(y)?,
        "-nt" => match (mtime(x), mtime(y)) {
            (Some(a), Some(b)) => a > b,
            (Some(_), None) => true,
            _ => false,
        },
        "-ot" => match (mtime(x), mtime(y)) {
            (Some(a), Some(b)) => a < b,
            (None, Some(_)) => true,
            _ => false,
        },
        "-ef" => match (std::fs::metadata(&*os(x)), std::fs::metadata(&*os(y))) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        },
        _ => unreachable!(),
    })
}

/// POSIX arithmetic: C integer operators by precedence, assignment
/// operators, `?:`, decimal/octal/hex constants. The text has already been
/// through parameter expansion and command substitution.
struct Arith<'a> {
    chars: Vec<char>,
    pos: usize,
    shell: &'a mut Shell,
    /// Nesting of variable values evaluated as expressions.
    depth: u8,
}

type ArithResult = Result<i64, String>;

const ARITH_BINARY: &[(&str, u8)] = &[
    ("||", 1), ("&&", 2), ("==", 6), ("!=", 6), ("<=", 7), (">=", 7), ("<<", 8), (">>", 8),
    ("|", 3), ("^", 4), ("&", 5), ("<", 7), (">", 7), ("+", 9), ("-", 9), ("*", 10), ("/", 10), ("%", 10),
];

const ARITH_ASSIGN: &[&str] = &["<<=", ">>=", "+=", "-=", "*=", "/=", "%=", "&=", "^=", "|=", "="];

impl Arith<'_> {
    fn skip_ws(&mut self) {
        while self.chars.get(self.pos).is_some_and(|c| c.is_whitespace()) {
            self.pos += 1;
        }
    }

    fn at(&mut self, s: &str) -> bool {
        self.skip_ws();
        s.chars().enumerate().all(|(k, c)| self.chars.get(self.pos + k) == Some(&c))
    }

    fn name(&mut self) -> Option<String> {
        self.skip_ws();
        if !self.chars.get(self.pos).is_some_and(|&c| is_name_start(c)) {
            return None;
        }
        let start = self.pos;
        while self.chars.get(self.pos).is_some_and(|&c| is_name_char(c)) {
            self.pos += 1;
        }
        Some(self.chars[start..self.pos].iter().collect())
    }

    fn assign(&mut self) -> ArithResult {
        let start = self.pos;
        if let Some(name) = self.name() {
            self.skip_ws();
            let maybe_op = self.chars.get(self.pos).is_some_and(|c| "=+-*/%<>&^|".contains(*c));
            if let Some(op) = ARITH_ASSIGN.iter().filter(|_| maybe_op).find(|op| self.at(op) && !(**op == "=" && self.at("=="))) {
                self.pos += op.len();
                let rhs = self.assign()?;
                let v = if *op == "=" { rhs } else { apply_binary(&op[..op.len() - 1], self.var(&name)?, rhs)? };
                self.shell.set_var(&name, v.to_string());
                return Ok(v);
            }
        }
        self.pos = start;
        self.ternary()
    }

    fn ternary(&mut self) -> ArithResult {
        let cond = self.binary(1)?;
        if !self.at("?") {
            return Ok(cond);
        }
        self.pos += 1;
        // ponytail: both branches are evaluated, so an assignment in the
        // branch not taken still happens.
        let a = self.assign()?;
        if !self.at(":") {
            return Err("expected ':' in arithmetic".into());
        }
        self.pos += 1;
        let b = self.assign()?;
        Ok(if cond != 0 { a } else { b })
    }

    fn binary(&mut self, min_prec: u8) -> ArithResult {
        let mut lhs = self.unary()?;
        loop {
            self.skip_ws();
            if !self.chars.get(self.pos).is_some_and(|c| "|&=!<>^+-*/%".contains(*c)) {
                return Ok(lhs);
            }
            let Some(&(op, prec)) = ARITH_BINARY.iter().find(|(op, _)| self.at(op)) else {
                return Ok(lhs);
            };
            // `a += 1` style operators belong to assign(), not here.
            if prec < min_prec || (op.len() == 1 && self.chars.get(self.pos + 1) == Some(&'=') && op != "<" && op != ">") {
                return Ok(lhs);
            }
            self.pos += op.len();
            let rhs = self.binary(prec + 1)?;
            lhs = apply_binary(op, lhs, rhs)?;
        }
    }

    fn unary(&mut self) -> ArithResult {
        self.skip_ws();
        match self.chars.get(self.pos) {
            Some('-') => { self.pos += 1; Ok(self.unary()?.wrapping_neg()) }
            Some('+') => { self.pos += 1; self.unary() }
            Some('!') => { self.pos += 1; Ok((self.unary()? == 0) as i64) }
            Some('~') => { self.pos += 1; Ok(!self.unary()?) }
            _ => self.primary(),
        }
    }

    fn primary(&mut self) -> ArithResult {
        if self.at("(") {
            self.pos += 1;
            let v = self.assign()?;
            if !self.at(")") {
                return Err("expected ')' in arithmetic".into());
            }
            self.pos += 1;
            return Ok(v);
        }
        if let Some(name) = self.name() {
            return self.var(&name);
        }
        let start = self.pos;
        while self.chars.get(self.pos).is_some_and(|c| c.is_ascii_alphanumeric()) {
            self.pos += 1;
        }
        let text: String = self.chars[start..self.pos].iter().collect();
        parse_arith_number(&text).ok_or_else(|| {
            if text.is_empty() { "arithmetic syntax error".to_string() } else { format!("{}: invalid number", text) }
        })
    }

    fn var(&mut self, name: &str) -> ArithResult {
        let Some(v) = self.shell.var(name) else {
            // POSIX `set -u` covers names in arithmetic too (dash differs).
            return if self.shell.opts.nounset { Err(format!("{}: unbound variable", name)) } else { Ok(0) };
        };
        let t = v.trim();
        if t.is_empty() {
            return Ok(0);
        }
        if let Some(n) = parse_arith_number(t) {
            return Ok(n);
        }
        // Like bash and ksh, a value that is not a number is evaluated as an
        // expression (`x=y y=3`: `$((x))` is 3). A value naming an unset
        // variable stays an error, as in dash.
        let bad = || format!("{}: invalid number '{}'", name, v);
        if self.depth >= 32 || (valid_name(t) && self.shell.var(t).is_none()) {
            return Err(bad());
        }
        eval_arith_nested(t, self.shell, self.depth + 1).map_err(|_| bad())
    }
}

/// An ISO C integer constant: decimal, octal (`0`) or hex (`0x`), with an
/// optional sign for variable values. Out-of-range values saturate, as with
/// dash's `strtoimax`.
fn parse_arith_number(text: &str) -> Option<i64> {
    let (neg, t) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let (digits, radix) = if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        (h, 16)
    } else if t.len() > 1 && t.starts_with('0') {
        (&t[1..], 8)
    } else {
        (t, 10)
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    let mag = u64::from_str_radix(digits, radix).unwrap_or(u64::MAX);
    Some(match (neg, i64::try_from(mag)) {
        (false, Ok(n)) => n,
        (false, Err(_)) => i64::MAX,
        (true, Ok(n)) => -n,
        (true, Err(_)) => i64::MIN,
    })
}

fn apply_binary(op: &str, a: i64, b: i64) -> ArithResult {
    Ok(match op {
        "||" => (a != 0 || b != 0) as i64,
        "&&" => (a != 0 && b != 0) as i64,
        "|" => a | b,
        "^" => a ^ b,
        "&" => a & b,
        "==" => (a == b) as i64,
        "!=" => (a != b) as i64,
        "<" => (a < b) as i64,
        "<=" => (a <= b) as i64,
        ">" => (a > b) as i64,
        ">=" => (a >= b) as i64,
        "<<" => a.wrapping_shl(b as u32),
        ">>" => a.wrapping_shr(b as u32),
        "+" => a.wrapping_add(b),
        "-" => a.wrapping_sub(b),
        "*" => a.wrapping_mul(b),
        "/" | "%" if b == 0 => return Err("division by zero".into()),
        "/" | "%" if a == i64::MIN && b == -1 => return Err("division overflow".into()),
        "/" => a.wrapping_div(b),
        "%" => a.wrapping_rem(b),
        _ => unreachable!("unknown arithmetic operator {}", op),
    })
}

fn eval_arith(expr: &str, shell: &mut Shell) -> ArithResult {
    eval_arith_nested(expr, shell, 0)
}

fn eval_arith_nested(expr: &str, shell: &mut Shell, depth: u8) -> ArithResult {
    let mut a = Arith { chars: expr.chars().collect(), pos: 0, shell, depth };
    let v = a.assign()?;
    a.skip_ws();
    if a.pos < a.chars.len() {
        return Err(format!("arithmetic syntax error near '{}'", a.chars[a.pos..].iter().collect::<String>()));
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_escape_and_printf() {
        assert_eq!(expand_escapes("a\\nb"), "a\nb");
        let mut out = Vec::new();
        assert!(!echo_escapes("\\03777\\0400\\18\\8\\", &mut out));
        assert_eq!(out, b"\xff7\x00\x018\\8\\");
        assert!(echo_escapes("ab\\cde", &mut out));
        assert!(out.ends_with(b"ab"));
        assert_eq!(printf_format("%s-%d\n", &["x".into(), "3".into()]).0, b"x-3\n");
    }

    #[test]
    fn glob_matching() {
        assert!(glob_match("*.rs", "main.rs"));
        assert!(!glob_match("*.rs", "main.txt"));
        assert!(glob_match("a?c", "abc"));
        assert!(glob_match("[a-c]bc", "bbc"));
    }

    #[test]
    fn arithmetic() {
        let mut shell = Shell::default();
        assert_eq!(eval_arith("1+2*3", &mut shell), Ok(7));
        assert_eq!(eval_arith("(1+2)*3", &mut shell), Ok(9));
        assert_eq!(eval_arith("1 << 3 | 1", &mut shell), Ok(9));
        assert_eq!(eval_arith("x += 2", &mut shell), Ok(2));
        assert_eq!(eval_arith("x *= 3", &mut shell), Ok(6));
        assert_eq!(eval_arith("x > 6 ? 0x10 : 010", &mut shell), Ok(8));
        assert_eq!(eval_arith("x >= 6 ? 0x10 : 010", &mut shell), Ok(16));
        assert_eq!(eval_arith("!0 + ~0 + -(2)", &mut shell), Ok(-2));
        assert_eq!(eval_arith("1 == 1 && 2 != 3 || 0", &mut shell), Ok(1));
        assert_eq!(eval_arith("x <= 6", &mut shell), Ok(1));
        assert!(eval_arith("1 / 0", &mut shell).is_err());
        assert!(eval_arith("1 +", &mut shell).is_err());
        assert!(eval_arith("09", &mut shell).is_err());
        assert_eq!(eval_arith("0x1F + 010", &mut shell), Ok(39));
        assert_eq!(eval_arith("9223372036854775808", &mut shell), Ok(i64::MAX));
        assert!(eval_arith("(-9223372036854775807 - 1) / -1", &mut shell).is_err());
        shell.set_var("y", "x + 1");
        shell.set_var("z", "y");
        assert_eq!(eval_arith("z * 2", &mut shell), Ok(14));
        shell.set_var("z", "unset_name");
        assert!(eval_arith("z", &mut shell).is_err());
        shell.set_var("z", "z");
        assert!(eval_arith("z", &mut shell).is_err());
    }

    #[test]
    fn field_splitting() {
        let pieces = vec![Piece::expansion("a b".into()), Piece::literal("c".into())];
        let fields = split_fields(&pieces, " \t\n");
        assert_eq!(fields.iter().map(|f| f.text.as_str()).collect::<Vec<_>>(), vec!["a", "bc"]);
    }
}

/// `${v%p}`, `${v%%p}`, `${v#p}`, `${v##p}`: remove the shortest/longest
/// suffix or prefix matching the glob `pattern`.
fn trim_pattern(value: &str, pattern: &str, op: &str) -> String {
    let cuts: Vec<usize> = value.char_indices().map(|(i, _)| i).chain([value.len()]).collect();
    let found = match op {
        "#" => cuts.iter().find(|&&i| glob_match(pattern, &value[..i])).map(|&i| value[i..].to_string()),
        "##" => cuts.iter().rev().find(|&&i| glob_match(pattern, &value[..i])).map(|&i| value[i..].to_string()),
        "%" => cuts.iter().rev().find(|&&i| glob_match(pattern, &value[i..])).map(|&i| value[..i].to_string()),
        _ => cuts.iter().find(|&&i| glob_match(pattern, &value[i..])).map(|&i| value[..i].to_string()),
    };
    found.unwrap_or_else(|| value.to_string())
}

/// Home directory of `user` from /etc/passwd, for `~user`.
fn home_of(user: &str) -> Option<String> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let f: Vec<&str> = line.split(':').collect();
        (f.len() > 5 && f[0] == user).then(|| f[5].to_string())
    })
}

/// Resolve `.` and `..` textually, as `cd -L` does.
fn normalize_path(path: &str) -> String {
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

fn same_dir(a: &str, b: &str) -> bool {
    match (std::fs::metadata(&*os(a)), std::fs::metadata(&*os(b))) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

/// POSIX special built-ins: errors in them abort a script, and variable
/// assignments in front of them persist.
fn is_special_builtin(name: &str) -> bool {
    matches!(
        name,
        ":" | "." | "break" | "continue" | "eval" | "exec" | "exit" | "export" | "readonly" | "return" | "set" | "shift" | "times" | "trap" | "unset"
    )
}

/// Inside backquotes, `\$`, `` \` `` and `\\` lose their backslash before
/// the command is parsed; inside double quotes `\"` does too (POSIX 2.2.3).
fn backquote_source(chars: &[char], in_dq: bool) -> String {
    let mut out = String::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        let next = chars.get(i + 1).copied();
        if chars[i] == '\\' && (matches!(next, Some('$' | '`' | '\\')) || (in_dq && next == Some('"'))) {
            out.push(chars[i + 1]);
            i += 2;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// `$'...'` (POSIX.1-2024): backslash escapes are decoded, nothing else is
/// special. `start` is just past the opening quote; returns the text and the
/// index after the closing quote.
fn dollar_single_quote(chars: &[char], start: usize) -> (String, usize) {
    let mut out = String::new();
    let mut i = start;
    let radix_char = |digits: &[char], radix: u32| {
        u32::from_str_radix(&digits.iter().collect::<String>(), radix).ok().and_then(char::from_u32)
    };
    // `\ooo` and `\xHH` are bytes; `\u` and `\U` are characters.
    let radix_byte = |digits: &[char], radix: u32| {
        u32::from_str_radix(&digits.iter().collect::<String>(), radix).ok().map(|v| match v as u8 {
            b @ 0..0x80 => b as char,
            b => byte_char(b),
        })
    };
    while i < chars.len() && chars[i] != '\'' {
        if chars[i] != '\\' || i + 1 >= chars.len() {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let c = chars[i + 1];
        i += 2;
        let take = |i: usize, max: usize, ok: fn(char) -> bool| {
            let mut j = i;
            while j < chars.len() && j < i + max && ok(chars[j]) {
                j += 1;
            }
            j
        };
        match c {
            'a' => out.push('\x07'),
            'b' => out.push('\x08'),
            'e' | 'E' => out.push('\x1b'),
            'f' => out.push('\x0c'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'v' => out.push('\x0b'),
            '0'..='7' => {
                let end = take(i - 1, 3, |c| c.is_digit(8));
                out.extend(radix_byte(&chars[i - 1..end], 8));
                i = end;
            }
            'x' => {
                let end = take(i, 2, |c| c.is_ascii_hexdigit());
                out.extend(radix_byte(&chars[i..end], 16));
                i = end;
            }
            'u' | 'U' => {
                let end = take(i, if c == 'u' { 4 } else { 8 }, |c| c.is_ascii_hexdigit());
                out.extend(radix_char(&chars[i..end], 16));
                i = end;
            }
            'c' if i < chars.len() => {
                out.push(char::from(chars[i] as u8 & 0x1f));
                i += 1;
            }
            other => out.push(other), // \\ \' \" and anything else
        }
    }
    // A NUL byte ends the string, as in bash: shell strings hold no NUL.
    if let Some(k) = out.find('\0') {
        out.truncate(k);
    }
    (normalize(out), (i + 1).min(chars.len()))
}

/// Text of expanded pieces with no splitting (positional elements joined
/// by spaces).
fn pieces_text(pieces: &[Piece]) -> String {
    pieces
        .iter()
        .map(|p| match (&p.positional, &p.array) {
            (Some((values, _)), _) | (_, Some(values)) => values.join(" "),
            _ => p.text.clone(),
        })
        .collect()
}

/// Make single quotes literal (`\'`), leaving nested substitutions alone;
/// used for `${x:-word}` inside double quotes. A backslash there quotes only
/// `$ ` " \ }`, so `\z` stays `\z`. `~` is quoted too: no tilde expansion
/// inside double quotes.
fn escape_single_quotes(word: &str) -> String {
    let chars: Vec<char> = word.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                if chars.get(i + 1).is_some_and(|c| !"$`\"\\}\n".contains(*c)) {
                    out.push('\\');
                }
                out.extend(&chars[i..(i + 2).min(chars.len())]);
                i += 2;
            }
            '$' if matches!(chars.get(i + 1), Some('(' | '{')) => {
                let end = crate::parser::subst_end(&chars, i, true).unwrap_or(chars.len());
                out.extend(&chars[i..end]);
                i = end;
            }
            '\'' | '~' => {
                out.push('\\');
                out.push(chars[i]);
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// Apply a symbolic umask (`[ugoa]*[-+=][rwxXst]*` or a class to copy,
/// comma separated) to the current mask. The clauses edit the permissions
/// the mask allows.
fn symbolic_umask(mask: u32, spec: &str) -> Option<u32> {
    let mut allowed = !mask & 0o777;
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
                    'x' | 'X' => 0o111,
                    's' | 't' => 0,
                    // Copy another class's current bits to every class.
                    'u' => ((allowed >> 6) & 7) * 0o111,
                    'g' => ((allowed >> 3) & 7) * 0o111,
                    'o' => (allowed & 7) * 0o111,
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
fn confirm_exit() -> bool {
    let Ok(mut tty) = OpenOptions::new().read(true).write(true).open("/dev/tty") else {
        return false;
    };
    let _ = tty.write_all("zrsh: パイプラインの最後の exit でシェルを終了しますか？ [y/N] ".as_bytes());
    let mut answer = [0u8; 64];
    matches!(tty.read(&mut answer), Ok(n) if n > 0 && matches!(answer[0], b'y' | b'Y'))
}

/// Job state from a raw `waitpid` status (with WUNTRACED | WCONTINUED).

fn job_state(raw: i32) -> JobState {
    if raw == 0xffff {
        JobState::Running // WIFCONTINUED
    } else if raw & 0xff == 0x7f {
        JobState::Stopped // WIFSTOPPED
    } else {
        JobState::Done(raw)
    }
}

/// Command text shown by `jobs`, rebuilt from the AST.
// ponytail: compound commands other than `( )` / `{ }` show their kind only;
// keep the source span in the AST if `jobs` must echo them verbatim.
fn job_text(stmt: &Stmt) -> String {
    let list = |body: &[Stmt]| body.iter().map(job_text).collect::<Vec<_>>().join("; ");
    let words = |ws: &[Word], sep: &str| ws.iter().map(|w| w.raw.as_str()).collect::<Vec<_>>().join(sep);
    match stmt {
        Stmt::Simple(cmd) => {
            let mut parts: Vec<String> = cmd.words.iter().map(|w| w.raw.clone()).collect();
            parts.extend(cmd.redirects.iter().map(redirect_text));
            parts.join(" ")
        }
        Stmt::Pipeline(stages) => stages.iter().map(job_text).collect::<Vec<_>>().join(" | "),
        Stmt::AndOr { left, op, right } => {
            format!("{} {} {}", job_text(left), if *op == AndOrOp::And { "&&" } else { "||" }, job_text(right))
        }
        Stmt::Not(inner) => format!("! {}", job_text(inner)),
        Stmt::Group(body) => format!("({})", list(body)),
        Stmt::Braced { body, catch, always } => {
            let mut s = format!("{{ {}; }}", list(body));
            if let Some(c) = catch {
                let var = c.var.as_ref().map_or(String::new(), |v| format!(" {}", v));
                s.push_str(&format!(" catch{} {{ {}; }}", var, list(&c.body)));
            }
            if let Some(a) = always {
                s.push_str(&format!(" always {{ {}; }}", list(a)));
            }
            s
        }
        Stmt::If { cond, then_body, elif, else_body } => {
            let mut s = format!("if {}; then {}", list(cond), list(then_body));
            for (c, b) in elif {
                s.push_str(&format!("; elif {}; then {}", list(c), list(b)));
            }
            if let Some(e) = else_body {
                s.push_str(&format!("; else {}", list(e)));
            }
            s + "; fi"
        }
        Stmt::While { cond, body, until } => {
            let cond = cond.as_deref().map_or(String::new(), list);
            format!("{} {}; do {}; done", if *until { "until" } else { "while" }, cond, list(body))
        }
        Stmt::For { var, list: Some(items), body, .. } => format!("for {} in {}; do {}; done", var, words(items, " "), list(body)),
        Stmt::For { var, list: None, body, .. } => format!("for {}; do {}; done", var, list(body)),
        Stmt::Case { word, items, .. } => {
            let arms: Vec<String> = items
                .iter()
                .map(|it| format!("{}) {} {}", words(&it.patterns, " | "), list(&it.body), if it.fallthrough { ";&" } else { ";;" }))
                .collect();
            format!("case {} in {} esac", word.raw, arms.join(" "))
        }
        Stmt::FunctionDef { name, body } => format!("{}() {{ {}; }}", name, list(body)),
        Stmt::Block(body) => list(body),
        Stmt::Background(inner) => format!("{} &", job_text(inner)),
        Stmt::Redirected { body, redirects } => {
            let mut s = job_text(body);
            for r in redirects {
                s.push(' ');
                s.push_str(&redirect_text(r));
            }
            s
        }
    }
}

/// `2>&1`, `>out`, `<<EOF` as written, for `job_text`.
fn redirect_text(r: &Redirect) -> String {
    let op = match r.op {
        RedirectOp::Input => "<",
        RedirectOp::Output => ">",
        RedirectOp::Append => ">>",
        RedirectOp::InputHereDoc => "<<",
        RedirectOp::DuplicateOut => ">&",
        RedirectOp::DuplicateIn => "<&",
        RedirectOp::Clobber => ">|",
        RedirectOp::ReadWrite => "<>",
    };
    let target = match &r.target {
        RedirectTarget::Word(w) => w.raw.as_str(),
        RedirectTarget::HereDoc { delim, .. } => delim.as_str(),
    };
    format!("{}{}{}", r.descriptor.map_or(String::new(), |d| d.to_string()), op, target)
}
