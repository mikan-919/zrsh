use super::*;

/// Every builtin, for completion; `is_builtin` stays a `match` because it
/// runs on every command. Keep the two in sync (a test checks this side).
pub(crate) const BUILTIN_NAMES: &[&str] = &[
    ":", ".", "break", "cd", "continue", "eval", "exec", "exit", "export", "false", "local", "printf", "pwd", "read",
    "readonly", "return", "set", "shift", "test", "[", "times", "trap", "true", "type", "ulimit", "umask", "unset",
    "wait", "echo", "command", "collect", "getopts", "alias", "unalias", "kill", "builtin", "jobs", "fg", "bg", "hash",
    "fc", "complete", "bindkey",
];

pub(crate) fn is_builtin(name: &str) -> bool {
    matches!(
        name,
        ":" | "." | "break" | "cd" | "continue" | "eval" | "exec" | "exit" | "export"
            | "false" | "local" | "printf" | "pwd" | "read" | "readonly" | "return"
            | "set" | "shift" | "test" | "[" | "times" | "trap" | "true" | "type"
            | "ulimit" | "umask" | "unset" | "wait" | "echo" | "command" | "collect"
            | "getopts" | "alias" | "unalias" | "kill" | "builtin" | "jobs" | "fg"
            | "bg" | "hash" | "fc" | "complete" | "bindkey"
    )
}

