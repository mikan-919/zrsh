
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
use std::hash::{BuildHasher, Hasher};

/// Variable and function tables use FNV-1a instead of SipHash: the keys are
/// names from the script itself, so hash flooding is not a concern, and
/// lookups happen on every expansion.
pub type HashMap<K, V> = std::collections::HashMap<K, V, BuildFnv>;
pub type HashSet<T> = std::collections::HashSet<T, BuildFnv>;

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

impl Options {
    pub fn by_letter(&mut self, c: char) -> Option<&mut bool> {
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
        self.by_name(name)
    }

    pub fn by_name(&mut self, name: &str) -> Option<&mut bool> {
        Some(match name {
            "errexit" => &mut self.errexit,
            "nounset" => &mut self.nounset,
            "noglob" => &mut self.noglob,
            "xtrace" => &mut self.xtrace,
            "pipefail" => &mut self.pipefail,
            "allexport" => &mut self.allexport,
            "noclobber" => &mut self.noclobber,
            "noexec" => &mut self.noexec,
            "verbose" => &mut self.verbose,
            "monitor" => &mut self.monitor,
            "notify" => &mut self.notify,
            "hashall" => &mut self.hashall,
            "ignoreeof" => &mut self.ignoreeof,
            "nolog" => &mut self.nolog,
            "vi" => &mut self.vi,
            "emacs" => &mut self.emacs,
            _ => return None,
        })
    }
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
    /// Inherited `environ` is read on demand until full enumeration (`set`,
    /// `export -p`, completion, or modified child env) materializes it once.
    env_imported: bool,
    unset_vars: HashSet<String>,
    unexported_vars: HashSet<String>,
    pwd_cache: std::cell::OnceCell<String>,
    ppid_cache: std::cell::OnceCell<String>,
    /// getopts position: (OPTIND it last set, char index in that word).
    getopts_state: (usize, usize),
    /// Error from an assignment the current statement could not make
    /// (readonly variable); raised after the statement.
    pending_error: Option<String>,
    pub functions: HashMap<String, Rc<Vec<Stmt>>>,
    pub aliases: HashMap<String, String>,
    /// Programmable completions registered via `complete <cmd> <func>`.
    pub completions: HashMap<String, String>,
    /// Default fallback completion function registered via `complete -D <func>`.
    pub default_completion: Option<String>,
    /// Custom Emacs line-editor widgets registered via `bindkey <key> <func>`.
    pub keybindings: Vec<(String, String)>,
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
    /// shell may not trap; queried lazily before modifying any disposition.
    ignored_on_entry: Option<u32>,
    /// `$$`: the shell's process id, also in forked subshells (POSIX).
    pid: std::cell::Cell<u32>,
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
    /// Reentrancy guard for interactive `command_not_found_handler`.
    in_cnf: bool,
    /// True while reading the primary `PS1` line (false on `PS2` continuations).
    pub(crate) at_ps1: bool,
}

