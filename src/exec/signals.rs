use super::*;

/// Ctrl-C in an interactive shell: the handler sets it; the input line or
/// the running command line is then abandoned (status 130).
pub(crate) static INTERRUPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The shell is reading input, so a Ctrl-Z has nothing to refuse.
pub(super) static READING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(super) extern "C" fn on_sigint(_: i32) {
    INTERRUPTED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// A child changed state since the jobs were last reported (`set -b`).
pub(crate) static CHILD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(super) extern "C" fn on_sigchld(_: i32) {
    CHILD.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Spec §2: what runs inside the shell process cannot be suspended.
pub(super) extern "C" fn on_sigtstp(_: i32) {
    if !READING.load(std::sync::atomic::Ordering::SeqCst) {
        let msg = "\nzrsh: 中断できません（Ctrl-Cで中止）\n";
        let msg = if unsafe { isatty(2) } == 1 { msg } else { &msg[1..] };
        unsafe { sys_write(2, msg.as_ptr().cast(), msg.len()) };
    }
}




/// Linux signal numbers (x86_64 and aarch64 agree on these).
pub(super) const SIGNALS: &[(&str, i32)] = &[
    ("HUP", 1), ("INT", 2), ("QUIT", 3), ("ILL", 4), ("TRAP", 5), ("ABRT", 6), ("BUS", 7), ("FPE", 8),
    ("KILL", 9), ("USR1", 10), ("SEGV", 11), ("USR2", 12), ("PIPE", 13), ("ALRM", 14), ("TERM", 15),
    ("STKFLT", 16), ("CHLD", 17), ("CONT", 18), ("STOP", 19), ("TSTP", 20), ("TTIN", 21), ("TTOU", 22),
    ("URG", 23), ("XCPU", 24), ("XFSZ", 25), ("VTALRM", 26), ("PROF", 27), ("WINCH", 28), ("IO", 29),
    ("PWR", 30), ("SYS", 31),
];

/// Signals ignored when the shell started, as a bit mask: a non-interactive
/// shell cannot trap or reset them (POSIX `trap`).
pub(super) fn ignored_on_entry() -> u32 {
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
pub(super) fn normalize_signal(s: &str) -> Option<String> {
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

pub(super) fn signal_number(name: &str) -> Option<i32> {
    SIGNALS.iter().find(|(n, _)| *n == name).map(|(_, num)| *num)
}

/// Signals caught by a trap, set by the handler and consumed between commands.
pub(super) static PENDING_SIGNALS: [std::sync::atomic::AtomicBool; 32] = [const { std::sync::atomic::AtomicBool::new(false) }; 32];

/// A signal caught by a trap whose action has not run yet.
pub(super) fn pending_trap_signal() -> Option<i32> {
    (1..32).find(|&s| PENDING_SIGNALS[s].load(std::sync::atomic::Ordering::SeqCst)).map(|s| s as i32)
}

pub(super) extern "C" fn on_trapped_signal(sig: i32) {
    if let Some(flag) = PENDING_SIGNALS.get(sig as usize) {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    if sig == SIGCHLD {
        on_sigchld(sig); // a CHLD trap keeps `set -b` reports going
    }
}


impl Shell {
    pub(super) fn ensure_ignored_on_entry(&mut self) -> u32 {
        *self.ignored_on_entry.get_or_insert_with(ignored_on_entry)
    }

    pub(super) fn run_exit_trap(&mut self, status: i32, io: &Io) -> i32 {
        // A bare `exit` inside the trap keeps the status the shell was exiting with.
        self.status = status;
        if self.traps.is_empty() {
            return status;
        }
        let Some(action) = self.traps.remove("EXIT").flatten() else {
            return status;
        };
        if action.is_empty() {
            return status;
        }
        let mut ctx = ExecCtx { suppress_errexit: true, in_function: false };
        let outer = self.trap_status.replace(status);
        let prev_error_exit = self.error_exit;
        self.error_exit = false;
        let flow = self.run_source(&action, self.lineno.max(1), io, &mut ctx);
        let trap_error_exit = self.error_exit;
        self.error_exit = prev_error_exit;
        self.trap_status = outer;
        if flow.kind == FlowKind::Exit && !trap_error_exit { flow.status } else { status }
    }


    /// Run trap actions for signals received since the last command. `$?`
    /// is kept across the action; an `exit` inside it ends the shell.
    pub(super) fn run_pending_traps(&mut self, io: &Io) -> Option<Flow> {
        if self.traps.is_empty() {
            return None;
        }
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


    /// Set the disposition of `sig` from this shell's traps and modes.
    pub(super) fn apply_disposition(&self, sig: i32) {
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


    pub(super) fn builtin_trap(&mut self, args: &[String], io: &Io) -> Flow {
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
                    let disp = if print && name != "EXIT" { format!("SIG{}", name) } else { name };
                    let line = format!("trap -- {} {}\n", single_quote(action), disp);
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
                if !self.opts.interactive && self.ensure_ignored_on_entry() & (1 << num) != 0 {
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
    pub(super) fn default_handler(&self, num: i32) -> usize {
        match num {
            SIGINT if self.opts.interactive => on_sigint as *const () as usize,
            SIGQUIT | SIGTERM if self.opts.interactive => SIG_IGN,
            SIGTSTP if self.tstp_caught => on_sigtstp as *const () as usize,
            SIGCHLD if self.chld_caught => on_sigchld as *const () as usize,
            SIGTTIN | SIGTTOU if self.job_sigs => SIG_IGN,
            _ => SIG_DFL,
        }
    }

}