/// `raw` is `name` once quoting is removed (`\command`, `'export'`).
pub(super) fn unquoted_is(raw: &str, name: &str) -> bool {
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


/// Index in `hist` of an `fc` operand: a command number, `-N` (N commands
/// back) or a prefix (the newest command starting with it). Numbers past
/// either end are clamped to the oldest or newest command (POSIX).
pub(super) fn fc_index(hist: &[String], base: usize, spec: &str) -> Option<usize> {
    let last = hist.len().checked_sub(1)?;
    if let Some(back) = spec.strip_prefix('-').and_then(|n| n.parse::<usize>().ok()) {
        return Some(last.saturating_sub(back.saturating_sub(1)));
    }
    if let Ok(n) = spec.strip_prefix('+').unwrap_or(spec).parse::<usize>() {
        return Some(n.saturating_sub(base).min(last));
    }
    hist.iter().rposition(|h| h.starts_with(spec))
}


/// POSIX special built-ins: errors in them abort a script, and variable
/// assignments in front of them persist.
pub(super) fn is_special_builtin(name: &str) -> bool {
    matches!(
        name,
        ":" | "." | "break" | "continue" | "eval" | "exec" | "exit" | "export" | "readonly" | "return" | "set" | "shift" | "times" | "trap" | "unset"
    )
}


impl Shell {
    /// `alias [name[=value]...]`: define, or print as `name='value'`.
    pub(super) fn builtin_alias(&mut self, args: &[String], io: &Io) -> Flow {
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
    pub(super) fn builtin_unalias(&mut self, args: &[String], io: &Io) -> Flow {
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


    /// Run builtin `name` after the command's assignments, which stay
    /// afterwards only with `keep` (a special builtin called directly).
    pub(super) fn builtin_with(&mut self, name: &str, args: &[String], assignments: Vec<(String, String)>, keep: bool, io: &Io) -> Flow {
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
                    self.remove_global_value(&k);
                }
            }
        }
        self.status = flow.status;
        flow
    }


    /// `exec cmd...` replaces the shell; `exec` with only redirects makes
    /// them permanent by moving the opened files onto the shell's own fds.
    pub(super) fn exec_builtin(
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
                Ok((child, cap)) => {
                    if let Some((mut reader, buf)) = cap {
                        let _ = reader.read_to_end(&mut buf.borrow_mut());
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
                Ok((mut command, _)) => command.exec(),
                Err(e) => io::Error::new(io::ErrorKind::NotFound, e),
            };
            self.error(&format!("exec: {}: {}", args[0], err), cmd_io);
            let status = if err.kind() == io::ErrorKind::NotFound { 127 } else { 126 };
            return self.fatal(status);
        }
        for (k, v) in assignments {
            self.set_var(k, v.clone());
        }
        let mut apply_exec_fd = |fd: u8| -> Result<(), String> {
            self.save_fd(fd as i32);
            // `exec 0<&-` / `exec 1>&-` / `exec 2>&-`: park an O_CLOEXEC
            // opposite-mode `/dev/null` on 0..=2 so shell builtins get EBADF,
            // fd 0..=2 stays reserved in-process, and `execve` closes it for children.
            let closed_std = match fd {
                0 => matches!(cmd_io.stdin, InputStream::Closed),
                1 => matches!(cmd_io.stdout, OutputStream::Closed),
                2 => matches!(cmd_io.stderr, OutputStream::Closed),
                _ => false,
            };
            if closed_std {
                let null = File::options().read(fd != 0).write(fd == 0).open("/dev/null").map_err(|e| e.to_string())?;
                if unsafe { dup2(null.as_raw_fd(), fd as i32) } < 0 {
                    return Err(io::Error::last_os_error().to_string());
                }
                unsafe { fcntl(fd as i32, F_SETFD, 1) };
                return Ok(());
            }
            // `exec 3>&-` (or `exec 6>&5-`) closes the shell's own fd.
            if fd > 2 && cmd_io.extra.iter().rev().find(|(k, _)| *k == fd).is_some_and(|(_, f)| f.is_none()) {
                unsafe { close(fd as i32) };
                return Ok(());
            }
            fd_of(cmd_io, fd).and_then(|src| {
                if src.as_raw_fd() == fd as i32 {
                    // The copy already landed on `fd`: keep it, inheritable.
                    unsafe { fcntl(src.into_raw_fd(), F_SETFD, 0) };
                    Ok(())
                } else if unsafe { dup2(src.as_raw_fd(), fd as i32) } < 0 {
                    Err(io::Error::last_os_error().to_string())
                } else {
                    Ok(())
                }
            })
        };
        for r in redirects {
            let fds: &[u8] = match r.op {
                RedirectOp::OutputBoth | RedirectOp::AppendBoth => &[1, 2],
                _ => {
                    let fd = r.descriptor.unwrap_or(match r.op {
                        RedirectOp::Input | RedirectOp::InputHereDoc | RedirectOp::DuplicateIn | RedirectOp::ReadWrite => 0,
                        _ => 1,
                    });
                    if let Err(e) = apply_exec_fd(fd) {
                        self.error(&format!("exec: fd {}: {}", fd, e), cmd_io);
                        return Flow::normal(1);
                    }
                    &[]
                }
            };
            for &fd in fds {
                if let Err(e) = apply_exec_fd(fd) {
                    self.error(&format!("exec: fd {}: {}", fd, e), cmd_io);
                    return Flow::normal(1);
                }
            }
        }
        // Close any fd > 2 that was moved-and-closed (e.g. `exec 6>&5-`).
        let mut closed_extra = Vec::new();
        for &(k, ref f) in &cmd_io.extra {
            if k > 2 && f.is_none() && cmd_io.extra.iter().rev().find(|(ek, _)| *ek == k).is_some_and(|(_, ef)| ef.is_none())
                && !closed_extra.contains(&k) {
                    closed_extra.push(k);
                }
        }
        for k in closed_extra {
            self.save_fd(k as i32);
            unsafe { close(k as i32) };
        }
        Flow::normal(0)
    }


    /// Run builtin `name`. A failed write to its standard output makes a
    /// successful status 1 (`type echo >/dev/full`), as in dash. Each call
    /// sees only its own writes: nested builtins (inside `eval`) restore
    /// the flag.
    pub(super) fn builtin(&mut self, name: &str, args: &[String], io: &Io) -> Flow {
        let outer = self.write_failed.replace(false);
        let mut flow = self.run_builtin(name, args, io);
        if self.write_failed.get() && flow.status == 0 {
            self.error(&format!("{}: write error", name), io);
            flow.status = 1;
        }
        self.write_failed.set(outer);
        flow
    }


    pub(super) fn run_builtin(&mut self, name: &str, args: &[String], io: &Io) -> Flow {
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
                let mut rest = args;
                let mut target_var: Option<&str> = None;
                while let Some(a) = rest.first() {
                    if a == "--" {
                        rest = &rest[1..];
                        break;
                    }
                    if a == "-v" {
                        let Some(var) = rest.get(1) else {
                            self.error("printf: -v: option requires an argument", io);
                            return Flow::normal(2);
                        };
                        target_var = Some(var.as_str());
                        rest = &rest[2..];
                    } else if let Some(var) = a.strip_prefix("-v") {
                        target_var = Some(var);
                        rest = &rest[1..];
                    } else {
                        break;
                    }
                }
                if let Some(var) = target_var {
                    if !valid_name(var) {
                        self.error(&format!("printf: `{}': not a valid identifier", var), io);
                        return Flow::normal(2);
                    }
                }
                let Some(fmt) = rest.first() else {
                    self.error("printf: usage: printf [-v var] format [argument...]", io);
                    return Flow::normal(2);
                };
                let (out, mut error) = printf_format(fmt, &rest[1..]);
                if let Some(var) = target_var {
                    if self.readonly.contains(var) {
                        self.error(&format!("printf: {}: is read only", var), io);
                        return Flow::normal(1);
                    }
                    self.set_var(var, decode(&out));
                } else if !self.write_out(io, &out) {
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
                if args.len() > 1 {
                    self.error(&format!("{}: too many arguments", name), io);
                    return self.fatal(2);
                }
                // Statuses wrap modulo 256 (`return -1` is 255); values outside
                // 32-bit signed integers fail with status 1.
                let code = match args.first() {
                    // A bare `exit` ending a trap action exits with the
                    // status from before the trap (POSIX).
                    None if name == "exit" => self.trap_status.unwrap_or(self.status),
                    None => self.status,
                    Some(raw) => {
                        let s = raw.trim();
                        let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
                        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                            self.error(&format!("{}: {}: numeric argument required", name, raw), io);
                            return self.fatal(2);
                        }
                        match s.parse::<i32>() {
                            Ok(n) => n & 0xff,
                            Err(_) => {
                                self.error(&format!("{}: {}: expected a small integer", name, raw), io);
                                return self.fatal(1);
                            }
                        }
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
                    if name == "export" {
                        self.ensure_env_imported();
                    }
                    let set = if name == "export" { &self.exported } else { &self.readonly };
                    let mut keys: Vec<&String> = set.iter().collect();
                    keys.sort();
                    let mut out = String::new();
                    for k in keys {
                        if name == "readonly" {
                            if let Some(vals) = self.array_values(k) {
                                let body = vals.iter().map(|v| quote_value(v)).collect::<Vec<_>>().join(" ");
                                out.push_str(&format!("readonly {}=({})\n", k, body));
                                continue;
                            }
                            if let Some(entries) = self.assoc_entries(k) {
                                let body = entries
                                    .iter()
                                    .map(|(ek, ev)| format!("[{}]={}", quote_value(ek), quote_value(ev)))
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                out.push_str(&format!("readonly {}=({})\n", k, body));
                                continue;
                            }
                        }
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
                        self.mark_unexported(key);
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
                        self.mark_exported(key.to_string());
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
                    if let Some(d) = self.innermost_local_frame(a) {
                        if let Some(l) = self.locals[d].remove(a) {
                            if l.exported {
                                self.mark_exported(a.clone());
                            } else {
                                self.mark_unexported(a);
                            }
                        }
                        self.local_arrays[d].remove(a);
                        self.local_assocs[d].remove(a);
                    } else {
                        self.remove_global_value(a);
                        self.arrays.remove(a);
                        self.assocs.remove(a);
                        self.mark_unexported(a);
                    }
                }
                Flow::normal(0)
            }
            "read" => self.builtin_read(args, io),
            "collect" => self.builtin_collect(args, io),
            "complete" => self.builtin_complete(args, io),
            "bindkey" => self.builtin_bindkey(args, io),
            "test" | "[" => {
                let a = match (name, args.split_last()) {
                    ("[", Some((last, rest))) if last == "]" => rest,
                    ("[", _) => {
                        self.error("[: missing ']'", io);
                        return Flow::normal(2);
                    }
                    _ => args,
                };
                match test_expr(a, &self.opts) {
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
                if path.as_ref().is_some_and(|p| std::fs::metadata(&*os(p)).is_ok_and(|m| m.is_dir())) {
                    self.error(&format!(".: {}: is a directory", file), io);
                    return Flow::normal(1);
                }
                let src = match path.map(|p| std::fs::read(&*os(&p)).map(crate::bytes::decode_vec)) {
                    Some(Ok(src)) => src,
                    _ => {
                        // Special builtin error: a non-interactive shell exits.
                        self.error(&format!(".: cannot open {}", file), io);
                        return self.fatal(2);
                    }
                };
                let saved_pos = (args.len() > 1).then(|| std::mem::replace(&mut self.positional, args[1..].to_vec()));
                let mut ctx = ExecCtx { suppress_errexit: false, in_function: false };
                let flow = self.run_source(&src, 1, io, &mut ctx);
                if let Some(pos) = saved_pos {
                    self.positional = pos;
                }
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
    pub(super) fn builtin_command(&self, args: &[String], io: &Io) -> Flow {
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
    pub(super) fn describe(&self, name: &str, path: &str) -> Option<(String, String)> {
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
    pub(super) fn builtin_hash(&mut self, args: &[String], io: &Io) -> Flow {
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
            Some("-r") => {
                self.error("hash: -r takes no arguments", io);
                Flow::normal(1)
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
    pub(super) fn builtin_fc(&mut self, args: &[String], io: &Io) -> Flow {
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
        let (base, hist) = match ed.try_borrow() {
            Ok(ed) => {
                let (base, entries) = ed.history();
                (base, entries[..entries.len().saturating_sub(1)].to_vec())
            }
            Err(_) => {
                self.error("fc: unavailable while line editor is active", io);
                return Flow::normal(1);
            }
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
    pub(super) fn edit_text(&mut self, who: &str, editor: &str, text: &str, io: &Io) -> Result<String, Flow> {
        let path = std::env::temp_dir().join(format!("zrsh-edit-{}", self.shell_pid()));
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
    pub(super) fn fc_run(&mut self, ed: &Rc<RefCell<crate::editor::Editor>>, cmd: String, io: &Io) -> Flow {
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
    pub(super) fn hash_table_for_path(&mut self) {
        let path = self.var("PATH").unwrap_or_default();
        if path != self.hash_path {
            self.hashed.clear();
            self.hash_path = path;
        }
    }


    /// `cd [-L|-P] [dir|-]`: logical by default (PWD keeps symlinks and `..`
    /// is resolved lexically), CDPATH lookup, OLDPWD/PWD updates.
    pub(super) fn builtin_cd(&mut self, args: &[String], io: &Io) -> Flow {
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
        if !self.readonly.contains("OLDPWD") {
            self.mark_exported("OLDPWD");
        }
        self.set_var("PWD", new.clone());
        if !self.readonly.contains("PWD") {
            self.mark_exported("PWD");
        }
        if print {
            self.write_str(io, &format!("{}\n", new));
        }
        Flow::normal(if unknown && check_pwd { 1 } else { 0 })
    }


    /// PWD when it is an absolute path without `.`/`..` naming the current
    /// directory, otherwise the real path. When the directory was removed
    /// (no real path), PWD as it is, like dash.
    pub(super) fn logical_pwd(&self) -> String {
        let pwd = self.var("PWD").filter(|p| p.starts_with('/') && !p.split('/').any(|c| c == "." || c == ".."));
        match pwd {
            Some(p) if same_dir(&p, ".") => p,
            pwd => std::env::current_dir().map(|p| from_os(p.as_os_str())).ok().or(pwd).unwrap_or_default(),
        }
    }


    /// `getopts optstring name [arg...]`, with OPTIND/OPTARG and grouped
    /// options (`-ab`). A leading `:` in optstring selects silent errors.
    pub(super) fn builtin_getopts(&mut self, args: &[String], io: &Io) -> Flow {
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
            self.set_var("OPTARG", "");
            return finish(self, optind.min(argv.len() + 1), 0, "?", 1);
        };
        if pos == 0 {
            if arg == "--" {
                self.set_var("OPTARG", "");
                return finish(self, optind + 1, 0, "?", 1);
            }
            if !arg.starts_with('-') || arg == "-" {
                self.set_var("OPTARG", "");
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
                    self.set_var("OPTARG", "");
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
                    self.set_var("OPTARG", "");
                    opt = "?".into();
                }
            }
            Some(false) => {
                self.set_var("OPTARG", "");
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
    pub(super) fn builtin_umask(&mut self, args: &[String], io: &Io) -> Flow {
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


    pub(super) fn builtin_times(&self, io: &Io) -> Flow {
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


    pub(super) fn builtin_ulimit(&mut self, args: &[String], io: &Io) -> Flow {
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
        let mut end_opts = false;
        let mut selected: Option<usize> = None;
        let mut value: Option<String> = None;
        for a in args {
            match a.as_str() {
                "--" if !end_opts => end_opts = true,
                "-H" if !end_opts => hard = true,
                "-S" if !end_opts => soft = true,
                "-a" if !end_opts => {
                    if selected.is_some() {
                        self.error("ulimit: cannot combine -a with resource flags", io);
                        return Flow::normal(2);
                    }
                    all = true;
                }
                s if !end_opts && s.starts_with('-') => {
                    match LIMITS.iter().position(|(flag, _, _, _)| *flag == s) {
                        Some(i) => {
                            if all || selected.is_some() {
                                self.error("ulimit: multiple resource flags are not supported", io);
                                return Flow::normal(2);
                            }
                            selected = Some(i);
                        }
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
        let idx = selected.unwrap_or(2); // POSIX default is `-f`.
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
            s => match s.parse::<u64>().ok().and_then(|n| n.checked_mul(scale)).filter(|&b| b != RLIM_INFINITY) {
                Some(bytes) => bytes,
                None => {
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


    pub(super) fn set_positional_params(&mut self, params: Vec<String>) {
        self.positional = params;
        if !self.readonly.contains("OPTIND") {
            self.set_var("OPTIND", "1");
        }
        self.getopts_state = (1, 0);
    }


    /// `set`: no arguments lists variables; `-o`/`+o` alone list options;
    /// `-x`, `-o name`, `+x`, `+o name` toggle; other words (or anything
    /// after `--`) become the positional parameters.
    pub(super) fn builtin_set(&mut self, args: &[String], io: &Io) -> Flow {
        if args.is_empty() {
            self.ensure_env_imported();
            // Visible values (locals and arrays included); only valid names, so
            // the output reads back through eval.
            let mut names: Vec<&String> = self
                .globals
                .keys()
                .chain(self.arrays.keys())
                .chain(self.assocs.keys())
                .chain(self.locals.iter().flat_map(|f| f.keys()))
                .filter(|k| valid_name(k))
                .collect();
            names.sort();
            names.dedup();
            let mut out = String::new();
            for k in names {
                if let Some(vals) = self.array_values(k) {
                    let body = vals.iter().map(|v| quote_value(v)).collect::<Vec<_>>().join(" ");
                    out.push_str(&format!("{}=({})\n", k, body));
                } else if let Some(entries) = self.assoc_entries(k) {
                    let body = entries
                        .iter()
                        .map(|(ek, ev)| format!("[{}]={}", quote_value(ek), quote_value(ev)))
                        .collect::<Vec<_>>()
                        .join(" ");
                    out.push_str(&format!("{}=({})\n", k, body));
                } else if let Some(v) = self.var(k) {
                    out.push_str(&format!("{}={}\n", k, quote_value(&v)));
                }
            }
            self.write_str(io, &out);
            return Flow::normal(0);
        }
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            if a == "--" {
                self.set_positional_params(args[i + 1..].to_vec());
                return Flow::normal(0);
            }
            if a == "-" {
                // POSIX: turn off -x and -v; operands after `-`, if any, replace `$@`.
                self.opts.xtrace = false;
                self.opts.verbose = false;
                if i + 1 < args.len() {
                    self.set_positional_params(args[i + 1..].to_vec());
                }
                return Flow::normal(0);
            }
            let Some(enable) = (if a.starts_with('-') { Some(true) } else if a.starts_with('+') { Some(false) } else { None }) else {
                self.set_positional_params(args[i..].to_vec());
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
        self.opts.by_letter(c)
    }


    pub fn option_by_name(&mut self, name: &str) -> Option<&mut bool> {
        self.opts.by_name(name)
    }


    /// `set -o` (human-readable) or `set +o` (commands that restore them).
    pub(super) fn print_options(&mut self, human: bool, io: &Io) {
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
    pub(super) fn option_letters(&self) -> String {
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
    pub(super) fn builtin_collect(&mut self, args: &[String], io: &Io) -> Flow {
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
                InputStream::Closed => Err(io::Error::from_raw_os_error(9)),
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
        if self.readonly.contains(name) {
            self.error(&format!("collect: {}: is read only", name), io);
            return Flow::normal(1);
        }
        self.set_array(name, values);
        Flow::normal(0)
    }


    /// `read [-r] [name...]`: one logical line (backslash-newline joins lines
    /// unless -r), split by IFS; the last name gets the rest of the line.
    /// Status 1 only at end of input.
    /// `read [-r] [-d delim] [name...]`; `-d ''` reads up to a NUL byte
    /// (POSIX.1-2024).
    pub(super) fn builtin_read(&mut self, args: &[String], io: &Io) -> Flow {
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
        let no_names = names.is_empty();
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
                InputStream::Closed => Err(io::Error::from_raw_os_error(9)),
            };
            match n {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Flow::normal(1),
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
        if no_names {
            let value: String = line.iter().map(|(c, _)| *c).collect();
            self.set_var("REPLY", value);
            return Flow::normal(if eof { 1 } else { 0 });
        }
        let ifs = self.var("IFS").unwrap_or_else(|| " \t\n".into());
        let is_ifs_ws = |c: char| matches!(c, ' ' | '\t' | '\n');
        let is_ws = |&(c, esc): &(char, bool)| !esc && ifs.contains(c) && is_ifs_ws(c);
        let is_nws = |&(c, esc): &(char, bool)| !esc && ifs.contains(c) && !is_ifs_ws(c);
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

    /// `complete [-D func | -r [-D] [cmd...] | cmd... func]`
    pub(super) fn builtin_complete(&mut self, args: &[String], io: &Io) -> Flow {
        if args.is_empty() {
            let mut out = String::new();
            if let Some(df) = &self.default_completion {
                out.push_str(&format!("complete -D {}\n", df));
            }
            let mut pairs: Vec<(&String, &String)> = self.completions.iter().collect();
            pairs.sort_by(|a, b| a.0.cmp(b.0));
            for (cmd, func) in pairs {
                out.push_str(&format!("complete {} {}\n", trace_quote(cmd), func));
            }
            self.write_str(io, &out);
            return Flow::normal(0);
        }
        let mut remove = false;
        let mut default_flag = false;
        let mut i = 0;
        while let Some(a) = args.get(i).filter(|a| a.starts_with('-') && a.len() > 1) {
            i += 1;
            if a == "--" {
                break;
            }
            for c in a[1..].chars() {
                match c {
                    'r' => remove = true,
                    'D' => default_flag = true,
                    _ => {
                        self.error(&format!("complete: -{}: invalid option", c), io);
                        return Flow::normal(2);
                    }
                }
            }
        }
        let rest = &args[i..];
        if remove {
            if !default_flag && rest.is_empty() {
                self.error("complete: -r requires a command name or -D", io);
                return Flow::normal(2);
            }
            if default_flag {
                self.default_completion = None;
            }
            for cmd in rest {
                self.completions.remove(cmd);
            }
            return Flow::normal(0);
        }
        if default_flag {
            if rest.len() != 1 || !valid_name(&rest[0]) {
                self.error("complete: -D requires a valid function name", io);
                return Flow::normal(2);
            }
            self.default_completion = Some(rest[0].clone());
            return Flow::normal(0);
        }
        if rest.len() < 2 {
            self.error("complete: usage: complete [-D func | -r [-D] [cmd...] | cmd... func]", io);
            return Flow::normal(2);
        }
        let (func, cmds) = rest.split_last().unwrap();
        if !valid_name(func) {
            self.error(&format!("complete: {}: invalid function name", func), io);
            return Flow::normal(2);
        }
        if cmds.iter().any(|c| c.is_empty()) {
            self.error("complete: empty command name", io);
            return Flow::normal(2);
        }
        for cmd in cmds {
            self.completions.insert(cmd.clone(), func.clone());
        }
        Flow::normal(0)
    }

    /// `bindkey [-r key... | key func]`
    pub(super) fn builtin_bindkey(&mut self, args: &[String], io: &Io) -> Flow {
        if args.is_empty() {
            let mut pairs = self.keybindings.clone();
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            let mut out = String::new();
            for (k, f) in pairs {
                out.push_str(&format!("bindkey {} {}\n", single_quote(&k), f));
            }
            self.write_str(io, &out);
            return Flow::normal(0);
        }
        let mut remove = false;
        let mut i = 0;
        while let Some(a) = args.get(i).filter(|a| a.starts_with('-') && a.len() > 1) {
            i += 1;
            if a == "--" {
                break;
            }
            for c in a[1..].chars() {
                match c {
                    'r' => remove = true,
                    _ => {
                        self.error(&format!("bindkey: -{}: invalid option", c), io);
                        return Flow::normal(2);
                    }
                }
            }
        }
        let rest = &args[i..];
        if remove {
            if rest.is_empty() {
                self.error("bindkey: -r requires a key specification", io);
                return Flow::normal(2);
            }
            for raw in rest {
                let norm = match normalize_keyspec(raw) {
                    Ok(k) => k,
                    Err(e) => {
                        self.error(&format!("bindkey: {}", e), io);
                        return Flow::normal(2);
                    }
                };
                self.keybindings.retain(|(k, _)| k != &norm);
            }
            return Flow::normal(0);
        }
        if rest.len() != 2 {
            self.error("bindkey: usage: bindkey [-r key... | key func]", io);
            return Flow::normal(2);
        }
        let norm = match normalize_keyspec(&rest[0]) {
            Ok(k) => k,
            Err(e) => {
                self.error(&format!("bindkey: {}", e), io);
                return Flow::normal(2);
            }
        };
        let func = &rest[1];
        if !valid_name(func) {
            self.error(&format!("bindkey: {}: invalid function name", func), io);
            return Flow::normal(2);
        }
        if let Some(existing) = self.keybindings.iter_mut().find(|(k, _)| k == &norm) {
            existing.1 = func.clone();
        } else {
            self.keybindings.push((norm, func.clone()));
        }
        Flow::normal(0)
    }

    /// Execute a completion function in an isolated in-process subshell with
    /// `"$@"` set to `words` and local `reply=()`. Returns `None` on non-zero
    /// status (signaling fallback to default path completion).
    pub(crate) fn run_completion_func(&mut self, func_name: &str, words: &[String]) -> Option<Vec<String>> {
        let body = self.functions.get(func_name)?.clone();
        let sink: Capture = Rc::new(RefCell::new(Vec::new()));
        let io = Io {
            stdin: InputStream::Bytes(Rc::new(RefCell::new(io::Cursor::new(Vec::new())))),
            stdout: OutputStream::Capture(sink.clone()),
            stderr: OutputStream::Capture(sink),
            extra: Vec::new(),
        };
        let out_cell: Rc<RefCell<Option<Vec<String>>>> = Rc::new(RefCell::new(None));
        let out_ref = out_cell.clone();
        let ctx = ExecCtx { suppress_errexit: true, in_function: true };
        let saved_last_subst = self.last_subst_status;
        let saved_subst_fail = self.subst_failure.clone();
        self.run_subshell(&io, &ctx, |sub, c| {
            sub.opts.xtrace = false;
            sub.opts.errexit = false;
            sub.strict = false;
            sub.set_positional_params(words.to_vec());
            sub.push_local_frame();
            sub.make_local_array("reply", false);
            let flow = sub.exec_list(&body, &io, c);
            let status = if matches!(flow.kind, FlowKind::Return | FlowKind::Normal) {
                flow.status
            } else {
                1
            };
            if status == 0 {
                *out_ref.borrow_mut() = Some(sub.array_values("reply").unwrap_or_default());
            }
            Flow::normal(status)
        });
        self.last_subst_status = saved_last_subst;
        self.subst_failure = saved_subst_fail;
        let res = out_cell.borrow_mut().take();
        res
    }

    /// Execute a `bindkey` widget function in the live shell with local
    /// `BUFFER`, `CURSOR`, `LASTHIST`, and `ACCEPT` bindings while preserving `$?` and `"$@"`.
    pub(crate) fn run_widget(&mut self, func_name: &str, buf: &[char], pos: usize, last_hist: &str) -> Option<WidgetOutcome> {
        let body = self.functions.get(func_name)?.clone();
        let saved_status = self.status;
        let saved_xtrace = self.opts.xtrace;
        let saved_errexit = self.opts.errexit;
        let saved_strict = self.strict;
        let saved_last_subst = self.last_subst_status;
        let saved_subst_fail = self.subst_failure.clone();
        let saved_positional = self.positional.clone();
        let forks_before = self.profile.forks;

        self.opts.xtrace = false;
        self.opts.errexit = false;
        self.strict = false;
        let old_buf: String = buf.iter().collect();
        let old_cur = pos.to_string();
        self.push_local_frame();
        self.make_local("BUFFER");
        self.set_var("BUFFER", old_buf.clone());
        self.make_local("CURSOR");
        self.set_var("CURSOR", old_cur.clone());
        self.make_local("LASTHIST");
        self.set_var("LASTHIST", last_hist);
        self.make_local("ACCEPT");
        self.set_var("ACCEPT", "0");
        self.make_local("PUSH_INPUT");
        self.set_var("PUSH_INPUT", "0");
        self.make_local("CLEAR_SCREEN");
        self.set_var("CLEAR_SCREEN", "0");

        let mut ctx = ExecCtx { suppress_errexit: true, in_function: true };
        let _ = self.exec_list(&body, &Io::default(), &mut ctx);

        let new_buf_str = self.var("BUFFER").unwrap_or_default();
        let new_cur_str = self.var("CURSOR").unwrap_or_default();
        let accept = self.var("ACCEPT").as_deref() == Some("1");
        let push_input = self.var("PUSH_INPUT").as_deref() == Some("1");
        let clear_screen = self.var("CLEAR_SCREEN").as_deref() == Some("1");
        self.pop_locals();

        self.positional = saved_positional;
        self.status = saved_status;
        self.opts.xtrace = saved_xtrace;
        self.opts.errexit = saved_errexit;
        self.strict = saved_strict;
        self.last_subst_status = saved_last_subst;
        self.subst_failure = saved_subst_fail;

        let new_buf: Vec<char> = new_buf_str.chars().collect();
        let new_pos = if new_cur_str != old_cur {
            new_cur_str.trim().parse::<usize>().unwrap_or(new_buf.len()).min(new_buf.len())
        } else if new_buf_str != old_buf {
            new_buf.len()
        } else {
            pos.min(new_buf.len())
        };
        Some(WidgetOutcome {
            buf: new_buf,
            pos: new_pos,
            accept,
            push_input,
            clear_screen,
            forked: self.profile.forks > forks_before,
        })
    }
}

pub(crate) struct WidgetOutcome {
    pub buf: Vec<char>,
    pub pos: usize,
    pub accept: bool,
    pub push_input: bool,
    pub clear_screen: bool,
    pub forked: bool,
}

fn parse_one_key(s: &str) -> Option<(String, &str)> {
    let lower_ctrl = s
        .strip_prefix("Ctrl-")
        .or_else(|| s.strip_prefix("ctrl-"))
        .or_else(|| s.strip_prefix("C-"))
        .or_else(|| s.strip_prefix("c-"));
    if let Some(rest) = lower_ctrl {
        let mut it = rest.chars();
        let c = it.next()?;
        let up = c.to_ascii_uppercase();
        if c == '?' {
            return Some(("^?".into(), it.as_str()));
        }
        if matches!(up, '@'..='_') {
            return Some((format!("^{}", up), it.as_str()));
        }
        return None;
    }
    let lower_alt = s
        .strip_prefix("Alt-")
        .or_else(|| s.strip_prefix("alt-"))
        .or_else(|| s.strip_prefix("M-"))
        .or_else(|| s.strip_prefix("m-"));
    if let Some(rest) = lower_alt {
        let mut it = rest.chars();
        let c = it.next()?;
        if c.is_ascii_graphic() {
            return Some((format!("^[{}", c.to_ascii_lowercase()), it.as_str()));
        }
        return None;
    }
    if let Some(rest) = s.strip_prefix("^[") {
        let mut it = rest.chars();
        if let Some(c) = it.next() {
            if c.is_ascii_graphic() {
                return Some((format!("^[{}", c.to_ascii_lowercase()), it.as_str()));
            }
        } else {
            return Some(("^[".into(), ""));
        }
    }
    if let Some(rest) = s.strip_prefix('^') {
        let mut it = rest.chars();
        let c = it.next()?;
        let up = c.to_ascii_uppercase();
        if c == '?' {
            return Some(("^?".into(), it.as_str()));
        }
        if matches!(up, '@'..='_') {
            return Some((format!("^{}", up), it.as_str()));
        }
    }
    None
}

pub(crate) fn normalize_keyspec(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if let Some((k1, rest)) = parse_one_key(s) {
        if rest.is_empty() {
            return Ok(k1);
        }
        if k1 == "^X" {
            let r = rest.trim_start();
            if let Some((k2, tail)) = parse_one_key(r) {
                if tail.is_empty() {
                    return Ok(format!("^X{}", k2));
                }
            }
            let mut it = r.chars();
            if let (Some(c), None) = (it.next(), it.next()) {
                if c.is_ascii_graphic() {
                    return Ok(format!("^X{}", c.to_ascii_lowercase()));
                }
            }
        }
    }
    Err(format!("{}: invalid key specification", raw))
}