impl Default for Shell {
    fn default() -> Self {
        let mut readonly = HashSet::default();
        readonly.insert("PPID".to_string());
        Shell {
            globals: HashMap::default(),
            locals: Vec::new(),
            arrays: HashMap::default(),
            assocs: HashMap::default(),
            local_arrays: Vec::new(),
            local_assocs: Vec::new(),
            exported: HashSet::default(),
            readonly,
            env_imported: false,
            unset_vars: HashSet::default(),
            unexported_vars: HashSet::default(),
            pwd_cache: std::cell::OnceCell::new(),
            ppid_cache: std::cell::OnceCell::new(),
            getopts_state: (1, 0),
            pending_error: None,
            functions: HashMap::default(),
            aliases: HashMap::default(),
            completions: HashMap::default(),
            default_completion: None,
            keybindings: Vec::new(),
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
            ignored_on_entry: None,
            pid: std::cell::Cell::new(0),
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
            in_cnf: false,
            at_ps1: false,
        }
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



mod arith;
mod builtins;
mod expand;
mod glob;
mod redir;
mod jobs;
mod pipeline;
mod printf;
mod signals;
mod sys;
mod test_builtin;
mod vars;

use arith::*;
pub(crate) use builtins::{is_builtin, BUILTIN_NAMES};
use builtins::*;
pub(crate) use glob::{glob_expand, glob_match};
use glob::*;
use redir::*;
use jobs::*;
use pipeline::*;
use printf::*;
pub(crate) use signals::{CHILD, INTERRUPTED};
use signals::*;
pub use sys::{ignore_sigpipe, raw_env_has};
use sys::*;
use test_builtin::*;
use vars::*;


struct ExecCtx {
    suppress_errexit: bool,
    in_function: bool,
}

struct Prepared {
    flow: Flow,
    child: Option<(Child, pipeline::ChildCapture)>,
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
                    self.at_ps1 = true;
                    self.notify_jobs();
                    self.check_mail();
                    self.run_hook("precmd", &[], &io);
                    Some(self.prompt("PS1"))
                }
                (true, false) => {
                    self.at_ps1 = false;
                    Some(self.prompt("PS2"))
                }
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
            if interactive && !buf.trim().is_empty() {
                let cmd_line = buf.trim_end_matches('\n').to_string();
                self.run_hook("preexec", &[cmd_line], &io);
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

    /// Invoke an optional interactive hook function (`precmd` or `preexec`)
    /// when defined, preserving `$?`, `"$@"`, and `xtrace`/`errexit` flags.
    fn run_hook(&mut self, name: &str, args: &[String], io: &Io) {
        let Some(body) = self.functions.get(name).cloned() else {
            return;
        };
        let saved_status = self.status;
        let saved_xtrace = self.opts.xtrace;
        let saved_errexit = self.opts.errexit;
        let saved_strict = self.strict;
        let saved_last_subst = self.last_subst_status;
        let saved_subst_fail = self.subst_failure.clone();
        let saved_positional = std::mem::replace(&mut self.positional, args.to_vec());

        self.opts.xtrace = false;
        self.opts.errexit = false;
        self.strict = false;
        self.push_local_frame();
        let mut hook_ctx = ExecCtx { suppress_errexit: true, in_function: true };
        let _ = self.exec_list(&body, io, &mut hook_ctx);
        self.pop_locals();

        self.positional = saved_positional;
        self.status = saved_status;
        self.opts.xtrace = saved_xtrace;
        self.opts.errexit = saved_errexit;
        self.strict = saved_strict;
        self.last_subst_status = saved_last_subst;
        self.subst_failure = saved_subst_fail;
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
        // When ENV is unset, fall back to `~/.zrshrc` or `$XDG_CONFIG_HOME/zrsh/rc`
        // (`~/.config/zrsh/rc` when XDG_CONFIG_HOME is unset/empty) in interactive mode.
        let same_ids = unsafe { getuid() == geteuid() && getgid() == getegid() };
        if same_ids {
            if let Some(env) = self.var("ENV") {
                if !env.is_empty() {
                    let path = self.expand_here_doc(&env, io).unwrap_or(env);
                    if std::path::Path::new(&*os(&path)).is_file() {
                        self.builtin(".", &[path], io);
                    }
                }
            } else {
                let mut candidates = Vec::new();
                let home = self.var("HOME").filter(|h| !h.is_empty());
                if let Some(h) = &home {
                    candidates.push(format!("{}/.zrshrc", h.trim_end_matches('/')));
                }
                if let Some(xdg) = self.var("XDG_CONFIG_HOME").filter(|x| !x.is_empty()) {
                    candidates.push(format!("{}/zrsh/rc", xdg.trim_end_matches('/')));
                } else if let Some(h) = &home {
                    candidates.push(format!("{}/.config/zrsh/rc", h.trim_end_matches('/')));
                }
                if let Some(rc) = candidates.into_iter().find(|p| std::path::Path::new(&*os(p)).is_file()) {
                    self.builtin(".", &[rc], io);
                }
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
            None => String::new(),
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
        let saved_xtrace = self.opts.xtrace;
        let saved_last_subst = self.last_subst_status;
        let saved_subst_fail = self.subst_failure.clone();
        self.opts.xtrace = false;
        let text = self.expand_here_doc(&raw, &Io::default()).unwrap_or(raw);
        self.opts.xtrace = saved_xtrace;
        self.last_subst_status = saved_last_subst;
        self.subst_failure = saved_subst_fail;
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
                    // Emacs `Ctrl-X Ctrl-E`: edit with `$VISUAL` / `$EDITOR` (default `vi`).
                    crate::editor::Read::VisualEdit(text) => {
                        let editor = self
                            .var("VISUAL")
                            .filter(|s| !s.is_empty())
                            .or_else(|| self.var("EDITOR").filter(|s| !s.is_empty()))
                            .unwrap_or_else(|| "vi".to_string());
                        match self.edit_text("edit", &editor, &format!("{}\n", text), &Io::default()) {
                            Ok(cmd) => {
                                let cmd = format!("{}\n", cmd.trim_end_matches('\n'));
                                let _ = io::stderr().write_all(&encode(&cmd));
                                Some(cmd)
                            }
                            Err(_) => Some(String::new()),
                        }
                    }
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
                if self.opts.interactive && self.job_control() && self.subshell_undo.is_none() {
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
                            self.push_local_frame();
                            self.make_local_array(name, true);
                            self.readonly.remove(name);
                            self.local_assocs.last_mut().unwrap().insert(name.clone(), entries);
                            pushed = true;
                        }
                        self.strict = saved_strict;
                        let handled = self.exec_list(&handler.body, io, ctx);
                        self.strict = saved_strict;
                        self.status = handled.status;
                        flow = handled;
                        if pushed {
                            self.pop_locals();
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


    fn exec_simple(&mut self, cmd: &SimpleCommand, io: &Io, ctx: &mut ExecCtx) -> Flow {
        // A top-level external command under `set -m` is a job (see exec_pipeline).
        let job = self.depth <= 1 && self.job_control();
        if job {
            self.job_pg = Some((0, true));
        }
        let prepared = self.prepare_simple(cmd, io, ctx);
        let pg = if job { self.job_pg.take() } else { None };
        let mut flow = prepared.flow;
        if let Some((child, cap)) = prepared.child {
            if let Some((mut out, buf)) = cap {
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
    /// a `{ } catch` body they go to the handler instead. Malformed `${...}`
    /// and arithmetic errors exit with status 2 as in dash; `set -u` and
    /// readonly errors exit with status 1.
    fn expansion_failed(&mut self, msg: &str, io: &Io) -> Flow {
        self.error(msg, io);
        let status = if msg.starts_with("bad substitution")
            || msg.starts_with("parse error")
            || msg.starts_with("arithmetic syntax error")
            || msg.contains(" in arithmetic")
            || msg.contains(": invalid number")
            || msg.starts_with("division ")
            || msg.starts_with("exponent ")
        {
            2
        } else {
            1
        };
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
            let w = &cmd.words[0];
            if w.raw.contains('(') {
                if let Some((name, assoc, items)) = array_literal_parts(&w.raw) {
                    self.profile.commands += 1;
                    let mut cmd_io = io.clone();
                    if let Some(flow) = self.apply_redirects(&cmd.redirects, &mut cmd_io) {
                        return Prepared { flow, child: None };
                    }
                    self.set_underscore("");
                    return self.assign_array(&name, assoc, &items, io);
                }
            } else if cmd.redirects.is_empty() && !self.opts.xtrace && is_assignment_word(w) {
                if let Some((k, v)) = w.raw.split_once('=').filter(|(k, _)| valid_name(k)) {
                    if let Some(res) = self.try_fast_scalar_assign(k, v, w.quoted) {
                        self.profile.commands += 1;
                        return match res {
                            Ok(()) => {
                                self.set_underscore("");
                                Prepared::normal(0)
                            }
                            Err(e) => Prepared { flow: self.expansion_failed(&e, io), child: None },
                        };
                    }
                }
            }
        }
        if cmd.redirects.is_empty() && !self.opts.xtrace && (2..=5).contains(&cmd.words.len()) {
            if let Some(prep) = self.try_fast_test(cmd) {
                return prep;
            }
        }
        if let Some(cmd_idx) = cmd.words.iter().position(|w| !is_assignment_word(w)) {
            if cmd.words.len() >= cmd_idx + 2 {
                let decl = cmd.words[cmd_idx].raw.as_str();
                if matches!(decl, "local" | "readonly" | "export") {
                    if let Some(flow) = self.prepare_declaration(
                        decl,
                        &cmd.words[..cmd_idx],
                        &cmd.words[cmd_idx + 1..],
                        &cmd.redirects,
                        io,
                    ) {
                        return Prepared { flow, child: None };
                    }
                }
            }
        }
        if cmd.words.first().is_some_and(|w| w.raw.contains('(')) {
            if let Some((var, method, args)) = cmd.words.first().and_then(|w| method_parts(&w.raw)) {
                self.profile.commands += 1;
                let mut cmd_io = io.clone();
                if let Some(flow) = self.apply_redirects(&cmd.redirects, &mut cmd_io) {
                    return Prepared { flow, child: None };
                }
                return self.run_method(&var, &method, &args, &cmd_io);
            }
        }
        // POSIX 2.9.1 order: command words, then redirects, then assignment
        // values (so `x=$(cmd) 2>/dev/null` silences cmd).
        let mut raw_assignments: Vec<(String, String, QuoteKind)> = Vec::new();
        let mut words: Vec<String> = Vec::with_capacity(cmd.words.len());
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
            if let Err(e) = self.expand_word_into(w, &mut words, io) {
                return Prepared { flow: self.expansion_failed(&e, io), child: None };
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
            match self.expand_assignment(&v, quoted, cmd_io) {
                // POSIX 2.9.1: a variable assignment error; the command does
                // not run (`ro=1 cmd`).
                Ok(_) if self.readonly.contains(&k) => {
                    return Prepared { flow: self.expansion_failed(&format!("{}: is read only", k), cmd_io), child: None };
                }
                Ok(value) => {
                    if sequential {
                        saved.push((k.clone(), self.var(&k)));
                        self.set_var(&k, value.clone());
                    }
                    assignments.push((k, value));
                }
                Err(e) => return Prepared { flow: self.expansion_failed(&e, cmd_io), child: None },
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
                        self.remove_global_value(&k);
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
            if !cmd.words.is_empty() {
                self.set_underscore("");
            }
            return Prepared::normal(self.last_subst_status.unwrap_or(0));
        }
        if let Some(last) = words.last() {
            self.set_underscore(last);
        }
        // POSIX: special builtins are found before functions.
        let function = if is_special_builtin(&words[0]) { None } else { self.functions.get(&words[0]).cloned() };
        if let Some(body) = function {
            let args = &words[1..];
            let saved_positional = std::mem::replace(&mut self.positional, args.to_vec());
            // `x=1 f`: temp bindings occupy their own frame outside `f`'s
            // `local` frame so `local x=...; unset x` reveals the temp binding.
            if !assignments.is_empty() {
                self.push_local_frame();
                for (k, v) in &assignments {
                    self.make_local(k);
                    self.set_var(k, v.clone());
                    self.mark_exported(k.clone());
                }
            }
            self.push_local_frame();
            let saved = ctx.in_function;
            ctx.in_function = true;
            let flow = self.exec_list(&body, cmd_io, ctx);
            ctx.in_function = saved;
            self.pop_locals();
            if !assignments.is_empty() {
                self.pop_locals();
            }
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
                self.error("command: invalid option", cmd_io);
                return Prepared::normal(2);
            }
            if query || j >= words.len() {
                let flow = self.builtin_with("command", &words[first..], assignments, false, cmd_io);
                return Prepared { flow, child: None };
            }
            let mut target_words = vec![words[j].clone()];
            target_words.extend_from_slice(&words[j + 1..]);
            if is_builtin(&target_words[0]) {
                // POSIX: through `command` a special builtin loses its special
                // properties: assignments last for the command only, and an
                // error does not end the shell.
                let mut flow = self.builtin_with(&target_words[0], &target_words[1..], assignments, false, cmd_io);
                if flow.kind == FlowKind::Exit && self.error_exit {
                    self.error_exit = false;
                    flow = Flow::normal(flow.status);
                    self.status = flow.status;
                }
                return Prepared { flow, child: None };
            }
            return match self.spawn_external(&target_words, &assignments, cmd_io, default_path) {
                Ok(child) => Prepared { flow: Flow::normal(self.status), child: Some(child) },
                Err((e, status)) => {
                    self.error(&e, cmd_io);
                    Prepared::normal(status)
                }
            };
        }
        if name == "exec" {
            return Prepared { flow: self.exec_builtin(args, &assignments, &cmd.redirects, cmd_io), child: None };
        }
        if is_builtin(name) {
            // Assignments before special builtins and `local` persist (spec §2);
            // before regular builtins they last for the command only.
            let keep = is_special_builtin(name) || name == "local";
            let flow = self.builtin_with(name, args, assignments, keep, cmd_io);
            return Prepared { flow, child: None };
        }
        let has_cnf = self.opts.interactive && !self.in_cnf && self.functions.contains_key("command_not_found_handler");
        if has_cnf && std::fs::metadata(&*os(name)).is_ok_and(|m| m.is_dir()) {
            return self.invoke_cnf_handler(words, &assignments, cmd_io, ctx);
        }
        match self.spawn_external(words, &assignments, cmd_io, false) {
            Ok(child) => Prepared { flow: Flow::normal(self.status), child: Some(child) },
            Err((_e, 127)) if has_cnf && !name.contains('/') => {
                self.invoke_cnf_handler(words, &assignments, cmd_io, ctx)
            }
            Err((e, status)) => {
                self.error(&e, cmd_io);
                Prepared::normal(status)
            }
        }
    }

    fn invoke_cnf_handler(
        &mut self,
        words: &[String],
        assignments: &[(String, String)],
        cmd_io: &Io,
        ctx: &mut ExecCtx,
    ) -> Prepared {
        let Some(body) = self.functions.get("command_not_found_handler").cloned() else {
            return Prepared::normal(127);
        };
        let saved_positional = std::mem::replace(&mut self.positional, words.to_vec());
        if !assignments.is_empty() {
            self.push_local_frame();
            for (k, v) in assignments {
                self.make_local(k);
                self.set_var(k, v.clone());
                self.mark_exported(k.clone());
            }
        }
        self.push_local_frame();
        let saved_in_fn = ctx.in_function;
        let saved_cnf = self.in_cnf;
        ctx.in_function = true;
        self.in_cnf = true;
        let flow = self.exec_list(&body, cmd_io, ctx);
        self.in_cnf = saved_cnf;
        ctx.in_function = saved_in_fn;
        self.pop_locals();
        if !assignments.is_empty() {
            self.pop_locals();
        }
        self.positional = saved_positional;
        self.status = flow.status;
        let flow = if flow.kind == FlowKind::Return { Flow::normal(flow.status) } else { flow };
        Prepared { flow, child: None }
    }


    /// `local x=1 a=(...) m=([k]=v)` / `readonly a=(...) bare_name`: array
    /// literals mixed with scalar assignments, flags, and bare variable names.
    fn prepare_declaration(
        &mut self,
        decl: &str,
        prefix: &[Word],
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
        for w in prefix {
            let Ok((k, v)) = assignment_parts(w) else { continue };
            let v = match self.expand_assignment(&v, w.quoted, &cmd_io) {
                Ok(_) if self.readonly.contains(&k) => {
                    return Some(self.expansion_failed(&format!("{}: is read only", k), &cmd_io));
                }
                Ok(value) => value,
                Err(e) => return Some(self.expansion_failed(&e, &cmd_io)),
            };
            self.set_var(&k, v);
        }
        let mut opts_done = false;
        let mut unexport = false;
        for w in words {
            if !opts_done && array_literal_parts(&w.raw).is_none() && !is_assignment_word(w) {
                if w.raw == "--" {
                    opts_done = true;
                    continue;
                }
                if w.raw.starts_with('-') && w.raw.len() > 1 {
                    match w.raw.as_str() {
                        "-p" => continue,
                        "-n" if decl == "export" => {
                            unexport = true;
                            continue;
                        }
                        "-a" | "-A" if matches!(decl, "readonly" | "local") => continue,
                        _ => {
                            self.error(&format!("{}: {}: invalid option", decl, w.raw), &cmd_io);
                            return Some(if decl == "local" { Flow::normal(2) } else { self.fatal(2) });
                        }
                    }
                }
            }
            opts_done = true;
            if let Some((name, assoc, items)) = array_literal_parts(&w.raw) {
                if decl == "export" {
                    self.error("export: arrays cannot be exported", &cmd_io);
                    return Some(Flow::normal(1));
                }
                if self.readonly.contains(&name) {
                    return Some(self.expansion_failed(&format!("{}: is read only", name), &cmd_io));
                }
                if decl == "local" {
                    self.make_local_array(&name, assoc);
                }
                let prepared = self.assign_array(&name, assoc, &items, &cmd_io);
                if prepared.flow.kind != FlowKind::Normal || prepared.flow.status != 0 {
                    return Some(prepared.flow);
                }
                if decl == "readonly" {
                    self.readonly.insert(name);
                }
            } else if is_assignment_word(w) {
                let Ok((k, v)) = assignment_parts(w) else { unreachable!() };
                let v = match self.expand_assignment(&v, w.quoted, io) {
                    Ok(value) => value,
                    Err(e) => return Some(self.expansion_failed(&e, &cmd_io)),
                };
                if unexport {
                    self.error(&format!("export: {}: -n cannot assign", k), &cmd_io);
                    return Some(Flow::normal(2));
                }
                if self.readonly.contains(&k) {
                    return Some(self.expansion_failed(&format!("{}: is read only", k), &cmd_io));
                }
                if decl == "local" {
                    self.make_local(&k);
                }
                self.set_var(&k, v);
                if decl == "readonly" {
                    self.readonly.insert(k);
                } else if decl == "export" {
                    self.mark_exported(k);
                }
            } else {
                let expanded = match self.expand_word(w, io) {
                    Ok(v) => v,
                    Err(e) => return Some(self.expansion_failed(&e, &cmd_io)),
                };
                for arg in expanded {
                    let (key, value) = arg.split_once('=').map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
                    if !valid_name(key) {
                        self.error(&format!("{}: {}: bad variable name", decl, key), &cmd_io);
                        return Some(if decl == "local" { Flow::normal(1) } else { self.fatal(2) });
                    }
                    if unexport {
                        if value.is_some() {
                            self.error(&format!("export: {}: -n cannot assign", key), &cmd_io);
                            return Some(Flow::normal(2));
                        }
                        self.mark_unexported(key);
                        continue;
                    }
                    if decl == "export" && self.is_array(key) {
                        self.error(&format!("{}: arrays cannot be exported", key), &cmd_io);
                        return Some(Flow::normal(1));
                    }
                    if decl == "local" {
                        self.make_local(key);
                    }
                    if let Some(v) = value {
                        if self.readonly.contains(key) {
                            return Some(self.expansion_failed(&format!("{}: is read only", key), &cmd_io));
                        }
                        self.set_var(key, v);
                    }
                    if decl == "readonly" {
                        self.readonly.insert(key.to_string());
                    } else if decl == "export" {
                        self.mark_exported(key.to_string());
                    }
                }
            }
        }
        Some(Flow::normal(0))
    }


    /// Zero-allocation fast path for `[ ... ]` / `test ...` string and integer
    /// comparisons inside tight shell loops. Falls back (`None`) on any case
    /// requiring splitting, globbing, filesystem stat, or error diagnostics.
    fn try_fast_test(&mut self, cmd: &SimpleCommand) -> Option<Prepared> {
        let w0 = &cmd.words[0];
        if w0.quoted != QuoteKind::Unquoted || !matches!(w0.raw.as_str(), "[" | "test") {
            return None;
        }
        let is_bracket = w0.raw == "[";
        if self.functions.contains_key(w0.raw.as_str()) {
            return None;
        }
        let inner = if is_bracket {
            let last = cmd.words.last()?;
            if last.quoted != QuoteKind::Unquoted || last.raw != "]" {
                return None;
            }
            &cmd.words[1..cmd.words.len() - 1]
        } else {
            &cmd.words[1..]
        };
        if inner.len() > 3 {
            return None;
        }
        let ifs_default = self.ifs_is_default();
        let nounset = self.opts.nounset;
        let mut bufs = [[0u8; 64]; 3];
        let mut lens = [0usize; 3];
        let mut present = [false; 3];
        let mut count = 0usize;
        let mut exp_count = if is_bracket { 2u64 } else { 1u64 };
        for w in inner {
            let raw = w.raw.as_str();
            match w.quoted {
                QuoteKind::Unquoted
                    if !raw.contains(['$', '`', '\'', '"', '\\', '~', '*', '?', '[', '(']) =>
                {
                    if raw.len() > 64 {
                        return None;
                    }
                    bufs[count][..raw.len()].copy_from_slice(raw.as_bytes());
                    lens[count] = raw.len();
                    present[count] = true;
                    count += 1;
                    exp_count += 1;
                }
                QuoteKind::Single
                    if raw.len() >= 2
                        && raw.starts_with('\'')
                        && raw.ends_with('\'')
                        && !raw[1..raw.len() - 1].contains('\'') =>
                {
                    let s = &raw[1..raw.len() - 1];
                    if s.len() > 64 {
                        return None;
                    }
                    bufs[count][..s.len()].copy_from_slice(s.as_bytes());
                    lens[count] = s.len();
                    present[count] = true;
                    count += 1;
                    exp_count += 1;
                }
                QuoteKind::Unquoted | QuoteKind::Double => {
                    let (inner_s, dq) = if w.quoted == QuoteKind::Double {
                        (raw.strip_prefix('"')?.strip_suffix('"')?, true)
                    } else {
                        (raw, false)
                    };
                    let name = inner_s.strip_prefix('$')?;
                    if matches!(name, "LINENO" | "EPOCHSECONDS" | "EPOCHREALTIME") || !valid_name(name) || self.is_array(name) {
                        return None;
                    }
                    match self.var_str(name) {
                        None if nounset => return None,
                        None => {
                            exp_count += 1;
                            if dq {
                                lens[count] = 0;
                                present[count] = true;
                                count += 1;
                            }
                        }
                        Some(v) => {
                            if !dq {
                                if v.is_empty() {
                                    exp_count += 1;
                                    continue;
                                }
                                if !ifs_default
                                    || v.contains([' ', '\t', '\n', '*', '?', '['])
                                {
                                    return None;
                                }
                            }
                            if v.len() > 64 {
                                return None;
                            }
                            bufs[count][..v.len()].copy_from_slice(v.as_bytes());
                            lens[count] = v.len();
                            present[count] = true;
                            count += 1;
                            exp_count += 1;
                        }
                    }
                }
                _ => return None,
            }
        }
        let arg = |i: usize| -> &str {
            unsafe { std::str::from_utf8_unchecked(&bufs[i][..lens[i]]) }
        };
        let ok = match count {
            0 => false,
            1 => !arg(0).is_empty(),
            2 => match arg(0) {
                "!" | "-z" => arg(1).is_empty(),
                "-n" => !arg(1).is_empty(),
                _ => return None,
            },
            3 => {
                let (a, op, b) = (arg(0), arg(1), arg(2));
                match op {
                    "=" | "==" => a == b,
                    "!=" => a != b,
                    "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" => {
                        let na: i64 = a.trim().parse().ok()?;
                        let nb: i64 = b.trim().parse().ok()?;
                        match op {
                            "-eq" => na == nb,
                            "-ne" => na != nb,
                            "-lt" => na < nb,
                            "-le" => na <= nb,
                            "-gt" => na > nb,
                            _ => na >= nb,
                        }
                    }
                    _ => return None,
                }
            }
            _ => return None,
        };
        let _ = present;
        self.profile.expansions += exp_count;
        self.profile.commands += 1;
        self.profile.builtins += 1;
        if is_bracket {
            self.set_underscore("]");
        } else if count > 0 {
            let mut last = [0u8; 64];
            let l = lens[count - 1];
            last[..l].copy_from_slice(&bufs[count - 1][..l]);
            self.set_underscore(unsafe { std::str::from_utf8_unchecked(&last[..l]) });
        } else {
            self.set_underscore("test");
        }
        let status = if ok { 0 } else { 1 };
        self.status = status;
        Some(Prepared::normal(status))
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
            if self.readonly.contains(name) {
                return Prepared { flow: self.expansion_failed(&format!("{}: is read only", name), io), child: None };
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
            if self.readonly.contains(name) {
                return Prepared { flow: self.expansion_failed(&format!("{}: is read only", name), io), child: None };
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
        if method != "has" && self.readonly.contains(var) {
            return fail(self, &format!("{}: is read only", var), io);
        }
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
            OutputStream::Closed => Err(io::Error::from_raw_os_error(9)),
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
            OutputStream::Closed => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::expand::{Piece, split_fields};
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
