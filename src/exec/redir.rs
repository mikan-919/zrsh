use super::*;

/// Process state an in-process subshell changed, to put back.
#[derive(Clone, Copy)]
pub(super) enum Undo {
    /// A descriptor `exec` changed, and a copy of what it was (-1: closed).
    Fd(i32, i32),
    /// A resource limit `ulimit` changed, and what it was.
    // ponytail: a lowered hard limit cannot be raised again without
    // privileges; fork the subshell if that ever matters.
    Limit(i32, Rlimit),
    /// A signal whose disposition `trap` or `set -m` changed.
    Signal(i32),
}


#[derive(Clone)]
pub(super) enum ExtraFd {
    Fd(Rc<OwnedFd>),
    Capture(Capture),
}

/// Point shell fd `fd` of `io` at `file`. 0–2 replace the standard streams;
/// higher fds are recorded and installed in external children.
pub(super) fn set_fd(io: &mut Io, fd: u8, file: OwnedFd) {
    // Keep shell-owned fds at 10 and above so they never sit on a number a
    // script uses (`exec 4>f` would otherwise close the file it just opened).
    let file = if file.as_raw_fd() < 10 { dup_raw_fd(file.as_raw_fd()).unwrap_or(file) } else { file };
    match fd {
        0 => io.stdin = InputStream::File(file.into()),
        1 => io.stdout = OutputStream::File(file.into()),
        2 => io.stderr = OutputStream::File(file.into()),
        n => io.extra.push((n, Some(ExtraFd::Fd(Rc::new(file))))),
    }
}

pub(super) fn capture_of(io: &Io, n: u8) -> Option<Capture> {
    match n {
        0 => None,
        1 => match &io.stdout {
            OutputStream::Capture(c) => Some(c.clone()),
            _ => None,
        },
        2 => match &io.stderr {
            OutputStream::Capture(c) => Some(c.clone()),
            _ => None,
        },
        _ => match io.extra.iter().rev().find(|(k, _)| *k == n) {
            Some((_, Some(ExtraFd::Capture(c)))) => Some(c.clone()),
            _ => None,
        },
    }
}

/// A new descriptor for what shell fd `n` currently refers to in `io`.
pub(super) fn fd_of(io: &Io, n: u8) -> Result<OwnedFd, String> {
    let cloned = match n {
        0 => match &io.stdin {
            InputStream::Inherit => return dup_raw(0),
            InputStream::File(f) => f.try_clone().map(OwnedFd::from),
            InputStream::Pipe(s) => s.try_clone().map(OwnedFd::from),
            InputStream::Bytes(data) => return bytes_file(data).map(OwnedFd::from),
            InputStream::Closed => return Err(format!("bad file descriptor {}", n)),
        },
        1 | 2 => match if n == 1 { &io.stdout } else { &io.stderr } {
            OutputStream::Inherit => return dup_raw(n),
            OutputStream::File(f) => f.try_clone().map(OwnedFd::from),
            OutputStream::Pipe(s) => s.try_clone().map(OwnedFd::from),
            OutputStream::Capture(_) => return Err(format!("fd {} is captured and cannot be duplicated", n)),
            OutputStream::Closed => return Err(format!("bad file descriptor {}", n)),
        },
        _ => match io.extra.iter().rev().find(|(k, _)| *k == n) {
            Some((_, Some(ExtraFd::Fd(f)))) => f.try_clone(),
            Some((_, Some(ExtraFd::Capture(_)))) => return Err(format!("fd {} is captured and cannot be duplicated", n)),
            Some((_, None)) => return Err(format!("bad file descriptor {}", n)),
            None => return dup_raw(n),
        },
    };
    cloned.map_err(|e| e.to_string())
}

/// Duplicate one of the shell's own descriptors (above the range scripts use).
pub(super) fn dup_raw(n: u8) -> Result<OwnedFd, String> {
    dup_raw_fd(n as i32).ok_or_else(|| format!("bad file descriptor {}", n))
}

