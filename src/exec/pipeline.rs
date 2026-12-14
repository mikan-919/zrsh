use super::*;

pub(super) type ChildCapture = Option<(io::PipeReader, Capture)>;
type CmdCapture = Option<(io::PipeReader, Capture, OwnedFd)>;

/// A new process's place in job control (see `spawn_pg`).
#[derive(Clone, Copy)]
pub(super) enum Pg {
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
pub(super) enum Stage {
    /// Ran inside the shell, with this status.
    Done(i32),
    Pid(i32),
}

#[derive(Clone, Copy)]
pub(super) enum StageKind {
    /// External command: spawned directly.
    Spawn,
    /// Output-only builtin: runs in-process, output handed on as bytes.
    Buffered,
    /// Anything that could loop or change shell state.
    Fork,
}


impl Shell {
    /// Every stage but the last runs as a subshell; the last runs in the
    /// current shell (spec §2). Externals are spawned directly, output-only
    /// builtins run in-process into a buffer, and everything else (compound
    /// commands, functions, state-changing builtins) is forked.
    pub(super) fn exec_pipeline(&mut self, stages: &[Stmt], io: &Io, ctx: &mut ExecCtx) -> Flow {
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
    pub(super) fn start_pipeline(&mut self, stages: &[Stmt], io: &Io, ctx: &mut ExecCtx, background: bool) -> (Vec<Stage>, Flow) {
        let n = stages.len();
        let saved_underscore = background.then(|| self.var("_")).flatten();
        if !background && n > 1 {
            self.set_underscore("");
        }
        let mut running: Vec<Stage> = Vec::with_capacity(n);
        let mut next_stdin = io.stdin.clone();
        let mut pending_caps: Vec<(io::PipeReader, Capture)> = Vec::new();
        for (i, stage) in stages.iter().enumerate() {
            let stdin = std::mem::replace(&mut next_stdin, InputStream::Inherit);
            let last = i + 1 == n;
            if last && !background {
                if n > 1 {
                    self.set_underscore("");
                }
                let stage_io = Io { stdin, stdout: io.stdout.clone(), stderr: io.stderr.clone(), extra: io.extra.clone() };
                let flow = match stage {
                    Stmt::Simple(cmd) => {
                        let prepared = self.prepare_simple(cmd, &stage_io, ctx);
                        if let Some((child, cap)) = prepared.child {
                            for (mut r, b) in pending_caps.drain(..) {
                                let _ = r.read_to_end(&mut b.borrow_mut());
                            }
                            if let Some((mut r, b)) = cap {
                                let _ = r.read_to_end(&mut b.borrow_mut());
                            }
                            running.push(Stage::Pid(child.id() as i32));
                        } else {
                            for (mut r, b) in pending_caps.drain(..) {
                                let _ = r.read_to_end(&mut b.borrow_mut());
                            }
                            running.push(Stage::Done(prepared.flow.status));
                        }
                        prepared.flow
                    }
                    _ => {
                        for (mut r, b) in pending_caps.drain(..) {
                            let _ = r.read_to_end(&mut b.borrow_mut());
                        }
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
                        Some((child, cap)) => {
                            if let Some(c) = cap {
                                pending_caps.push(c);
                            }
                            Stage::Pid(child.id() as i32)
                        }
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
        if background && !self.readonly.contains("_") {
            match saved_underscore {
                Some(v) => self.set_var("_", v),
                None => {
                    self.remove_global_value("_");
                }
            }
        }
        (running, Flow::normal(self.status))
    }


    /// Wait for foreground processes. `pg` is the process group of a job
    /// started under `set -m`: if it stops (Ctrl-Z), it joins the job table
    /// as a stopped job and every stage reports 148. Any other process that
    /// stops is continued: it belongs to something running in the shell
    /// process, which cannot be suspended (spec §2).
    pub(super) fn wait_fg(&mut self, stages: &[Stage], pg: Option<(i32, bool)>, text: impl FnOnce() -> String) -> Vec<i32> {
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
    pub(super) fn report_stopped(&self) {
        let nl = if unsafe { isatty(2) } == 1 { "\n" } else { "" }; // after the ^Z echo
        eprint!("{}{}", nl, self.job_line(self.jobs.len() - 1, false));
    }


    pub(super) fn job_control(&self) -> bool {

        self.opts.monitor && !self.subshell
    }


    /// How a process started now relates to job control.
    pub(super) fn spawn_pg(&self) -> Pg {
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
    pub(super) fn join_job(&mut self, pid: i32) {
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
    pub(super) fn child_signals(&self, pg: Pg) -> Vec<(i32, usize)> {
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



    pub(super) fn stage_kind(&self, stage: &Stmt) -> StageKind {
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
    pub(super) fn fork_stage(&mut self, stage: &Stmt, stage_io: Io, own_read: RawFd, ctx: &ExecCtx) -> Stage {
        let _ = io::stdout().flush();
        // Cache `$$` and `$PPID` before `fork()` so the subshell inherits them (POSIX).
        let _ = self.shell_pid();
        let _ = self.ppid_str();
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


    pub(super) fn spawn_external(
        &mut self,
        words: &[String],
        assignments: &[(String, String)],
        io: &Io,
        default_path: bool,
    ) -> Result<(Child, ChildCapture), (String, i32)> {
        let (mut cmd, mut cap) = self.external_command(words, assignments, io, default_path).map_err(|e| (format!("{}: {}", words[0], e), 127))?;
        let prog_name = from_os(cmd.get_program());
        let spawned = match cmd.spawn() {
            // POSIX: an executable without a `#!` line (ENOEXEC) is run as a
            // shell script by a new shell.
            Err(e) if e.raw_os_error() == Some(ENOEXEC) => {
                drop(cmd);
                drop(cap);
                let exe = std::env::current_exe().map_err(|e| (e.to_string(), 126))?;
                let mut script = vec![from_os(exe.as_os_str()), prog_name.clone()];
                script.extend_from_slice(&words[1..]);
                let (mut fallback_cmd, fallback_cap) = self.external_command(&script, assignments, io, false).map_err(|e| (e, 126))?;
                cap = fallback_cap;
                let res = fallback_cmd.spawn();
                drop(fallback_cmd);
                res
            }
            other => {
                drop(cmd);
                other
            }
        };
        let reader_cap = cap.take().map(|(r, b, _guard)| (r, b));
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
            self.hashed.insert(words[0].clone(), prog_name);
        }
        Ok((child, reader_cap))
    }


    fn can_passthrough_raw_env(&self, default_path: bool, assignments: &[(String, String)]) -> bool {
        !self.env_imported
            && !default_path
            && assignments.is_empty()
            && self.exported.is_empty()
            && self.unexported_vars.is_empty()
            && self.unset_vars.is_empty()
            && self.locals.is_empty()
            && !raw_env_has("IFS")
            && !raw_env_has("OPTIND")
            && !raw_env_has("PPID")
            && raw_getenv_str("PWD").is_some_and(|p| p == self.startup_pwd())
            && self.globals.iter().all(|(k, v)| k == "_" || !raw_env_has(k) || raw_getenv_str(k) == Some(v.as_str()))
            && !self.arrays.keys().any(|k| k != "_" && raw_env_has(k))
            && !self.assocs.keys().any(|k| k != "_" && raw_env_has(k))
    }

    pub(super) fn external_command(
        &mut self,
        words: &[String],
        assignments: &[(String, String)],
        io: &Io,
        default_path: bool,
    ) -> Result<(Command, CmdCapture), String> {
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
                None => self.var_str("PATH").unwrap_or_default().to_owned(),
            };
            find_on_path(&words[0], &path).ok_or_else(|| "not found".to_string())?
        };
        let mut cmd = Command::new(&*os(&program));
        cmd.arg0(&*os(&words[0]));
        cmd.args(words[1..].iter().map(|w| os(w)));
        // Children see exactly the exported variables. When no exported
        // variable differs from our initial `environ`, inherit `environ`
        // directly without copying.
        if !self.can_passthrough_raw_env(default_path, assignments) {
            self.ensure_env_imported();
            cmd.env_clear();
            if default_path {
                cmd.env("PATH", DEFAULT_COMMAND_PATH);
            }
            for k in &self.exported {
                if default_path && k == "PATH" {
                    continue;
                }
                if let Some(v) = self.var_str(k) {
                    cmd.env(&*os(k), &*os(v));
                } else if matches!(k.as_str(), "LINENO" | "EPOCHSECONDS" | "EPOCHREALTIME") {
                    if let Some(val) = self.var(k) {
                        cmd.env(&*os(k), &*os(&val));
                    }
                }
            }
            for (k, v) in assignments {
                cmd.env(&*os(k), &*os(v));
            }
        }
        match &io.stdin {
            InputStream::Inherit | InputStream::Closed => cmd.stdin(Stdio::inherit()),
            InputStream::File(f) => cmd.stdin(Stdio::from(f.try_clone().map_err(|e| e.to_string())?)),
            InputStream::Pipe(s) => cmd.stdin(stream_stdio(s)),
            InputStream::Bytes(data) => cmd.stdin(Stdio::from(bytes_file(data)?)),
        };
        let active_capture = match (&io.stdout, &io.stderr) {
            (OutputStream::Capture(c), _) | (_, OutputStream::Capture(c)) => Some(c.clone()),
            _ => io.extra.iter().rev().find_map(|&(n, _)| {
                let latest = io.extra.iter().rev().find(|(k, _)| *k == n)?.1.as_ref()?;
                match latest {
                    ExtraFd::Capture(c) => Some(c.clone()),
                    ExtraFd::Fd(_) => None,
                }
            }),
        };
        let mut shared_cap: Option<(io::PipeReader, Capture, OwnedFd)> = None;
        if let Some(cap_buf) = active_capture {
            let (reader, writer) = io::pipe().map_err(|e| e.to_string())?;
            let writer_fd: OwnedFd = writer.into();
            let high_writer = if writer_fd.as_raw_fd() < 10 {
                dup_raw_fd(writer_fd.as_raw_fd()).unwrap_or(writer_fd)
            } else {
                writer_fd
            };
            if matches!(io.stdout, OutputStream::Capture(_)) {
                cmd.stdout(Stdio::from(high_writer.try_clone().map_err(|e| e.to_string())?));
            } else {
                cmd.stdout(out_stdio(&io.stdout));
            }
            if matches!(io.stderr, OutputStream::Capture(_)) {
                cmd.stderr(Stdio::from(high_writer.try_clone().map_err(|e| e.to_string())?));
            } else {
                cmd.stderr(out_stdio(&io.stderr));
            }
            shared_cap = Some((reader, cap_buf, high_writer));
        } else {
            cmd.stdout(out_stdio(&io.stdout));
            cmd.stderr(out_stdio(&io.stderr));
        }
        // Install fds above 2 (and truly close `<&-` / `>&-` on 0..=2) in the
        // child. The source fds are close-on-exec and stay open in `io` until
        // the command is spawned.
        let cap_raw_fd = shared_cap.as_ref().map_or(-1, |c| c.2.as_raw_fd());
        let mut extra: Vec<(i32, i32)> = Vec::new();
        if matches!(io.stdin, InputStream::Closed) {
            extra.push((0, -1));
        }
        if matches!(io.stdout, OutputStream::Closed) {
            extra.push((1, -1));
        }
        if matches!(io.stderr, OutputStream::Closed) {
            extra.push((2, -1));
        }
        extra.extend(
            io.extra
                .iter()
                .map(|(n, f)| {
                    let src = match f {
                        None => -1,
                        Some(ExtraFd::Fd(fd)) => fd.as_raw_fd(),
                        Some(ExtraFd::Capture(_)) => cap_raw_fd,
                    };
                    (*n as i32, src)
                }),
        );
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
        Ok((cmd, shared_cap))
    }

}

pub(super) fn find_on_path(name: &str, path: &str) -> Option<String> {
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
