use super::*;

/// POSIX `test`: up to four arguments follow the fixed argument-count rules;
/// longer expressions use `!`, `-a` (binds tighter), `-o` and parentheses.
pub(super) fn test_expr(args: &[String], opts: &Options) -> Result<bool, String> {
    let a: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    match a.as_slice() {
        [] => Ok(false),
        [x] => Ok(!x.is_empty()),
        ["!", x] => Ok(x.is_empty()),
        [op, x] if is_test_unary(op) => test_unary(op, x, opts),
        [_, _] => Err(format!("{}: unary operator expected", a[0])),
        [x, op, y] if is_test_binary(op) => test_binary(x, op, y),
        // Three arguments: `-a`/`-o` in the middle are binary too (`[ -z -a -a ]`).
        [x, "-a", y] => Ok(!x.is_empty() && !y.is_empty()),
        [x, "-o", y] => Ok(!x.is_empty() || !y.is_empty()),
        ["!", x, y] => test_expr(&[x.to_string(), y.to_string()], opts).map(|v| !v),
        ["(", x, ")"] => Ok(!x.is_empty()),
        ["!", ..] if a.len() == 4 => test_expr(&args[1..], opts).map(|v| !v),
        ["(", x, y, ")"] => test_expr(&[x.to_string(), y.to_string()], opts),
        _ => {
            let mut p = TestParser { a: &a, pos: 0, opts };
            let v = p.or()?;
            if p.pos != a.len() {
                return Err(format!("{}: unexpected argument", a[p.pos]));
            }
            Ok(v)
        }
    }
}

pub(super) struct TestParser<'a> {
    pub(super) a: &'a [&'a str],
    pub(super) pos: usize,
    pub(super) opts: &'a Options,
}

impl<'a> TestParser<'a> {
    pub(super) fn peek(&self, k: usize) -> Option<&'a str> {
        self.a.get(self.pos + k).copied()
    }
    pub(super) fn or(&mut self) -> Result<bool, String> {
        let mut v = self.and()?;
        while self.peek(0) == Some("-o") {
            self.pos += 1;
            v |= self.and()?;
        }
        Ok(v)
    }
    pub(super) fn and(&mut self) -> Result<bool, String> {
        let mut v = self.not()?;
        while self.peek(0) == Some("-a") {
            self.pos += 1;
            v &= self.not()?;
        }
        Ok(v)
    }
    pub(super) fn not(&mut self) -> Result<bool, String> {
        if self.peek(0) == Some("!") && self.peek(1).is_some() {
            self.pos += 1;
            return Ok(!self.not()?);
        }
        self.primary()
    }
    pub(super) fn primary(&mut self) -> Result<bool, String> {
        let Some(first) = self.peek(0) else {
            return Err("argument expected".into());
        };
        if first == "(" {
            self.pos += 1;
            let v = self.or()?;
            if self.peek(0) != Some(")") {
                return Err("')' expected".into());
            }
            self.pos += 1;
            return Ok(v);
        }
        if let (Some(op), Some(y)) = (self.peek(1), self.peek(2)) {
            if is_test_binary(op) {
                self.pos += 3;
                return test_binary(first, op, y);
            }
        }
        // When three tokens remain before end or `)` with `-a`/`-o` in the
        // middle, parse `x -a y` as binary AND/OR like the 3-argument rule.
        let three_arg_bool = matches!(self.peek(1), Some("-a" | "-o"))
            && matches!(self.peek(2), Some(y) if y != ")")
            && matches!(self.peek(3), None | Some(")"));
        if !three_arg_bool {
            if let (true, Some(x)) = (is_test_unary(first), self.peek(1)) {
                self.pos += 2;
                return test_unary(first, x, self.opts);
            }
        }
        self.pos += 1;
        Ok(!first.is_empty())
    }
}

pub(super) fn is_test_unary(op: &str) -> bool {
    matches!(
        op,
        "-a" | "-b" | "-c" | "-d" | "-e" | "-f" | "-g" | "-G" | "-h" | "-k" | "-L" | "-n" | "-o"
            | "-O" | "-p" | "-r" | "-S" | "-s" | "-t" | "-u" | "-w" | "-x" | "-z"
    )
}

pub(super) fn is_test_binary(op: &str) -> bool {
    matches!(
        op,
        "=" | "==" | "!=" | "<" | ">" | "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" | "-nt"
            | "-ot" | "-ef"
    )
}

pub(super) fn test_unary(op: &str, x: &str, opts: &Options) -> Result<bool, String> {
    let meta = || std::fs::metadata(&*os(x)).ok();
    let mode = || meta().map_or(0, |m| m.mode());
    let can = |how: i32| {
        let Ok(path) = std::ffi::CString::new(encode(x)) else { return false };
        unsafe { access(path.as_ptr() as *const u8, how) == 0 }
    };
    Ok(match op {
        "-n" => !x.is_empty(),
        "-z" => x.is_empty(),
        // `-a file` and `-o optname`: as in ksh, bash and zsh.
        "-o" => match x {
            "interactive" => opts.interactive,
            "stdin" => opts.stdin,
            _ => opts.clone().by_name(x).copied().unwrap_or(false),
        },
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
        "-k" => mode() & 0o1000 != 0,
        "-u" => mode() & 0o4000 != 0,
        "-O" => meta().is_some_and(|m| m.uid() == unsafe { geteuid() }),
        "-G" => meta().is_some_and(|m| m.gid() == unsafe { getegid() }),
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

pub(super) fn test_binary(x: &str, op: &str, y: &str) -> Result<bool, String> {
    let int = |s: &str| s.trim().parse::<i64>().map_err(|_| format!("{}: integer expression expected", s));
    let mtime = |p: &str| std::fs::metadata(&*os(p)).and_then(|m| m.modified()).ok();
    Ok(match op {
        "=" | "==" => x == y,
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