pub(super) fn dup_raw_fd(n: i32) -> Option<OwnedFd> {
    let fd = unsafe { fcntl(n, F_DUPFD_CLOEXEC, 10) };
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// `src>&target` / `src<&target`, including `-` to close and `N-` to move.
pub(super) fn dup_fd(src: u8, target: &str, io: &mut Io) -> Result<(), String> {
    if target == "-" {
        match src {
            0 => io.stdin = InputStream::Closed,
            1 => io.stdout = OutputStream::Closed,
            2 => io.stderr = OutputStream::Closed,
            n => io.extra.push((n, None)),
        }
        return Ok(());
    }
    if let Some(num_str) = target.strip_suffix('-') {
        if let Ok(n) = num_str.parse::<u8>() {
            dup_fd(src, num_str, io)?;
            if n != src {
                dup_fd(n, "-", io)?;
            }
            return Ok(());
        }
    }
    let target: u8 = target.parse().map_err(|_| format!("bad fd number '{}'", target))?;
    if src == target {
        return Ok(());
    }
    if let Some(cap) = capture_of(io, target) {
        match src {
            0 => return Err(format!("fd {} is captured and cannot be duplicated to stdin", target)),
            1 => io.stdout = OutputStream::Capture(cap),
            2 => io.stderr = OutputStream::Capture(cap),
            n => io.extra.push((n, Some(ExtraFd::Capture(cap)))),
        }
        return Ok(());
    }
    match (src, target) {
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
pub(super) fn bytes_file(data: &RefCell<Cursor<Vec<u8>>>) -> Result<File, String> {
    let mut rest = Vec::new();
    let _ = data.borrow_mut().read_to_end(&mut rest);
    let fd = unsafe { memfd_create(c"zrsh-stdin".as_ptr().cast(), MFD_CLOEXEC) };
    if fd < 0 {
        return Err(format!("memfd_create: {}", io::Error::last_os_error()));
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(&rest).map_err(|e| e.to_string())?;
    file.rewind().map_err(|e| e.to_string())?;
    Ok(file)
}


pub(super) enum InputStream {
    Inherit,
    File(File),
    Pipe(UnixStream),
    /// Shared so `while read` over a here-doc advances one position.
    Bytes(Rc<RefCell<Cursor<Vec<u8>>>>),
    Closed,
}

pub(super) enum OutputStream {
    Inherit,
    File(File),
    Pipe(UnixStream),
    Capture(Capture),
    Closed,
}

impl Clone for InputStream {
    fn clone(&self) -> Self {
        match self {
            InputStream::Inherit => InputStream::Inherit,
            InputStream::File(f) => InputStream::File(f.try_clone().expect("clone file")),
            InputStream::Pipe(s) => InputStream::Pipe(s.try_clone().expect("clone pipe")),
            InputStream::Bytes(c) => InputStream::Bytes(Rc::clone(c)),
            InputStream::Closed => InputStream::Closed,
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
            OutputStream::Closed => OutputStream::Closed,
        }
    }
}

#[derive(Clone)]
pub(super) struct Io {
    pub(super) stdin: InputStream,
    pub(super) stdout: OutputStream,
    pub(super) stderr: OutputStream,
    /// Redirected fds above 2, latest last; `None` means closed (`3>&-`).
    pub(super) extra: Vec<(u8, Option<ExtraFd>)>,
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

pub(super) fn stream_stdio(stream: &UnixStream) -> Stdio {
    let fd = stream.try_clone().expect("clone pipe").into_raw_fd();
    Stdio::from(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub(super) fn out_stdio(stream: &OutputStream) -> Stdio {
    match stream {
        OutputStream::Inherit | OutputStream::Closed => Stdio::inherit(),
        OutputStream::File(f) => Stdio::from(f.try_clone().expect("clone output file")),
        OutputStream::Pipe(s) => stream_stdio(s),
        OutputStream::Capture(_) => Stdio::piped(),
    }
}


impl Shell {
    pub(super) fn apply_redirects(&mut self, redirects: &[Redirect], io: &mut Io) -> Option<Flow> {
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
            let effective_op = if r.op == RedirectOp::DuplicateOut
                && r.descriptor.is_none()
                && target != "-"
                && target.parse::<u8>().is_err()
                && target.strip_suffix('-').and_then(|s| s.parse::<u8>().ok()).is_none()
            {
                RedirectOp::OutputBoth
            } else {
                r.op
            };
            let fd = r.descriptor.unwrap_or(match effective_op {
                RedirectOp::Input | RedirectOp::InputHereDoc | RedirectOp::DuplicateIn | RedirectOp::ReadWrite => 0,
                _ => 1,
            });
            // `set -C`: `>` and `&>` must not overwrite an existing regular file.
            if matches!(effective_op, RedirectOp::Output | RedirectOp::OutputBoth)
                && self.opts.noclobber
                && std::fs::metadata(&*os(&target)).is_ok_and(|m| m.is_file())
            {
                self.error(&format!("{}: cannot overwrite existing file", target), io);
                return Some(Flow::normal(1));
            }
            let result = match effective_op {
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
                    .append(effective_op == RedirectOp::Append)
                    .truncate(effective_op != RedirectOp::Append)
                    .open(&*os(&target))
                    .map(|f| set_fd(io, fd, f.into()))
                    .map_err(|e| format!("cannot open {}: {}", target, e)),
                RedirectOp::OutputBoth | RedirectOp::AppendBoth => OpenOptions::new()
                    .write(true)
                    .create(true)
                    .append(effective_op == RedirectOp::AppendBoth)
                    .truncate(effective_op != RedirectOp::AppendBoth)
                    .open(&*os(&target))
                    .and_then(|f| {
                        let f2 = f.try_clone()?;
                        set_fd(io, 1, f.into());
                        set_fd(io, 2, f2.into());
                        Ok(())
                    })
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


    /// In an in-process subshell, note process state about to change, the
    /// first time only, so the subshell can put it back when it ends.
    pub(super) fn undo_later(&mut self, change: impl FnOnce() -> Undo, same: impl Fn(&Undo) -> bool) {
        if let Some(list) = &mut self.subshell_undo {
            if !list.iter().any(same) {
                list.push(change());
            }
        }
    }


    /// Before `exec` changes shell fd `fd`: keep a copy of it.
    pub(super) fn save_fd(&mut self, fd: i32) {
        self.undo_later(|| Undo::Fd(fd, unsafe { fcntl(fd, F_DUPFD_CLOEXEC, 10) }), |u| matches!(u, Undo::Fd(n, _) if *n == fd));
    }


    /// Before the disposition of `sig` changes.
    pub(super) fn save_signal(&mut self, sig: i32) {
        self.undo_later(|| Undo::Signal(sig), |u| matches!(u, Undo::Signal(n) if *n == sig));
    }


    /// Put back what an in-process subshell changed, newest first.
    pub(super) fn undo(&mut self, list: Vec<Undo>) {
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

}

/// `2>&1`, `>out`, `<<EOF` as written, for `job_text`.
pub(super) fn redirect_text(r: &Redirect) -> String {
    let op = match r.op {
        RedirectOp::Input => "<",
        RedirectOp::Output => ">",
        RedirectOp::Append => ">>",
        RedirectOp::InputHereDoc => "<<",
        RedirectOp::DuplicateOut => ">&",
        RedirectOp::DuplicateIn => "<&",
        RedirectOp::Clobber => ">|",
        RedirectOp::ReadWrite => "<>",
        RedirectOp::OutputBoth => "&>",
        RedirectOp::AppendBoth => "&>>",
    };
    let target = match &r.target {
        RedirectTarget::Word(w) => w.raw.as_str(),
        RedirectTarget::HereDoc { delim, .. } => delim.as_str(),
    };
    format!("{}{}{}", r.descriptor.map_or(String::new(), |d| d.to_string()), op, target)
}
