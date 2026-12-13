use super::*;

/// One job: an asynchronous list, or a foreground one that stopped. Every
/// process is tracked (pid 0 for a stage that ran inside the shell); `pgid`
/// is 0 unless it was started under `set -m`.
#[derive(Clone)]
pub(super) struct Job {
    pub(super) id: usize,
    pub(super) procs: Vec<(i32, JobState)>,
    pub(super) pgid: i32,
    pub(super) cmd: String,
    /// `set -o pipefail` when it started: which stage's status is the job's.
    pub(super) pipefail: bool,
    /// State changed since it was last reported.
    pub(super) changed: bool,
}

impl Job {
    /// Stopped when any process is, done when all are; then the status is the
    /// last stage's, or with pipefail the rightmost failing one's.
    pub(super) fn state(&self) -> JobState {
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

    pub(super) fn pids(&self) -> impl Iterator<Item = i32> + '_ {
        self.procs.iter().map(|p| p.0).filter(|&p| p > 0)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum JobState {
    Running,
    Stopped,
    /// Raw wait status.
    Done(i32),
}


impl Shell {
    pub(crate) fn job_specs(&self) -> Vec<(usize, String)> {
        self.jobs.iter().map(|j| (j.id, j.cmd.clone())).collect()
    }

    /// `wait [pid|%job...]`: without operands wait for every job and return 0;
    /// otherwise return the last operand's status (127 if unknown).
    pub(super) fn builtin_wait(&mut self, args: &[String], io: &Io) -> Flow {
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
        let tty = on && unsafe { isatty(0) } == 1;
        let notify = on && self.opts.notify;
        if self.tstp_caught != on || self.job_sigs != tty || self.chld_caught != notify {
            self.ensure_ignored_on_entry();
        }
        if self.tstp_caught != on {
            self.save_signal(SIGTSTP);
            unsafe { signal(SIGTSTP, if on { on_sigtstp as *const () as usize } else { SIG_DFL }) };
            self.tstp_caught = on;
        }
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


    pub(super) fn next_job_id(&self) -> usize {
        self.jobs.iter().map(|j| j.id).max().unwrap_or(0) + 1
    }


    /// Reap the processes of finished in-process subshells that have ended.
    pub(super) fn reap_orphans(&mut self) {
        let mut raw = 0;
        self.orphans.retain(|&pid| unsafe { waitpid(pid, &mut raw, WNOHANG) } == 0);
    }


    /// Record job status changes without blocking. A job that stops becomes
    /// the current job. `skip`: the ID of a job being waited for.
    pub(super) fn reap_jobs(&mut self, skip: Option<usize>) {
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
    pub(super) fn wait_job(&mut self, k: usize, untraced: bool) -> i32 {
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
    pub(super) fn notify_jobs(&mut self) {
        let out = self.job_reports(None);
        let _ = io::stderr().write_all(&out);
    }


    /// Before a primary prompt (POSIX MAIL, MAILPATH, MAILCHECK): at most
    /// every MAILCHECK seconds (600 by default, 0 for every prompt), tell
    /// which mail files were created or modified since the last check. A
    /// file seen for the first time is only remembered.
    pub(super) fn check_mail(&mut self) {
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
    pub(super) fn wait_pid(&mut self, pid: i32, flags: i32) -> Option<i32> {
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
    pub(super) fn wait_reporting(&mut self, pid: i32, raw: &mut i32, flags: i32, skip: Option<usize>) -> i32 {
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
    pub(super) fn find_job(&self, spec: &str) -> Result<usize, String> {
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
    pub(super) fn current_job(&self, nth: usize) -> Option<usize> {
        let by_state = |stopped: bool| (0..self.jobs.len()).rev().filter(move |&k| (self.jobs[k].state() == JobState::Stopped) == stopped);
        by_state(true).chain(by_state(false)).nth(nth)
    }


    /// One `jobs` line for job `k` (`long`: with the process group leader).
    pub(super) fn job_line(&self, k: usize, long: bool) -> String {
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
    pub(super) fn builtin_jobs(&mut self, args: &[String], io: &Io) -> Flow {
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
    pub(super) fn continue_job(&mut self, k: usize) {
        unsafe { kill(-self.jobs[k].pgid, SIGCONT) };
        for p in &mut self.jobs[k].procs {
            if p.1 == JobState::Stopped {
                p.1 = JobState::Running;
            }
        }
    }


    /// `fg [job]` / `bg [job...]`, only under `set -m`.
    pub(super) fn builtin_fg_bg(&mut self, name: &str, args: &[String], io: &Io) -> Flow {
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
    pub(super) fn builtin_kill(&mut self, args: &[String], io: &Io) -> Flow {
        if args.first().is_some_and(|a| a == "-l" || a == "-L") {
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

}

/// Job state from a raw `waitpid` status (with WUNTRACED | WCONTINUED).
pub(super) fn job_state(raw: i32) -> JobState {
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
pub(super) fn job_text(stmt: &Stmt) -> String {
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
