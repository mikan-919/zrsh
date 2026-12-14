//! Line editor for an interactive shell reading from a terminal: emacs-style
//! editing, history, completion, highlighting and spec warnings. It only
//! reads input and looks at the shell's state; what runs is exactly what was
//! typed (spec §1, principles 3 and 4). Pipes keep the plain reader in
//! `Shell::read_line`.

use crate::ast::{SimpleCommand, Stmt};
use crate::exec::{is_builtin, HashSet, Shell, BUILTIN_NAMES, INTERRUPTED};
use crate::parser::{is_reserved_word, subst_end, token_spans, Tok};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::SystemTime;

// Linux termios / ioctl / poll ABI (x86_64 and aarch64).
#[repr(C)]
#[derive(Clone, Copy)]
struct Termios {
    iflag: u32,
    oflag: u32,
    cflag: u32,
    lflag: u32,
    line: u8,
    cc: [u8; 32],
    ispeed: u32,
    ospeed: u32,
}

#[repr(C)]
struct Winsize {
    rows: u16,
    cols: u16,
    xpixel: u16,
    ypixel: u16,
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

extern "C" {
    fn tcgetattr(fd: i32, t: *mut Termios) -> i32;
    fn tcsetattr(fd: i32, action: i32, t: *const Termios) -> i32;
    fn ioctl(fd: i32, request: u64, ...) -> i32;
    fn poll(fds: *mut PollFd, n: u64, timeout: i32) -> i32;
    fn read(fd: i32, buf: *mut std::ffi::c_void, n: usize) -> isize;
    fn signal(sig: i32, handler: usize) -> usize;
}

const ISIG: u32 = 0o1;
const ICANON: u32 = 0o2;
const ECHO: u32 = 0o10;
const IEXTEN: u32 = 0o100000;
const ICRNL: u32 = 0o400;
const IXON: u32 = 0o2000;
const VTIME: usize = 5;
const VMIN: usize = 6;
const TCSADRAIN: i32 = 1;
const TIOCGWINSZ: u64 = 0x5413;
const POLLIN: i16 = 1;
const SIGCONT: i32 = 18;
const SIGWINCH: i32 = 28;

static WINCH: AtomicBool = AtomicBool::new(false);
static CONT: AtomicBool = AtomicBool::new(false);

extern "C" fn on_winch(_: i32) {
    WINCH.store(true, SeqCst);
}

extern "C" fn on_cont(_: i32) {
    CONT.store(true, SeqCst);
}

fn term_cols() -> usize {
    let mut ws = Winsize { rows: 0, cols: 0, xpixel: 0, ypixel: 0 };
    if unsafe { ioctl(2, TIOCGWINSZ, &mut ws as *mut Winsize) } == 0 && ws.cols > 0 {
        ws.cols as usize
    } else {
        80
    }
}

fn out(s: &str) {
    if !cfg!(test) {
        let _ = std::io::stderr().write_all(s.as_bytes());
    }
}

/// Alert the terminal (vi mode, for a command that cannot be done).
fn bell() {
    out("\x07");
}

// ---------------------------------------------------------------- width

/// Terminal columns `c` takes: 2 for East Asian wide and fullwidth
/// characters (and control characters, shown as `^X`), 0 for combining marks.
// ponytail: hand-picked ranges, not the full Unicode tables; emoji
// presentation sequences and newer scripts may be off by a column.
pub(crate) fn char_width(c: char) -> usize {
    let u = c as u32;
    if u < 0x20 || u == 0x7f {
        return 2;
    }
    if u < 0x300 {
        return 1;
    }
    const ZERO: &[(u32, u32)] = &[
        (0x300, 0x36f), (0x483, 0x489), (0x591, 0x5bd), (0x610, 0x61a), (0x64b, 0x65f),
        (0xe31, 0xe31), (0xe34, 0xe3a), (0xe47, 0xe4e), (0x1ab0, 0x1aff), (0x1dc0, 0x1dff),
        (0x200b, 0x200f), (0x2028, 0x202e), (0x2060, 0x2064), (0x20d0, 0x20ff), (0x302a, 0x302d),
        (0x3099, 0x309a), (0xfe00, 0xfe0f), (0xfe20, 0xfe2f), (0xfeff, 0xfeff), (0xe0100, 0xe01ef),
    ];
    const WIDE: &[(u32, u32)] = &[
        (0x1100, 0x115f), (0x231a, 0x231b), (0x2329, 0x232a), (0x23e9, 0x23ec), (0x23f0, 0x23f0),
        (0x23f3, 0x23f3), (0x25fd, 0x25fe), (0x2614, 0x2615), (0x2648, 0x2653), (0x267f, 0x267f),
        (0x2693, 0x2693), (0x26a1, 0x26a1), (0x26aa, 0x26ab), (0x26bd, 0x26be), (0x26c4, 0x26c5),
        (0x26ce, 0x26ce), (0x26d4, 0x26d4), (0x26ea, 0x26ea), (0x26f2, 0x26f3), (0x26f5, 0x26f5),
        (0x26fa, 0x26fa), (0x26fd, 0x26fd), (0x2705, 0x2705), (0x270a, 0x270b), (0x2728, 0x2728),
        (0x274c, 0x274c), (0x274e, 0x274e), (0x2753, 0x2755), (0x2757, 0x2757), (0x2795, 0x2797),
        (0x27b0, 0x27b0), (0x27bf, 0x27bf), (0x2b1b, 0x2b1c), (0x2b50, 0x2b50), (0x2b55, 0x2b55),
        (0x2e80, 0x303e), (0x3041, 0x33ff), (0x3400, 0x4dbf), (0x4e00, 0x9fff), (0xa000, 0xa4cf),
        (0xa960, 0xa97f), (0xac00, 0xd7a3), (0xf900, 0xfaff), (0xfe10, 0xfe19), (0xfe30, 0xfe6f),
        (0xff00, 0xff60), (0xffe0, 0xffe6), (0x16fe0, 0x16fe4), (0x17000, 0x18aff), (0x1b000, 0x1b2ff),
        (0x1f004, 0x1f004), (0x1f0cf, 0x1f0cf), (0x1f18e, 0x1f18e), (0x1f191, 0x1f19a), (0x1f200, 0x1f251),
        (0x1f300, 0x1f64f), (0x1f680, 0x1f6ff), (0x1f900, 0x1f9ff), (0x1fa70, 0x1faff), (0x20000, 0x3fffd),
    ];
    let within = |t: &[(u32, u32)]| t.binary_search_by(|&(a, b)| if b < u { std::cmp::Ordering::Less } else if a > u { std::cmp::Ordering::Greater } else { std::cmp::Ordering::Equal }).is_ok();
    if within(ZERO) {
        0
    } else if within(WIDE) {
        2
    } else {
        1
    }
}

fn str_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// The prompt as the terminal shows it: escape sequences (`ESC [ ... final`,
/// `ESC ] ... BEL`) take no columns.
fn visible(prompt: &str) -> String {
    let mut v = String::new();
    let mut it = prompt.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            v.push(c);
            continue;
        }
        match it.next() {
            Some('[') => {
                for d in it.by_ref() {
                    if ('\x40'..='\x7e').contains(&d) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(d) = it.next() {
                    if d == '\x07' || (d == '\x1b' && it.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    v
}

/// Where the cursor is after writing `text` from `at` on a terminal `cols`
/// wide: (row, col). `col == cols` means the terminal is waiting to wrap; a
/// wide character that does not fit goes to the next row whole.
fn advance(mut at: (usize, usize), text: impl Iterator<Item = char>, cols: usize) -> (usize, usize) {
    for c in text {
        match c {
            '\n' => at = (at.0 + 1, 0),
            '\r' => at.1 = 0,
            _ => {
                let w = char_width(c);
                if at.1 + w > cols {
                    at = (at.0 + 1, 0);
                }
                at.1 += w;
            }
        }
    }
    at
}

/// Where the terminal shows a cursor at `at` (a pending wrap is on the next row).
fn shown(at: (usize, usize), cols: usize) -> (usize, usize) {
    if at.1 >= cols {
        (at.0 + 1, 0)
    } else {
        at
    }
}

// ---------------------------------------------------------------- highlighting

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Style {
    Plain,
    Command,
    Missing,
    Keyword,
    Str,
    Var,
    Comment,
    Op,
}

impl Style {
    fn sgr(self) -> &'static str {
        match self {
            Style::Plain => "0",
            Style::Command => "32",
            Style::Missing => "31",
            Style::Keyword => "35",
            Style::Str => "33",
            Style::Var => "36",
            Style::Comment => "90",
            Style::Op => "34",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Role {
    Command,
    Keyword,
    Arg,
}

fn is_assignment(raw: &str) -> bool {
    raw.split_once('=').is_some_and(|(name, _)| {
        name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// What each token is to the grammar, as far as the editor cares: a command
/// name, a reserved word, or anything else. Also whether a word starting
/// after the last token would be in command position.
fn roles(spans: &[(Tok, usize, usize)]) -> (Vec<Role>, bool) {
    let mut cmd = true;
    let mut redirect = false;
    let mut name_next = false; // after `for` / `case`
    let mut in_next = false; // `in` / `do` may follow
    let mut after_rbrace = false; // adjacent `} catch` / `} always` (spec §3.2)
    let mut catch_var = false; // optional `e` after `catch`
    let mut roles = Vec::with_capacity(spans.len());
    for (tok, _, _) in spans {
        let mut role = Role::Arg;
        match tok {
            Tok::Op(op) => {
                in_next = false;
                catch_var = false;
                after_rbrace = op == "}";
                match op.as_str() {
                    "<" | ">" | ">>" | "<&" | ">&" | "<>" | ">|" | "<<" | "&>" | "&>>" => redirect = true,
                    "{" | "}" | "!" => {
                        role = Role::Keyword;
                        cmd = true;
                    }
                    _ => cmd = true,
                }
            }
            Tok::Nl => {
                after_rbrace = false;
                catch_var = false;
                cmd = true;
            }
            Tok::Word(w) => {
                let raw = w.raw.as_str();
                if redirect {
                    redirect = false;
                    after_rbrace = false;
                } else if after_rbrace && (raw == "catch" || raw == "always") {
                    role = Role::Keyword;
                    after_rbrace = false;
                    catch_var = raw == "catch";
                    cmd = false;
                } else if catch_var {
                    catch_var = false;
                } else if in_next && (raw == "in" || raw == "do") {
                    role = Role::Keyword;
                    in_next = false;
                    cmd = raw == "do";
                } else if name_next {
                    name_next = false;
                    in_next = true;
                } else if cmd && is_reserved_word(raw) {
                    role = Role::Keyword;
                    match raw {
                        "for" | "case" => {
                            name_next = true;
                            cmd = false;
                        }
                        "fi" | "done" | "esac" | "}" => cmd = false,
                        _ => {}
                    }
                } else if cmd && is_assignment(raw) {
                } else if cmd {
                    role = Role::Command;
                    cmd = false;
                } else {
                    in_next = false;
                }
                if role != Role::Keyword || (raw != "catch" && raw != "always") {
                    after_rbrace = false;
                }
            }
            Tok::IoNumber(_) | Tok::HereDoc(_) | Tok::Error(_) => {
                after_rbrace = false;
            }
        }
        roles.push(role);
    }
    (roles, cmd)
}

/// End of the expansion starting at `i` (`$name`, `$1`, `${...}`, `$(...)`,
/// backquotes), at most `end`; `in_dq` inside double quotes.
fn expansion_end(chars: &[char], i: usize, end: usize, in_dq: bool) -> usize {
    let next = chars.get(i + 1).copied();
    if chars[i] == '`' || matches!(next, Some('(' | '{')) {
        return subst_end(chars, i, in_dq).unwrap_or(end).min(end);
    }
    match next {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {
            let mut j = i + 1;
            while j < end && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            j
        }
        Some(c) if c.is_ascii_digit() || "@*#?$!-".contains(c) => (i + 2).min(end),
        _ => i + 1,
    }
}

/// Colour a `$` / `` ` `` expansion at `i..end`, recursively highlighting
/// commands inside `$(...)` (excluding `$((...))` arithmetic).
fn style_expansion(chars: &[char], i: usize, end: usize, in_dq: bool, styles: &mut [Style], found: &dyn Fn(&str) -> bool) {
    if chars[i] == '$' && chars.get(i + 1) == Some(&'(') && chars.get(i + 2) != Some(&'(') {
        styles[i..(i + 2).min(end)].fill(Style::Var);
        let closed = end > i + 2 && chars.get(end - 1) == Some(&')') && subst_end(&chars[..end], i, in_dq) == Some(end);
        let inner_end = if closed { end - 1 } else { end };
        if closed {
            styles[end - 1] = Style::Var;
        }
        if i + 2 < inner_end {
            let sub = highlight(&chars[i + 2..inner_end], found);
            styles[i + 2..inner_end].copy_from_slice(&sub);
        }
    } else {
        styles[i..end].fill(Style::Var);
    }
}

/// Colour the quotes and expansions inside the word at `s..e`.
fn style_word(chars: &[char], s: usize, e: usize, styles: &mut [Style], found: &dyn Fn(&str) -> bool) {
    let mut i = s;
    while i < e {
        match chars[i] {
            '\\' => i += 2,
            '\'' => {
                let end = (i + 1..e).find(|&j| chars[j] == '\'').map_or(e, |j| j + 1);
                styles[i..end].fill(Style::Str);
                i = end;
            }
            '"' => {
                styles[i] = Style::Str;
                i += 1;
                while i < e && chars[i] != '"' {
                    match chars[i] {
                        '\\' => {
                            styles[i..(i + 2).min(e)].fill(Style::Str);
                            i += 2;
                        }
                        '$' | '`' => {
                            let end = expansion_end(chars, i, e, true);
                            style_expansion(chars, i, end, true, styles, found);
                            i = end;
                        }
                        _ => {
                            styles[i] = Style::Str;
                            i += 1;
                        }
                    }
                }
                if i < e {
                    styles[i] = Style::Str;
                }
                i += 1;
            }
            '$' if chars.get(i + 1) == Some(&'\'') => {
                let mut j = i + 2;
                while j < e && chars[j] != '\'' {
                    j += if chars[j] == '\\' {
                        if chars.get(j + 1) == Some(&'c') {
                            if chars.get(j + 2) == Some(&'\\') { 4 } else { 3 }
                        } else {
                            2
                        }
                    } else {
                        1
                    };
                }
                let end = (j + 1).min(e);
                styles[i..end].fill(Style::Str);
                i = end;
            }
            '$' | '`' => {
                let end = expansion_end(chars, i, e, false);
                style_expansion(chars, i, end, false, styles, found);
                i = end;
            }
            _ => i += 1,
        }
    }
}

/// Comments in the blanks between tokens.
fn style_gap(chars: &[char], s: usize, e: usize, styles: &mut [Style]) {
    let mut i = s;
    while i < e {
        if chars[i] == '#' {
            let end = (i..e).find(|&j| chars[j] == '\n').unwrap_or(e);
            styles[i..end].fill(Style::Comment);
            i = end;
        }
        i += 1;
    }
}

/// A style per char of `chars`, from the shell's own tokenizer. `found`
/// says whether a command name resolves.
pub(crate) fn highlight(chars: &[char], found: &dyn Fn(&str) -> bool) -> Vec<Style> {
    let src: String = chars.iter().collect();
    let spans = token_spans(&src);
    let (roles, _) = roles(&spans);
    let n = chars.len();
    let mut styles = vec![Style::Plain; n];
    let mut prev = 0;
    for ((tok, s, e), role) in spans.iter().zip(roles) {
        let (s, e) = ((*s).min(n), (*e).min(n));
        if s > prev {
            style_gap(chars, prev, s, &mut styles);
        }
        prev = prev.max(e);
        match tok {
            Tok::Op(_) | Tok::IoNumber(_) => {
                styles[s..e].fill(if role == Role::Keyword { Style::Keyword } else { Style::Op });
            }
            Tok::Nl if e > s + 1 => styles[s + 1..e].fill(Style::Str), // here-document body
            Tok::Error(_) => style_word(chars, s, e, &mut styles, found),
            Tok::Word(w) => match role {
                Role::Keyword => styles[s..e].fill(Style::Keyword),
                Role::Command if !w.raw.contains(['$', '`']) => {
                    styles[s..e].fill(if found(&dequote(&w.raw)) { Style::Command } else { Style::Missing });
                }
                _ => style_word(chars, s, e, &mut styles, found),
            },
            _ => {}
        }
    }
    if n > prev {
        style_gap(chars, prev, n, &mut styles);
    }
    styles
}

/// Remove quotes and backslashes (enough for names and paths being typed).
fn dequote(raw: &str) -> String {
    let mut s = String::with_capacity(raw.len());
    let mut quote = None;
    let mut it = raw.chars();
    while let Some(c) = it.next() {
        match (c, quote) {
            ('\'' | '"', None) => quote = Some(c),
            (q, Some(open)) if q == open => quote = None,
            ('\\', Some('\'')) => s.push(c),
            ('\\', _) => s.extend(it.next()),
            _ => s.push(c),
        }
    }
    s
}

/// Backslash-quote what the shell would otherwise treat specially.
fn quote(s: &str) -> String {
    let mut q = String::with_capacity(s.len());
    for (i, c) in s.chars().enumerate() {
        if " \t\n\"'\\$`*?[](){}<>&|;!".contains(c) || (i == 0 && matches!(c, '#' | '~')) {
            q.push('\\');
        }
        q.push(c);
    }
    q
}

// ---------------------------------------------------------------- PATH cache

/// Executable names on `PATH`, rescanned when `PATH` or a directory's mtime
/// changes (checked once per prompt).
#[derive(Default)]
pub(crate) struct PathCache {
    active_path: String,
    scanned_path: String,
    stamps: Vec<Option<SystemTime>>,
    names: HashSet<String>,
    /// Per-prompt memoized single-name lookups so drawing a prompt or typing
    /// commands never scans `/mnt/c/...` (WSL 9P) until `<Tab>` completion.
    checked: std::cell::RefCell<crate::exec::HashMap<String, bool>>,
}

impl PathCache {
    fn begin_prompt(&mut self, path: &str) {
        self.checked.borrow_mut().clear();
        if self.active_path != path {
            self.active_path.clear();
            self.active_path.push_str(path);
        }
    }

    fn has_executable(&self, name: &str) -> bool {
        if self.names.contains(name)
            && (self.active_path.is_empty() || self.scanned_path == self.active_path)
        {
            return true;
        }
        if self.active_path.is_empty() {
            return false;
        }
        if let Some(&hit) = self.checked.borrow().get(name) {
            return hit;
        }
        let mut hit = false;
        for d in self.active_path.split(':') {
            let d = if d.is_empty() { "." } else { d };
            if is_executable(&Path::new(d).join(name)) {
                hit = true;
                break;
            }
        }
        self.checked.borrow_mut().insert(name.to_string(), hit);
        hit
    }

    fn refresh(&mut self, path: &str) {
        let dirs: Vec<&str> = path.split(':').map(|d| if d.is_empty() { "." } else { d }).collect();
        let stamps: Vec<_> = dirs.iter().map(|d| std::fs::metadata(d).and_then(|m| m.modified()).ok()).collect();
        if path == self.scanned_path && stamps == self.stamps {
            return;
        }
        self.names.clear();
        let mut seen_dirs = HashSet::default();
        for d in dirs {
            if !seen_dirs.insert(d) {
                continue;
            }
            let is_wsl_drvfs = d.as_bytes().starts_with(b"/mnt/")
                && d.as_bytes().get(5).is_some_and(|b| b.is_ascii_lowercase())
                && d.as_bytes().get(6) == Some(&b'/');
            for entry in std::fs::read_dir(d).into_iter().flatten().flatten() {
                let Ok(ft) = entry.file_type() else { continue };
                if ft.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if self.names.contains(&name) {
                    continue;
                }
                if is_wsl_drvfs {
                    if ft.is_file() || ft.is_symlink() {
                        self.names.insert(name);
                    }
                } else if is_executable(&entry.path()) {
                    self.names.insert(name);
                }
            }
        }
        self.scanned_path = path.to_string();
        self.active_path = path.to_string();
        self.stamps = stamps;
    }
}

fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// A command name resolves: builtin, function, alias, array/assoc method, or executable.
fn resolves(shell: &Shell, paths: &PathCache, name: &str) -> bool {
    if let Some((recv, rest)) = name.split_once('.') {
        if let Some((method, args)) = rest.split_once('(') {
            if args.ends_with(')') {
                if shell.is_indexed_array(recv) {
                    return matches!(method, "push" | "pop" | "set" | "insert" | "remove");
                }
                if shell.is_assoc_array(recv) {
                    return matches!(method, "set" | "remove" | "has");
                }
            }
        }
    }
    if name.contains('/') {
        return is_executable(Path::new(name))
            || (shell.functions.contains_key("command_not_found_handler") && Path::new(name).is_dir());
    }
    is_builtin(name)
        || shell.functions.contains_key(name)
        || shell.aliases.contains_key(name)
        || paths.has_executable(name)
        || (shell.functions.contains_key("command_not_found_handler") && (name == "-" || Path::new(name).is_dir()))
}

const OPTION_NAMES: &[&str] = &[
    "allexport", "emacs", "errexit", "hashall", "ignoreeof", "monitor", "noclobber", "noexec",
    "noglob", "nolog", "notify", "nounset", "pipefail", "verbose", "vi", "xtrace",
];

const SIGNAL_NAMES: &[&str] = &[
    "ABRT", "ALRM", "BUS", "CHLD", "CONT", "FPE", "HUP", "ILL", "INT", "IO", "KILL", "PIPE",
    "PROF", "PWR", "QUIT", "SEGV", "STKFLT", "STOP", "SYS", "TERM", "TRAP", "TSTP", "TTIN",
    "TTOU", "URG", "USR1", "USR2", "VTALRM", "WINCH", "XCPU", "XFSZ",
];

fn passwd_home(user: &str) -> Option<String> {
    let text = std::fs::read_to_string("/etc/passwd").ok()?;
    text.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() > 5 && f[0] == user).then(|| f[5].to_string())
    })
}

fn passwd_users(prefix: &str) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string("/etc/passwd") else {
        return Vec::new();
    };
    let mut users: Vec<String> = text
        .lines()
        .filter_map(|l| l.split(':').next())
        .filter(|u| !u.is_empty() && u.starts_with(prefix))
        .map(String::from)
        .collect();
    users.sort();
    users.dedup();
    users
}

/// Active simple command and its preceding argument words before `word_idx`.
fn active_cmd_context<'a>(spans: &'a [(Tok, usize, usize)], roles: &[Role], upto: usize) -> Option<(&'a str, Vec<&'a str>)> {
    let mut cmd_idx = None;
    for i in (0..upto).rev() {
        match (&spans[i].0, roles[i]) {
            (Tok::Op(op), _) if !matches!(op.as_str(), "<" | ">" | ">>" | "<&" | ">&" | "<>" | ">|" | "<<" | "&>" | "&>>") => break,
            (Tok::Nl, _) => break,
            (Tok::Word(_), Role::Command) => {
                cmd_idx = Some(i);
                break;
            }
            _ => {}
        }
    }
    let ci = cmd_idx?;
    let Tok::Word(cw) = &spans[ci].0 else { return None };
    let mut args = Vec::new();
    for (tok, _, _) in &spans[ci + 1..upto] {
        if let Tok::Word(w) = tok {
            args.push(w.raw.as_str());
        }
    }
    Some((cw.raw.as_str(), args))
}

// ---------------------------------------------------------------- completion

#[derive(Debug, PartialEq)]
pub(crate) struct Cand {
    /// Replacement for the text being completed.
    text: String,
    /// Added when this is the only candidate.
    end: &'static str,
    /// Shown in the candidate list.
    show: String,
}

/// If `chars` ends inside an unclosed `$(...)` or `$((...))`, returns
/// `(is_arith, start_char_index_after_opening_parens)`.
fn open_command_or_arith_subst(chars: &[char]) -> Option<(bool, usize)> {
    let n = chars.len();
    let mut i = 0;
    let mut in_dq = false;
    while i < n {
        let c = chars[i];
        if !in_dq && c == '\'' {
            i += 1;
            while i < n && chars[i] != '\'' {
                i += 1;
            }
            i += 1;
            continue;
        }
        if !in_dq && c == '$' && chars.get(i + 1) == Some(&'\'') {
            i += 2;
            while i < n && chars[i] != '\'' {
                i += if chars[i] == '\\' {
                    if chars.get(i + 1) == Some(&'c') {
                        if chars.get(i + 2) == Some(&'\\') { 4 } else { 3 }
                    } else {
                        2
                    }
                } else {
                    1
                };
            }
            i += 1;
            continue;
        }
        if c == '\\' {
            i += 2;
            continue;
        }
        if c == '"' {
            in_dq = !in_dq;
            i += 1;
            continue;
        }
        if c == '$' && chars.get(i + 1) == Some(&'(') {
            if let Some(end) = subst_end(chars, i, in_dq) {
                i = end;
                continue;
            }
            let is_arith = chars.get(i + 2) == Some(&'(');
            let inner = i + if is_arith { 3 } else { 2 };
            if inner <= n {
                if let Some((sub_arith, sub_off)) = open_command_or_arith_subst(&chars[inner..]) {
                    return Some((sub_arith, inner + sub_off));
                }
            }
            return Some((is_arith, inner));
        }
        i += 1;
    }
    None
}

fn resolve_completion_target(
    shell: &Shell,
    cmd_name: &str,
    prev_args: &[&str],
    full_word: &str,
) -> (Option<String>, Vec<String>) {
    let cmd_clean = dequote(cmd_name);
    let base = cmd_clean.rsplit('/').next().unwrap_or(&cmd_clean);
    let direct = shell
        .completions
        .get(&cmd_clean)
        .or_else(|| shell.completions.get(base))
        .cloned();
    if let Some(func) = direct {
        let mut words = Vec::with_capacity(prev_args.len() + 2);
        words.push(cmd_clean);
        words.extend(prev_args.iter().map(|a| dequote(a)));
        words.push(full_word.to_string());
        return (Some(func), words);
    }
    if !cmd_clean.contains('/') {
        if let Some(alias_val) = shell.aliases.get(&cmd_clean) {
            let alias_spans = token_spans(alias_val);
            let alias_words: Vec<String> = alias_spans
                .into_iter()
                .filter_map(|(t, _, _)| match t {
                    Tok::Word(w) => Some(dequote(&w.raw)),
                    _ => None,
                })
                .collect();
            if let Some(first) = alias_words.first() {
                let abase = first.rsplit('/').next().unwrap_or(first);
                if let Some(func) = shell.completions.get(first).or_else(|| shell.completions.get(abase)).cloned() {
                    let mut words = alias_words;
                    words.extend(prev_args.iter().map(|a| dequote(a)));
                    words.push(full_word.to_string());
                    return (Some(func), words);
                }
            }
        }
    }
    let mut words = Vec::with_capacity(prev_args.len() + 2);
    words.push(cmd_clean);
    words.extend(prev_args.iter().map(|a| dequote(a)));
    words.push(full_word.to_string());
    (None, words)
}

fn build_reply_cands(
    items: Vec<String>,
    full_start: usize,
    full_word: &str,
    rhs_start: usize,
    rhs_word: &str,
    after_eq: bool,
) -> (usize, Vec<Cand>) {
    let make_cand = |item: String| -> Cand {
        let no_space = item.ends_with('/') || item.ends_with('=');
        let text = if let Some(dir) = item.strip_suffix('/') {
            format!("{}/", quote(dir))
        } else if let Some(lhs) = item.strip_suffix('=') {
            format!("{}=", quote(lhs))
        } else {
            quote(&item)
        };
        Cand { text, show: item, end: if no_space { "" } else { " " } }
    };
    if after_eq && !items.iter().any(|it| it.starts_with(full_word)) {
        let mut cands: Vec<Cand> = items
            .into_iter()
            .filter(|it| it.starts_with(rhs_word))
            .map(make_cand)
            .collect();
        cands.sort_by(|a, b| a.show.cmp(&b.show));
        cands.dedup_by(|a, b| a.text == b.text);
        (rhs_start, cands)
    } else {
        let mut cands: Vec<Cand> = items
            .into_iter()
            .filter(|it| it.starts_with(full_word))
            .map(make_cand)
            .collect();
        cands.sort_by(|a, b| a.show.cmp(&b.show));
        cands.dedup_by(|a, b| a.text == b.text);
        (full_start, cands)
    }
}

/// Completions for the word ending at `pos`: (where the replaced text
/// starts, candidates sorted by name).
pub(crate) fn complete(shell: &mut Shell, paths: &PathCache, buf: &[char], pos: usize) -> (usize, Vec<Cand>) {
    if let Some((is_arith, inner_start)) = open_command_or_arith_subst(&buf[..pos]) {
        if !is_arith {
            let (sub_at, cands) = complete(shell, paths, &buf[inner_start..pos], pos - inner_start);
            return (inner_start + sub_at, cands);
        }
        // Inside unclosed `$((...`: complete `$VAR` / `${VAR` or bare arithmetic variable names.
        let mut id_start = pos;
        while id_start > inner_start && (buf[id_start - 1].is_ascii_alphanumeric() || buf[id_start - 1] == '_') {
            id_start -= 1;
        }
        if id_start > inner_start && buf[id_start - 1] == '$' {
            let (sub_at, cands) = complete(shell, paths, &buf[id_start - 1..pos], pos - (id_start - 1));
            return (id_start - 1 + sub_at, cands);
        }
        let pref: String = buf[id_start..pos].iter().collect();
        if pref.chars().next().is_none_or(|c| c.is_ascii_alphabetic() || c == '_') {
            let mut names: Vec<String> = shell.global_scalar_names();
            names.extend(shell.locals.iter().flat_map(|f| f.keys().cloned()));
            names.retain(|n| n.starts_with(&pref) && !shell.is_array(n));
            names.sort();
            names.dedup();
            return (id_start, names.into_iter().map(|n| Cand { show: n.clone(), text: n, end: "" }).collect());
        }
        return (pos, Vec::new());
    }
    let src: String = buf[..pos].iter().collect();
    let spans = token_spans(&src);
    let (roles, cmd_after) = roles(&spans);
    let (upto, start, raw, command) = match spans.last() {
        Some((Tok::Word(_) | Tok::Error(_), s, e)) if *e == pos => (
            spans.len() - 1,
            *s,
            buf[*s..pos].iter().collect::<String>(),
            roles[roles.len() - 1] != Role::Arg,
        ),
        _ => (spans.len(), pos, String::new(), cmd_after),
    };
    // `$NA` / `${NA` / `${assoc.keys`: variable names and assoc properties.
    if let Some(d) = raw.rfind('$') {
        let after = &raw[d + 1..];
        let (brace, name) = match after.strip_prefix('{') {
            Some(n) => (true, n),
            None => (false, after),
        };
        if brace {
            if let Some((base, prop)) = name.split_once('.') {
                if shell.is_assoc_array(base) && prop.chars().all(|c| c.is_ascii_alphabetic()) {
                    let at = start + raw[..d].chars().count() + 2 + base.chars().count() + 1;
                    let cands = ["keys", "values"]
                        .into_iter()
                        .filter(|p| p.starts_with(prop))
                        .map(|p| Cand { text: p.into(), show: p.into(), end: "}" })
                        .collect();
                    return (at, cands);
                }
            }
        }
        if name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            let mut names: Vec<String> = shell.global_scalar_names();
            names.extend(shell.locals.iter().flat_map(|f| f.keys().cloned()));
            names.extend(shell.arrays.keys().cloned());
            names.extend(shell.assocs.keys().cloned());
            names.extend(shell.local_arrays.iter().flat_map(|f| f.keys().cloned()));
            names.extend(shell.local_assocs.iter().flat_map(|f| f.keys().cloned()));
            names.retain(|n| n.starts_with(name));
            names.sort();
            names.dedup();
            let at = start + raw[..d].chars().count() + 1 + brace as usize;
            let end = if brace { "}" } else { "" };
            return (at, names.into_iter().map(|n| Cand { show: n.clone(), text: n, end }).collect());
        }
    }
    // Unclosed glob qualifier (`*.rs(`, `*.rs(fi`, `*(file & br`, `*(file; sort -s`).
    // Because `(` is still open, `token_spans` splits `pat` and `(` into adjacent tokens.
    let unclosed_glob_inside = (0..spans.len().saturating_sub(1)).rev().find_map(|k| {
        let (Tok::Word(pat), _, pe) = &spans[k] else { return None };
        let (Tok::Op(op), os, oe) = &spans[k + 1] else { return None };
        if op != "(" || pe != os || !pat.raw.contains(['*', '?', '[']) || pat.raw.contains(['\'', '"', '\\']) {
            return None;
        }
        let mut depth = 1i32;
        for c in &buf[*oe..pos] {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return None;
                    }
                }
                _ => {}
            }
        }
        Some(*oe)
    });
    if let Some(inside_start) = unclosed_glob_inside {
        let inside: String = buf[inside_start..pos].iter().collect();
        let (after_semi, seg) = match inside.rfind(';') {
            Some(idx) => (true, &inside[idx + 1..]),
            None => (false, inside.as_str()),
        };
        let trimmed = seg.trim_start();
        let seg_offset = inside.chars().count() - seg.chars().count();
        if let Some(sp) = trimmed.strip_prefix("sort").filter(|r| r.starts_with(char::is_whitespace)) {
            let key_pref = sp.trim_start();
            let at = inside_start + inside.chars().count() - key_pref.chars().count();
            let mut keys = vec!["-age", "-name", "-size", "age", "name", "size"];
            keys.retain(|k| k.starts_with(key_pref));
            return (at, keys.into_iter().map(|k| Cand { text: k.into(), show: k.into(), end: "" }).collect());
        }
        let tok_start_byte = seg
            .rfind(|c: char| c.is_whitespace() || "!&|(".contains(c))
            .map_or(0, |b| b + seg[b..].chars().next().unwrap().len_utf8());
        let tok_pref = &seg[tok_start_byte..];
        let at = inside_start + seg_offset + seg[..tok_start_byte].chars().count();
        let vocab: &[(&str, &'static str)] = if after_semi {
            &[("dotfiles", ""), ("nomatch: empty", ""), ("recursive", ""), ("sort", " "), ("take", " ")]
        } else {
            &[
                ("age", " "), ("broken", ""), ("dir", ""), ("dotfiles", ""), ("empty", ""),
                ("exec", ""), ("fifo", ""), ("file", ""), ("group:", " "), ("link", ""),
                ("nomatch: empty", ""), ("owner:", " "), ("readable", ""), ("recursive", ""),
                ("size", " "), ("socket", ""), ("sort", " "), ("symlink_target:", " "),
                ("take", " "), ("target:", " "), ("writable", ""),
            ]
        };
        let cands = vocab
            .iter()
            .filter(|(w, _)| w.starts_with(tok_pref))
            .map(|(w, end)| Cand { text: (*w).into(), show: (*w).into(), end })
            .collect();
        return (at, cands);
    }
    let full_start = start;
    let full_raw = raw.clone();
    let full_word = dequote(&full_raw);
    let command_before_eq = command;
    let (mut start, mut raw, mut command) = (start, raw, command);
    let mut after_eq = false;
    if !command || is_assignment(&raw) {
        if let Some((byte_off, char_off)) = unquoted_eq_offset(&raw) {
            start += char_off;
            raw = raw[byte_off..].to_string();
            command = false;
            after_eq = true;
        }
    }
    let word = dequote(&raw);
    if command && !word.contains('/') {
        // `arr.<Tab>` / `map.<Tab>`: zrsh array & associative array methods.
        if let Some((recv, mpref)) = raw.split_once('.') {
            if !mpref.contains('(') {
                let methods: &[(&str, &'static str)] = if shell.is_indexed_array(recv) {
                    &[("insert(", ""), ("pop()", " "), ("push(", ""), ("remove(", ""), ("set(", "")]
                } else if shell.is_assoc_array(recv) {
                    &[("has(", ""), ("remove(", ""), ("set(", "")]
                } else {
                    &[]
                };
                if !methods.is_empty() {
                    let at = start + recv.chars().count() + 1;
                    let cands = methods
                        .iter()
                        .filter(|(m, _)| m.starts_with(mpref))
                        .map(|(m, end)| Cand { text: (*m).into(), show: (*m).into(), end })
                        .collect();
                    return (at, cands);
                }
            }
        }
        let mut names: Vec<String> = BUILTIN_NAMES.iter().map(|s| s.to_string()).collect();
        names.extend(shell.functions.keys().cloned());
        names.extend(shell.aliases.keys().cloned());
        names.extend(paths.names.iter().cloned());
        names.retain(|n| n.starts_with(&word));
        names.sort();
        names.dedup();
        return (start, names.into_iter().map(|n| Cand { text: quote(&n), show: n, end: " " }).collect());
    }
    // Explicit programmable completion (`complete <cmd> <func>`, including aliases).
    let cmd_ctx = if !command_before_eq {
        active_cmd_context(&spans, &roles, upto)
    } else {
        None
    };
    let mut default_comp_words: Option<Vec<String>> = None;
    if let Some((cmd_name, ref prev_args)) = cmd_ctx {
        let (explicit_func, comp_words) = resolve_completion_target(shell, cmd_name, prev_args, &full_word);
        if let Some(func) = explicit_func {
            if let Some(items) = shell.run_completion_func(&func, &comp_words) {
                return build_reply_cands(items, full_start, &full_word, start, &word, after_eq);
            }
        } else {
            default_comp_words = Some(comp_words);
        }
    }
    // Context-aware builtin argument completion (`set -o`, `kill -s`, `trap`, `builtin`, `cd`, `.`, `complete`, `bindkey`).
    let mut dirs_only = false;
    let mut dot_path_files = false;
    if !command && !after_eq {
        if let Some((cmd_name, prev_args)) = cmd_ctx {
            match cmd_name {
                "complete" if !word.starts_with('-') => {
                    let has_remove = prev_args.iter().any(|a| a.starts_with('-') && a.contains('r'));
                    let has_default = prev_args.iter().any(|a| a.starts_with('-') && a.contains('D'));
                    let non_opt_prev = prev_args.iter().filter(|a| !a.starts_with('-')).count();
                    if has_remove {
                        let mut cmds: Vec<String> = shell.completions.keys().cloned().collect();
                        cmds.retain(|c| c.starts_with(&word));
                        cmds.sort();
                        return (start, cmds.into_iter().map(|c| Cand { text: quote(&c), show: c, end: " " }).collect());
                    }
                    if has_default || non_opt_prev >= 1 {
                        let mut funcs: Vec<String> = shell.functions.keys().cloned().collect();
                        funcs.retain(|f| f.starts_with(&word));
                        funcs.sort();
                        if !funcs.is_empty() || has_default {
                            return (start, funcs.into_iter().map(|f| Cand { text: f.clone(), show: f, end: " " }).collect());
                        }
                    }
                    let mut names: Vec<String> = BUILTIN_NAMES.iter().map(|s| s.to_string()).collect();
                    names.extend(shell.functions.keys().cloned());
                    names.extend(shell.aliases.keys().cloned());
                    names.extend(paths.names.iter().cloned());
                    names.retain(|n| n.starts_with(&word));
                    names.sort();
                    names.dedup();
                    return (start, names.into_iter().map(|n| Cand { text: quote(&n), show: n, end: " " }).collect());
                }
                "bindkey" if !word.starts_with('-') => {
                    let non_opt_prev = prev_args.iter().filter(|a| !a.starts_with('-')).count();
                    let has_remove = prev_args.iter().any(|a| a.starts_with('-') && a.contains('r'));
                    if !has_remove && non_opt_prev == 1 {
                        let mut funcs: Vec<String> = shell.functions.keys().cloned().collect();
                        funcs.retain(|f| f.starts_with(&word));
                        funcs.sort();
                        return (start, funcs.into_iter().map(|f| Cand { text: f.clone(), show: f, end: " " }).collect());
                    }
                }
                "set" if matches!(prev_args.last(), Some(&"-o" | &"+o")) => {
                    let cands = OPTION_NAMES
                        .iter()
                        .filter(|o| o.starts_with(&word))
                        .map(|o| Cand { text: (*o).into(), show: (*o).into(), end: " " })
                        .collect();
                    return (start, cands);
                }
                "kill" if prev_args.last() == Some(&"-s") => {
                    let cands = SIGNAL_NAMES
                        .iter()
                        .filter(|s| s.starts_with(&word.to_ascii_uppercase()))
                        .map(|s| Cand { text: (*s).into(), show: (*s).into(), end: " " })
                        .collect();
                    return (start, cands);
                }
                "trap" if !prev_args.is_empty() && !word.starts_with('-') => {
                    let up = word.to_ascii_uppercase();
                    let mut sigs = vec!["EXIT"];
                    sigs.extend_from_slice(SIGNAL_NAMES);
                    sigs.sort_unstable();
                    let cands = sigs
                        .into_iter()
                        .filter(|s| s.starts_with(&up))
                        .map(|s| Cand { text: s.into(), show: s.into(), end: " " })
                        .collect();
                    return (start, cands);
                }
                "builtin" if prev_args.is_empty() => {
                    let cands = BUILTIN_NAMES
                        .iter()
                        .filter(|b| b.starts_with(&word))
                        .map(|b| Cand { text: quote(b), show: (*b).into(), end: " " })
                        .collect();
                    return (start, cands);
                }
                "command" | "type" | "exec" | "hash"
                    if !word.starts_with('-')
                        && !word.contains('/')
                        && (cmd_name != "exec" || prev_args.iter().all(|a| a.starts_with('-'))) =>
                {
                    let mut names: Vec<String> = BUILTIN_NAMES.iter().map(|s| s.to_string()).collect();
                    if cmd_name != "command" && cmd_name != "exec" && cmd_name != "hash" {
                        names.extend(shell.functions.keys().cloned());
                        names.extend(shell.aliases.keys().cloned());
                    }
                    names.extend(paths.names.iter().cloned());
                    names.retain(|n| n.starts_with(&word));
                    names.sort();
                    names.dedup();
                    return (start, names.into_iter().map(|n| Cand { text: quote(&n), show: n, end: " " }).collect());
                }
                "unset" if !word.starts_with('-') => {
                    let funcs = prev_args.iter().rev().find_map(|a| match *a {
                        "-f" => Some(true),
                        "-v" => Some(false),
                        _ => None,
                    }).unwrap_or(false);
                    let mut names: Vec<String> = if funcs {
                        shell.functions.keys().cloned().collect()
                    } else {
                        let mut v: Vec<String> = shell.global_scalar_names();
                        v.extend(shell.locals.iter().flat_map(|f| f.keys().cloned()));
                        v.extend(shell.arrays.keys().cloned());
                        v.extend(shell.assocs.keys().cloned());
                        v
                    };
                    names.retain(|n| n.starts_with(&word));
                    names.sort();
                    names.dedup();
                    return (start, names.into_iter().map(|n| Cand { text: n.clone(), show: n, end: " " }).collect());
                }
                "export" | "readonly" | "local" | "collect"
                    if !word.starts_with('-') && !raw.contains('=') =>
                {
                    let mut names: Vec<String> = shell.global_scalar_names();
                    names.extend(shell.locals.iter().flat_map(|f| f.keys().cloned()));
                    if cmd_name != "export" {
                        names.extend(shell.arrays.keys().cloned());
                        names.extend(shell.assocs.keys().cloned());
                    }
                    names.retain(|n| n.starts_with(&word));
                    names.sort();
                    names.dedup();
                    return (start, names.into_iter().map(|n| Cand { text: n.clone(), show: n, end: " " }).collect());
                }
                "alias" | "unalias" if !word.starts_with('-') && !raw.contains('=') => {
                    let mut names: Vec<String> = shell.aliases.keys().cloned().collect();
                    names.retain(|n| n.starts_with(&word));
                    names.sort();
                    return (start, names.into_iter().map(|n| Cand { text: quote(&n), show: n, end: " " }).collect());
                }
                "fg" | "bg" | "wait" | "kill"
                    if word.starts_with('%') || (matches!(cmd_name, "fg" | "bg") && word.is_empty()) =>
                {
                    let specs = shell.job_specs();
                    let cands = specs
                        .into_iter()
                        .map(|(id, cmd)| (format!("%{}", id), format!("%{} ({})", id, cmd)))
                        .filter(|(spec, _)| spec.starts_with(&word))
                        .map(|(spec, show)| Cand { text: spec, show, end: " " })
                        .collect();
                    return (start, cands);
                }
                _ if word.starts_with('-') && !prev_args.contains(&"--") => {
                    let base_cmd = cmd_name.rsplit('/').next().unwrap_or(cmd_name);
                    let flags: &[&str] = match base_cmd {
                        "zrsh" => &[
                            "--help", "--parse-only", "--profile", "--version", "-C", "-a", "-b",
                            "-c", "-e", "-f", "-h", "-i", "-m", "-n", "-o", "-s", "-u", "-v", "-x",
                        ],
                        "set" => &["-C", "-a", "-b", "-e", "-f", "-h", "-m", "-n", "-o", "-u", "-v", "-x"],
                        "ulimit" => &["-H", "-S", "-a", "-c", "-d", "-f", "-l", "-m", "-n", "-s", "-t", "-u", "-v"],
                        "fc" => &["-e", "-l", "-n", "-r", "-s"],
                        "command" => &["-V", "-p", "-v"],
                        "export" => &["-n", "-p"],
                        "readonly" => &["-A", "-a", "-p"],
                        "unset" => &["-f", "-v"],
                        "read" => &["-d", "-r"],
                        "cd" => &["-", "-L", "-P", "-e"],
                        "pwd" => &["-L", "-P"],
                        "jobs" => &["-l", "-p"],
                        "kill" => &["-L", "-l", "-s"],
                        "trap" => &["-p"],
                        "umask" => &["-S"],
                        "hash" => &["-r"],
                        "unalias" => &["-a"],
                        "complete" => &["-D", "-r"],
                        "bindkey" => &["-r"],
                        _ => &[],
                    };
                    let cands: Vec<Cand> = flags
                        .iter()
                        .filter(|f| f.starts_with(&word))
                        .map(|f| Cand { text: (*f).into(), show: (*f).into(), end: " " })
                        .collect();
                    if !cands.is_empty() {
                        return (start, cands);
                    }
                    if cmd_name == "cd" {
                        dirs_only = true;
                    }
                }
                "cd" => dirs_only = true,
                "." if prev_args.is_empty() && !word.contains('/') && !raw.starts_with('~') => {
                    dot_path_files = true;
                }
                _ => {}
            }
        }
    }
    // Default fallback programmable completion (`complete -D <func>`).
    if let (Some(df), Some(comp_words)) = (shell.default_completion.clone(), default_comp_words) {
        if let Some(items) = shell.run_completion_func(&df, &comp_words) {
            return build_reply_cands(items, full_start, &full_word, start, &word, after_eq);
        }
    }
    // `~user` completion before `/`.
    if raw.starts_with('~') && !word.contains('/') && word.len() > 1 {
        let upref = &word[1..];
        let cands = passwd_users(upref)
            .into_iter()
            .map(|u| Cand { text: format!("~{}/", u), show: format!("~{}/", u), end: "" })
            .collect();
        return (start, cands);
    }
    // File names, relative to the directory part of the word.
    let (dir, prefix) = match word.rfind('/') {
        Some(i) => (&word[..=i], &word[i + 1..]),
        None => ("", word.as_str()),
    };
    let home = shell.var("HOME").unwrap_or_default();
    let (shown_dir, real_dir) = if let Some(rest) = dir.strip_prefix("~/") {
        (format!("~/{}", quote(rest)), format!("{}/{}", home, rest))
    } else if let Some(stripped) = dir.strip_prefix('~') {
        if let Some((user, rest)) = stripped.split_once('/') {
            let uhome = passwd_home(user).unwrap_or_default();
            (format!("~{}/{}", user, quote(rest)), format!("{}/{}", uhome, rest))
        } else {
            (quote(dir), dir.to_string())
        }
    } else {
        (quote(dir), if dir.is_empty() { ".".to_string() } else { dir.to_string() })
    };
    let mut scan_dirs = vec![real_dir];
    if dirs_only && !word.starts_with('/') && !word.starts_with('.') && !raw.starts_with('~') {
        if let Some(cdpath) = shell.var("CDPATH") {
            for entry in cdpath.split(':').filter(|e| !e.is_empty()) {
                let base = entry.trim_end_matches('/');
                scan_dirs.push(if dir.is_empty() { base.to_string() } else { format!("{}/{}", base, dir) });
            }
        }
    }
    let mut cands: Vec<Cand> = scan_dirs
        .iter()
        .flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with(prefix) || (name.starts_with('.') && !prefix.starts_with('.')) {
                return None;
            }
            let is_dir = e.path().is_dir();
            if dirs_only && !is_dir {
                return None;
            }
            let slash = if is_dir { "/" } else { "" };
            // A leading `#` / `~` needs its backslash only at the start of the word.
            let quoted = if shown_dir.is_empty() { quote(&name) } else { format!("{}{}", shown_dir, quote_inner(&name)) };
            Some(Cand { text: format!("{}{}", quoted, slash), end: if is_dir { "" } else { " " }, show: format!("{}{}", name, slash) })
        })
        .collect();
    if dot_path_files {
        if let Some(path_var) = shell.var("PATH") {
            for entry in path_var.split(':').filter(|e| !e.is_empty()) {
                for e in std::fs::read_dir(entry).into_iter().flatten().flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if !name.starts_with(prefix) || (name.starts_with('.') && !prefix.starts_with('.')) {
                        continue;
                    }
                    if e.path().is_file() {
                        cands.push(Cand { text: quote(&name), end: " ", show: name });
                    }
                }
            }
        }
    }
    cands.sort_by(|a, b| a.show.cmp(&b.show));
    cands.dedup_by(|a, b| a.text == b.text);
    (start, cands)
}

/// Byte and char offset right after the first unquoted `=` (for `VAR=path` and `--opt=path`).
fn unquoted_eq_offset(raw: &str) -> Option<(usize, usize)> {
    let mut quote = None;
    let mut char_idx = 0;
    let mut chars = raw.char_indices();
    while let Some((b, c)) = chars.next() {
        match (c, quote) {
            ('\'' | '"', None) => quote = Some(c),
            (q, Some(open)) if q == open => quote = None,
            ('\\', Some('\'')) => {}
            ('\\', _) => {
                if chars.next().is_some() {
                    char_idx += 1;
                }
            }
            ('=', None) if b > 0 => return Some((b + 1, char_idx + 1)),
            _ => {}
        }
        char_idx += 1;
    }
    None
}

/// `quote` for a name that does not start the word.
fn quote_inner(s: &str) -> String {
    let q = quote(&format!("x{}", s));
    q[1..].to_string()
}

fn common_prefix(cands: &[Cand]) -> String {
    let mut p: Vec<char> = cands[0].text.chars().collect();
    for c in &cands[1..] {
        let n = p.iter().zip(c.text.chars()).take_while(|(a, b)| **a == *b).count();
        p.truncate(n);
    }
    p.into_iter().collect()
}

// ---------------------------------------------------------------- history

/// One entry per line: `\` and newline escaped, so a multi-line command
/// stays one entry.
fn encode(entry: &str) -> String {
    entry.replace('\\', "\\\\").replace('\n', "\\n")
}

fn decode(line: &str) -> String {
    let mut s = String::with_capacity(line.len());
    let mut it = line.chars();
    while let Some(c) = it.next() {
        match (c, it.clone().next()) {
            ('\\', Some('n')) => {
                s.push('\n');
                it.next();
            }
            ('\\', Some('\\')) => {
                s.push('\\');
                it.next();
            }
            _ => s.push(c),
        }
    }
    s
}

/// The last `max` entries of the history file. A file grown past `max` is
/// rewritten (through a temporary file) with just those.
pub(crate) fn load_history(path: &Path, max: usize) -> Vec<String> {
    let Ok(text) = std::fs::read(path) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&text);
    let mut entries: Vec<String> = text.lines().map(decode).collect();
    if entries.len() > max {
        entries.drain(..entries.len() - max);
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        let body: String = entries.iter().map(|e| encode(e) + "\n").collect();
        if std::fs::write(&tmp, body).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
    entries
}

pub(crate) fn append_history(path: &Path, entry: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all((encode(entry) + "\n").as_bytes());
    }
}

fn hist_size(shell: &Shell) -> usize {
    shell.var("HISTSIZE").and_then(|v| v.parse().ok()).unwrap_or(1000)
}

// ---------------------------------------------------------------- warnings

/// Spec warnings for a command line about to run. They never change it.
// The function in an `if` condition is looked up when the line is entered:
// a function defined on the same line is not known yet.
pub fn warnings(shell: &Shell, src: &str) -> Vec<String> {
    let Ok(prog) = crate::parser::parse(src) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for s in &prog.stmts {
        warn_stmt(shell, s, false, &mut out);
    }
    out
}

fn warn_stmt(shell: &Shell, s: &Stmt, cond: bool, out: &mut Vec<String>) {
    let list = |v: &[Stmt], cond: bool, out: &mut Vec<String>| v.iter().for_each(|s| warn_stmt(shell, s, cond, out));
    match s {
        Stmt::Simple(c) => warn_simple(shell, c, cond, out),
        Stmt::Pipeline(v) | Stmt::Group(v) | Stmt::Block(v) => list(v, false, out),
        Stmt::AndOr { left, right, .. } => {
            warn_stmt(shell, left, cond, out);
            warn_stmt(shell, right, cond, out);
        }
        Stmt::Not(x) => warn_stmt(shell, x, cond, out),
        Stmt::If { cond: c, then_body, elif, else_body } => {
            list(c, true, out);
            list(then_body, false, out);
            for (c, b) in elif {
                list(c, true, out);
                list(b, false, out);
            }
            list(else_body.as_deref().unwrap_or(&[]), false, out);
        }
        Stmt::While { cond: c, body, .. } => {
            list(c.as_deref().unwrap_or(&[]), false, out);
            list(body, false, out);
        }
        Stmt::For { body, .. } | Stmt::FunctionDef { body, .. } => list(body, false, out),
        Stmt::Case { items, .. } => items.iter().for_each(|i| list(&i.body, false, out)),
        Stmt::Braced { body, catch, always } => {
            list(body, false, out);
            list(catch.as_ref().map_or(&[][..], |c| &c.body), false, out);
            list(always.as_deref().unwrap_or(&[]), false, out);
        }
        Stmt::Background(x) => warn_stmt(shell, x, false, out),
        Stmt::Redirected { body, .. } => warn_stmt(shell, body, cond, out),
    }
}

/// `$x`, `"$x"`, `${x}`, `"${x...}"`: the variable's name.
fn var_word(raw: &str) -> Option<&str> {
    let r = raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')).unwrap_or(raw);
    let r = r.strip_prefix('$')?;
    let r = r.strip_prefix('{').and_then(|r| r.strip_suffix('}')).unwrap_or(r);
    let name_end = r.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(r.len());
    (name_end > 0).then(|| &r[..name_end])
}

fn warn_word_array_traps(shell: &Shell, raw: &str, out: &mut Vec<String>) {
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    let mut in_sq = false;
    while i < chars.len() {
        let c = chars[i];
        if in_sq {
            if c == '\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if c == '\\' {
            i += 2;
            continue;
        }
        if c == '$' && chars.get(i + 1) == Some(&'\'') {
            i += 2;
            while i < chars.len() && chars[i] != '\'' {
                i += if chars[i] == '\\' {
                    if chars.get(i + 1) == Some(&'c') {
                        if chars.get(i + 2) == Some(&'\\') { 4 } else { 3 }
                    } else {
                        2
                    }
                } else {
                    1
                };
            }
            i += 1;
            continue;
        }
        if c == '\'' {
            in_sq = true;
            i += 1;
            continue;
        }
        if c == '$' {
            if chars.get(i + 1) == Some(&'{') {
                let start = i + 2;
                let mut end = start;
                if chars.get(end).is_some_and(|ch| ch.is_ascii_alphabetic() || *ch == '_') {
                    end += 1;
                    while chars.get(end).is_some_and(|ch| ch.is_ascii_alphanumeric() || *ch == '_') {
                        end += 1;
                    }
                    let v: String = chars[start..end].iter().collect();
                    if chars.get(end..end + 4) == Some(&['[', '0', ']', '}']) && shell.is_indexed_array(&v) {
                        out.push(format!("zrsh の配列は 1 始まりです。${{{v}[0]}} は常に空になります（先頭要素は ${{{v}[1]}}）"));
                    }
                }
            } else if chars.get(i + 1).is_some_and(|ch| ch.is_ascii_alphabetic() || *ch == '_') {
                let start = i + 1;
                let mut end = start + 1;
                while chars.get(end).is_some_and(|ch| ch.is_ascii_alphanumeric() || *ch == '_') {
                    end += 1;
                }
                if chars.get(end) == Some(&'[') && chars[end + 1..].contains(&']') {
                    let v: String = chars[start..end].iter().collect();
                    if shell.is_array(&v) {
                        out.push(format!("${v}[...] は配列要素アクセスではなくグロブパターンになります。${{{v}[...]}} を使ってください"));
                    }
                }
            }
        }
        i += 1;
    }
}

fn warn_simple(shell: &Shell, c: &SimpleCommand, cond: bool, out: &mut Vec<String>) {
    for w in &c.words {
        warn_word_array_traps(shell, &w.raw, out);
    }
    let words: Vec<&str> = c.words.iter().map(|w| w.raw.as_str()).collect();
    let Some(&name) = words.iter().find(|w| !is_assignment(w)) else {
        return;
    };
    let args = &words[words.iter().position(|w| *w == name).unwrap() + 1..];
    // Spec §2 `echo`: an argument from a variable may start with `-n` or
    // contain `\`.
    if name == "echo" && args.first().is_some_and(|a| {
        let a = a.strip_prefix('"').unwrap_or(a);
        a.starts_with('$') && !a.starts_with("$(") && !a.starts_with("$'") && a.len() > 1
    }) {
        out.push("echo の第1引数が変数展開です。値が -n で始まるときや \\ を含むときに出力が変わるため printf '%s\\n' を使ってください".into());
    }
    // Spec §6: an empty array makes `[ -n "$a" ]` into `[ -n ]` (true), while
    // `[ -z "$a" ]` fails with a syntax error on 2+ elements and is true on `("")`.
    if (name == "[" || name == "test") && matches!(args.first(), Some(&"-n" | &"-z")) {
        let flag = args[0];
        if let Some(v) = args.get(1).and_then(|a| var_word(a)).filter(|v| shell.is_array(v)) {
            if flag == "-n" {
                out.push(format!("[ -n \"${v}\" ] は配列 {v} が空でも真になります。[ \"${{#{v}}}\" -gt 0 ] を使ってください"));
            } else {
                out.push(format!("[ -z \"${v}\" ] は配列 {v} の要素数が 2 以上だと構文エラーになります。[ \"${{#{v}}}\" -eq 0 ] を使ってください"));
            }
        }
    }
    if name == "[" || name == "test" {
        let test_args = if name == "[" && args.last() == Some(&"]") {
            &args[..args.len() - 1]
        } else {
            args
        };
        for &a in test_args {
            if !a.starts_with('"')
                && !a.starts_with('\'')
                && !a.contains('"')
                && !a.contains('\'')
                && !a.starts_with("$(")
                && !a.starts_with("$'")
            {
                if let Some(v) = var_word(a).filter(|v| !shell.is_array(v)) {
                    let rest = a.strip_prefix('$').unwrap_or("");
                    let clean = rest == v || rest == format!("{{{v}}}");
                    if clean {
                        out.push(format!(
                            "{name} 内の未クォートの {a} は空や空白を含むと誤動作・構文エラーになります。\"{a}\" のようにクォートしてください"
                        ));
                    }
                }
            }
        }
    }
    // Spec §7: a procedure (several statements) as an `if` condition.
    if cond {
        if let Some(body) = shell.functions.get(name) {
            let body: &[Stmt] = match body.as_slice() {
                [Stmt::Redirected { body: inner, .. }] => match &**inner {
                    Stmt::Block(v) => v,
                    _ => body.as_slice(),
                },
                v => v,
            };
            if body.len() > 1 {
                out.push(format!("複数文の関数 {name} を if の条件で呼んでいます。最後のコマンドの失敗が「偽」として扱われるため、条件には真偽を返す関数を使ってください"));
            }
        }
    }
}

// ---------------------------------------------------------------- editor

#[derive(Clone, Debug, PartialEq)]
enum Key {
    Char(char),
    /// Control character (`\x01` for Ctrl-A, ...).
    Ctrl(u8),
    Alt(char),
    /// A lone ESC (vi mode only; emacs mode reads ESC as Alt).
    Esc,
    Enter,
    Tab,
    BackTab,
    Paste(String),
    Backspace,
    AltBackspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    WordLeft,
    WordRight,
    /// A signal arrived; nothing was read.
    Signal,
    Eof,
    Other,
}

enum Input {
    Byte(u8),
    Timeout,
    Signal,
    Eof,
}

struct Search {
    query: String,
    /// History index of the match shown.
    at: usize,
    failed: bool,
    saved: (Vec<char>, usize),
}

pub struct Editor {
    history: Vec<String>,
    /// Number of `history[0]` for `fc`: entries keep their numbers when
    /// older ones are dropped past HISTSIZE.
    hist_base: usize,
    hist_file: Option<PathBuf>,
    loaded: bool,
    /// The terminal modes to restore: the last canonical modes seen.
    cooked: Option<Termios>,
    paths: PathCache,
    yank: String,
    cols: usize,
    color: bool,
    /// Rows from the top of the prompt to the cursor, as last drawn.
    cursor_row: usize,
    /// Last row occupied on screen (including any trailing ghost suffix).
    drawn_end_row: usize,
    paste_mode: bool,
    pending: VecDeque<u8>,
    /// `set -o vi`: vi-mode editing for this line.
    vi: bool,
    /// vi: keys to process before reading more (`.` repeats).
    keyq: VecDeque<Key>,
    /// vi: the last `f` `F` `t` `T` and its character, for `;` and `,`.
    vi_find: Option<(char, char)>,
    /// vi: the last change (its count and keys), for `.`; kept across lines.
    vi_dot: Option<(Option<usize>, Vec<Key>)>,
    /// vi: the change being typed, while it inserts text.
    vi_rec: Option<(Option<usize>, Vec<Key>)>,
    /// vi: the last `/` or `?` pattern, and whether it searched older lines.
    vi_search: Option<(String, bool)>,
    /// Line stashed via `PUSH_INPUT=1` (`push-input`), popped on next `PS1`.
    pushed_input: Option<String>,
}

/// What `Editor::read_line` read.
#[derive(Debug, PartialEq)]
pub enum Read {
    /// A line, ending in a newline.
    Line(String),
    /// vi `v`: the shell edits this text with `vi` and runs the result.
    Edit(String),
    /// Emacs `Ctrl-X Ctrl-E`: edit with `$VISUAL` / `$EDITOR` (default `vi`) and run.
    VisualEdit(String),
    /// End of input, or Ctrl-C (`INTERRUPTED` set).
    End,
}

impl Editor {
    pub fn new() -> Self {
        unsafe {
            signal(SIGWINCH, on_winch as *const () as usize);
            signal(SIGCONT, on_cont as *const () as usize);
        }
        Editor {
            history: Vec::new(),
            hist_base: 1,
            hist_file: None,
            loaded: false,
            cooked: None,
            paths: PathCache::default(),
            yank: String::new(),
            cols: 80,
            color: true,
            cursor_row: 0,
            drawn_end_row: 0,
            paste_mode: false,
            pending: VecDeque::new(),
            vi: false,
            keyq: VecDeque::new(),
            vi_find: None,
            vi_dot: None,
            vi_rec: None,
            vi_search: None,
            pushed_input: None,
        }
    }

    /// Record a command line (several lines for one command stay one entry).
    pub fn add_history(&mut self, shell: &Shell, entry: &str) {
        if entry.trim().is_empty() || self.history.last().is_some_and(|l| l == entry) {
            return;
        }
        self.history.push(entry.to_string());
        let max = hist_size(shell);
        if self.history.len() > max {
            let excess = self.history.len() - max;
            self.history.drain(..excess);
            self.hist_base += excess;
        }
        if let Some(f) = &self.hist_file {
            append_history(f, entry);
        }
    }

    /// Once, after `$ENV` (so it can set HISTFILE): read the history file.
    /// Without `persist` (an interactive shell not using the line editor)
    /// the history lives in memory only.
    pub fn open_history(&mut self, shell: &Shell, persist: bool) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        if !persist {
            return;
        }
        self.hist_file = match shell.var("HISTFILE") {
            Some(f) if f.is_empty() => None,
            Some(f) => Some(PathBuf::from(f)),
            None => shell.var("HOME").filter(|h| !h.is_empty()).map(|h| Path::new(&h).join(".zrsh_history")),
        };
        if let Some(f) = &self.hist_file {
            self.history = load_history(f, hist_size(shell));
        }
    }

    /// The history for `fc`: the number of the first entry, and the entries.
    pub fn history(&self) -> (usize, &[String]) {
        (self.hist_base, &self.history)
    }

    /// Drop the newest entry: `fc` replaces its own command line with the
    /// commands it runs (the history file keeps it).
    pub fn pop_history(&mut self) {
        self.history.pop();
    }

    /// Read one line with `prompt`, in vi mode under `set -o vi`.
    /// `shell` is mutable only for `set -b` job reports while reading.
    pub fn read_line(&mut self, shell: &mut Shell, prompt: &str) -> Read {
        self.open_history(shell, true);
        self.paths.begin_prompt(&shell.var("PATH").unwrap_or_default());
        self.color = shell.var("NO_COLOR").is_none_or(|v| v.is_empty());
        self.cols = term_cols();
        self.vi = shell.opts.vi;
        self.raw_on();
        // Output that did not end in a newline: mark it and start the prompt
        // on a fresh line (zsh's PROMPT_SP).
        out(&format!("\x1b[7m%\x1b[0m{}\r\x1b[K", " ".repeat(self.cols - 1)));
        let read = if self.vi { self.edit_vi(shell, prompt) } else { self.edit(shell, prompt) };
        self.raw_off();
        read
    }

    fn raw_on(&mut self) {
        let mut t: Termios = unsafe { std::mem::zeroed() };
        if unsafe { tcgetattr(0, &mut t) } != 0 {
            return;
        }
        // A job that stopped may have left the terminal raw: use the modes
        // the shell last saw instead.
        match self.cooked {
            Some(c) if t.lflag & (ICANON | ECHO) != (ICANON | ECHO) => t = c,
            _ => self.cooked = Some(t),
        }
        t.lflag &= !(ICANON | ECHO | ISIG | IEXTEN);
        t.iflag &= !(ICRNL | IXON);
        t.cc[VMIN] = 1;
        t.cc[VTIME] = 0;
        unsafe { tcsetattr(0, TCSADRAIN, &t) };
        if !cfg!(test) && !self.paste_mode {
            out("\x1b[?2004h");
            self.paste_mode = true;
        }
    }

    fn paste_off(&mut self) {
        if self.paste_mode {
            out("\x1b[?2004l");
            self.paste_mode = false;
        }
    }

    fn end_line(&mut self) {
        self.paste_off();
        out("\r\n");
    }

    fn raw_off(&mut self) {
        self.paste_off();
        if let Some(t) = &self.cooked {
            unsafe { tcsetattr(0, TCSADRAIN, t) };
        }
    }

    fn next_byte(&mut self, timeout: i32) -> Input {
        if let Some(b) = self.pending.pop_front() {
            return Input::Byte(b);
        }
        if cfg!(test) {
            return Input::Eof; // unit tests type into `pending` only
        }
        let mut p = PollFd { fd: 0, events: POLLIN, revents: 0 };
        match unsafe { poll(&mut p, 1, timeout) } {
            0 => return Input::Timeout,
            r if r < 0 => return Input::Signal,
            _ => {}
        }
        let mut buf = [0u8; 256];
        let n = unsafe { read(0, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            return Input::Signal;
        }
        if n <= 0 {
            return Input::Eof;
        }
        self.pending.extend(&buf[1..n as usize]);
        Input::Byte(buf[0])
    }

    /// A byte that is part of a sequence already started.
    fn follow(&mut self) -> Option<u8> {
        match self.next_byte(50) {
            Input::Byte(b) => Some(b),
            _ => None,
        }
    }

    fn read_key(&mut self) -> Key {
        let b = match self.next_byte(-1) {
            Input::Byte(b) => b,
            Input::Signal | Input::Timeout => return Key::Signal,
            Input::Eof => return Key::Eof,
        };
        match b {
            b'\r' | b'\n' => Key::Enter,
            b'\t' => Key::Tab,
            0x7f | 0x08 => Key::Backspace,
            0x1b => self.read_escape(),
            0..=0x1f => Key::Ctrl(b),
            0x20..=0x7e => Key::Char(b as char),
            _ => {
                let len = match b {
                    0xf0.. => 4,
                    0xe0.. => 3,
                    0xc0.. => 2,
                    _ => return Key::Other,
                };
                let mut bytes = vec![b];
                for _ in 1..len {
                    match self.follow() {
                        Some(c) => bytes.push(c),
                        None => return Key::Other,
                    }
                }
                std::str::from_utf8(&bytes).ok().and_then(|s| s.chars().next()).map_or(Key::Other, Key::Char)
            }
        }
    }

    fn read_escape(&mut self) -> Key {
        match self.follow() {
            Some(b'[') => {
                let mut params = String::new();
                let fin = loop {
                    match self.follow() {
                        Some(c @ 0x40..=0x7e) => break c,
                        Some(c) => params.push(c as char),
                        None => return Key::Other,
                    }
                };
                let modified = params.contains(';');
                match (fin, params.as_str()) {
                    (b'A', _) => Key::Up,
                    (b'B', _) => Key::Down,
                    (b'C', _) if modified => Key::WordRight,
                    (b'D', _) if modified => Key::WordLeft,
                    (b'C', _) => Key::Right,
                    (b'D', _) => Key::Left,
                    (b'H', _) | (b'~', "1" | "7") => Key::Home,
                    (b'F', _) | (b'~', "4" | "8") => Key::End,
                    (b'~', "3") => Key::Delete,
                    (b'~', "200") => self.read_bracketed_paste(),
                    (b'Z', _) => Key::BackTab,
                    _ => Key::Other,
                }
            }
            Some(b'O') => match self.follow() {
                Some(b'A') => Key::Up,
                Some(b'B') => Key::Down,
                Some(b'C') => Key::Right,
                Some(b'D') => Key::Left,
                Some(b'H') => Key::Home,
                Some(b'F') => Key::End,
                _ => Key::Other,
            },
            // vi: ESC is a key of its own; what came right after it is the
            // next key (typed fast, or pasted).
            Some(b) if self.vi => {
                self.pending.push_front(b);
                Key::Esc
            }
            None if self.vi => Key::Esc,
            Some(0x7f | 0x08) => Key::AltBackspace,
            Some(c) if c.is_ascii_graphic() => Key::Alt(c.to_ascii_lowercase() as char),
            _ => Key::Other,
        }
    }

    /// Consume bytes inside `\x1b[200~ ... \x1b[201~` (bracketed paste) so
    /// embedded newlines and tabs are inserted as text without premature execution.
    fn read_bracketed_paste(&mut self) -> Key {
        const END_MARKER: &[u8] = b"\x1b[201~";
        let mut bytes = Vec::new();
        loop {
            match self.next_byte(200) {
                Input::Byte(0) => {}
                Input::Byte(b) => {
                    bytes.push(b);
                    if bytes.ends_with(END_MARKER) {
                        bytes.truncate(bytes.len() - END_MARKER.len());
                        break;
                    }
                }
                Input::Timeout | Input::Signal | Input::Eof => break,
            }
        }
        let s = String::from_utf8_lossy(&bytes).replace("\r\n", "\n").replace('\r', "\n");
        Key::Paste(s)
    }

    fn ghost_suffix(&self, buf: &[char], pos: usize) -> String {
        if !self.color || buf.is_empty() || pos < buf.len() || buf.contains(&'\n') {
            return String::new();
        }
        let typed: String = buf.iter().collect();
        self.history
            .iter()
            .rev()
            .find_map(|h| {
                let rest = h.strip_prefix(&typed)?;
                let line = rest.split('\n').next().unwrap_or("");
                (!line.is_empty()).then(|| line.to_string())
            })
            .unwrap_or_default()
    }

    fn refresh(&mut self, shell: &Shell, prompt: &str, buf: &[char], pos: usize) {
        self.refresh_ghost(shell, prompt, buf, pos, "");
    }

    fn refresh_ghost(&mut self, shell: &Shell, prompt: &str, buf: &[char], pos: usize, ghost: &str) {
        let cols = self.cols;
        let p_end = advance((0, 0), visible(prompt).chars(), cols);
        let end = advance(p_end, buf.iter().copied().chain(ghost.chars()), cols);
        let cur = shown(advance(p_end, buf[..pos].iter().copied(), cols), cols);
        let mut s = String::new();
        if self.cursor_row > 0 {
            let _ = write!(s, "\x1b[{}A", self.cursor_row);
        }
        s.push_str("\r\x1b[J");
        s.push_str(prompt);
        let styles = if self.color {
            highlight(buf, &|name| resolves(shell, &self.paths, name))
        } else {
            vec![Style::Plain; buf.len()]
        };
        let mut style = Style::Plain;
        for (&c, &st) in buf.iter().zip(&styles) {
            if st != style {
                let _ = write!(s, "\x1b[0;{}m", st.sgr());
                style = st;
            }
            match c {
                '\n' => s.push('\n'),
                c if (c as u32) < 0x20 || c == '\x7f' => {
                    s.push('^');
                    s.push(((c as u8) ^ 0x40) as char);
                }
                c => s.push(c),
            }
        }
        if style != Style::Plain {
            s.push_str("\x1b[0m");
        }
        if !ghost.is_empty() {
            s.push_str("\x1b[0;90m");
            for c in ghost.chars() {
                if (c as u32) < 0x20 || c == '\x7f' {
                    s.push('^');
                    s.push(((c as u8) ^ 0x40) as char);
                } else {
                    s.push(c);
                }
            }
            s.push_str("\x1b[0m");
        }
        let mut end_row = end.0;
        if end.1 >= cols {
            s.push_str("\r\n");
            end_row += 1;
        }
        if end_row > cur.0 {
            let _ = write!(s, "\x1b[{}A", end_row - cur.0);
        }
        s.push('\r');
        if cur.1 > 0 {
            let _ = write!(s, "\x1b[{}C", cur.1);
        }
        self.cursor_row = cur.0;
        self.drawn_end_row = end_row;
        out(&s);
    }

    /// Move below the edited text (before printing under it).
    fn below(&mut self, prompt: &str, buf: &[char]) {
        let p_end = advance((0, 0), visible(prompt).chars(), self.cols);
        let end = shown(advance(p_end, buf.iter().copied(), self.cols), self.cols);
        let bottom = end.0.max(self.drawn_end_row);
        let mut s = String::new();
        if bottom > self.cursor_row {
            let _ = write!(s, "\x1b[{}B", bottom - self.cursor_row);
        }
        s.push_str("\r\n");
        out(&s);
        self.cursor_row = 0;
        self.drawn_end_row = 0;
    }

    fn list(&mut self, prompt: &str, buf: &[char], names: &[&str]) {
        self.below(prompt, buf);
        let width = names.iter().map(|n| str_width(n)).max().unwrap_or(0) + 2;
        let per_row = (self.cols / width).max(1);
        let rows = names.len().div_ceil(per_row);
        let mut s = String::new();
        for r in 0..rows {
            for c in 0..per_row {
                if let Some(n) = names.get(c * rows + r) {
                    s.push_str(n);
                    if c + 1 < per_row && (c + 1) * rows + r < names.len() {
                        s.push_str(&" ".repeat(width - str_width(n)));
                    }
                }
            }
            s.push_str("\r\n");
        }
        out(&s);
    }

    /// What arrived while waiting for a key: a resize, a continue after a
    /// stop, or (`set -b`) jobs to report above the line being edited.
    fn signals(&mut self, shell: &mut Shell, prompt: &str, buf: &[char], pos: usize) {
        if WINCH.swap(false, SeqCst) {
            // Terminals that reflow on resize (most do) have rewrapped
            // what was drawn: find the cursor row at the new width.
            self.cols = term_cols();
            let p_end = advance((0, 0), visible(prompt).chars(), self.cols);
            self.cursor_row = shown(advance(p_end, buf[..pos].iter().copied(), self.cols), self.cols).0;
            self.refresh(shell, prompt, buf, pos);
        }
        if CONT.swap(false, SeqCst) {
            self.raw_on();
            self.refresh(shell, prompt, buf, pos);
        }
        if let Some(reports) = shell.async_reports() {
            self.below(prompt, buf);
            let _ = std::io::stderr().write_all(&reports);
            self.refresh(shell, prompt, buf, pos);
        }
    }

    fn edit(&mut self, shell: &mut Shell, ps: &str) -> Read {
        let mut buf: Vec<char> = if shell.at_ps1 {
            self.pushed_input.take().map(|s| s.chars().collect()).unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut pos = buf.len();
        let mut hidx = self.history.len();
        let mut scratch: Vec<char> = Vec::new();
        let mut hist_prefix: Option<String> = None;
        let mut search: Option<Search> = None;
        let mut tabbed = false;
        let mut ctrl_x = false;
        let mut undo: Vec<(Vec<char>, usize)> = Vec::new();
        let mut menu: Option<(usize, usize, Vec<Cand>, Option<usize>)> = None;
        self.cursor_row = 0;
        self.drawn_end_row = 0;
        let mut prompt = ps.to_string();
        self.refresh(shell, &prompt, &buf, pos);
        loop {
            if INTERRUPTED.load(SeqCst) {
                return Read::End;
            }
            self.signals(shell, &prompt, &buf, pos);
            let key = self.read_key();
            if key == Key::Signal {
                continue; // flags are handled at the top
            }
            // Ctrl-R: incremental search through history, newest first.
            if let Some(s) = &mut search {
                let find = |hist: &[String], q: &str, below: usize| (0..below).rev().find(|&i| hist[i].contains(q));
                let mut handled = true;
                match key {
                    Key::Char(c) => {
                        s.query.push(c);
                        match find(&self.history, &s.query, (s.at + 1).min(self.history.len())) {
                            Some(i) => s.at = i,
                            None => s.failed = true,
                        }
                    }
                    Key::Ctrl(0x12) => match find(&self.history, &s.query, s.at) {
                        Some(i) => s.at = i,
                        None => s.failed = true,
                    },
                    Key::Backspace => {
                        s.query.pop();
                        s.failed = false;
                        match find(&self.history, &s.query, self.history.len()) {
                            Some(i) => s.at = i,
                            None => s.failed = !s.query.is_empty(),
                        }
                    }
                    Key::Ctrl(0x07 | 0x03) => {
                        (buf, pos) = s.saved.clone();
                        search = None;
                    }
                    _ => handled = false,
                }
                if let Some(s) = &search {
                    if !s.failed && s.at < self.history.len() {
                        let entry = &self.history[s.at];
                        buf = entry.chars().collect();
                        pos = entry.find(&s.query).map_or(0, |b| entry[..b].chars().count());
                    }
                }
                if handled {
                    prompt = match &search {
                        Some(s) => format!("({}reverse-i-search)`{}': ", if s.failed { "failed " } else { "" }, s.query),
                        None => ps.to_string(),
                    };
                    self.refresh(shell, &prompt, &buf, pos);
                    continue;
                }
                search = None;
                prompt = ps.to_string();
            }
            let prev_state = (buf.clone(), pos);
            let mut is_undo = false;
            if std::mem::take(&mut ctrl_x) {
                tabbed = false;
                menu = None;
                let chord = key_to_spec(&key)
                    .map(|s| format!("^X{}", s))
                    .or_else(|| match key {
                        Key::Char(c) if c.is_ascii_graphic() => Some(format!("^X{}", c.to_ascii_lowercase())),
                        _ => None,
                    });
                if let Some(func) = chord
                    .as_deref()
                    .and_then(|sp| shell.keybindings.iter().find(|(k, _)| k == sp).map(|(_, f)| f.clone()))
                {
                    if let Some(read) = self.apply_widget(shell, &func, &prompt, &mut buf, &mut pos, &mut undo, prev_state) {
                        return read;
                    }
                } else {
                    match key {
                        Key::Ctrl(0x05) | Key::Char('e' | 'E') => {
                            self.refresh(shell, &prompt, &buf, buf.len());
                            self.end_line();
                            return Read::VisualEdit(buf.into_iter().collect());
                        }
                        Key::Ctrl(0x15 | 0x1f) | Key::Char('u' | 'U') => {
                            is_undo = true;
                            if let Some((ub, up)) = undo.pop() {
                                buf = ub;
                                pos = up;
                            } else {
                                out("\x07");
                            }
                        }
                        _ => out("\x07"),
                    }
                }
                let ghost = self.ghost_suffix(&buf, pos);
                self.refresh_ghost(shell, &prompt, &buf, pos, &ghost);
                let _ = is_undo;
                continue;
            }
            if key != Key::Ctrl(0x18) || shell.keybindings.iter().any(|(k, _)| k == "^X") {
                if let Some(func) = key_to_spec(&key)
                    .and_then(|sp| shell.keybindings.iter().find(|(k, _)| *k == sp).map(|(_, f)| f.clone()))
                {
                    tabbed = false;
                    menu = None;
                    if let Some(read) = self.apply_widget(shell, &func, &prompt, &mut buf, &mut pos, &mut undo, prev_state) {
                        return read;
                    }
                    let ghost = self.ghost_suffix(&buf, pos);
                    self.refresh_ghost(shell, &prompt, &buf, pos, &ghost);
                    continue;
                }
            }
            if !matches!(key, Key::Up | Key::Down) {
                hist_prefix = None;
            }
            let is_tab_key = matches!(key, Key::Tab | Key::BackTab);
            if !is_tab_key {
                menu = None;
            }
            let was_tab = std::mem::replace(&mut tabbed, is_tab_key);
            match key {
                Key::Ctrl(0x18) => {
                    ctrl_x = true;
                }
                Key::Ctrl(0x1f) => {
                    is_undo = true;
                    if let Some((ub, up)) = undo.pop() {
                        buf = ub;
                        pos = up;
                    } else {
                        out("\x07");
                    }
                }
                Key::Char(c) => {
                    buf.insert(pos, c);
                    pos += 1;
                }
                Key::Paste(text) => {
                    let pasted: Vec<char> = text.chars().collect();
                    let n = pasted.len();
                    buf.splice(pos..pos, pasted);
                    pos += n;
                }
                Key::Enter => {
                    pos = buf.len();
                    self.refresh(shell, &prompt, &buf, pos);
                    self.end_line();
                    let mut line: String = buf.into_iter().collect();
                    line.push('\n');
                    return Read::Line(line);
                }
                Key::Ctrl(0x03) => {
                    // Ctrl-C: the caller drops the line and sets `$?` to 130.
                    self.refresh(shell, &prompt, &buf, buf.len());
                    out("^C");
                    INTERRUPTED.store(true, SeqCst);
                    return Read::End;
                }
                Key::Ctrl(0x04) if buf.is_empty() => {
                    self.end_line();
                    return Read::End;
                }
                Key::Eof => {
                    self.end_line(); // the terminal went away
                    return Read::End;
                }
                Key::Ctrl(0x04) | Key::Delete => {
                    if pos < buf.len() {
                        buf.remove(pos);
                    }
                }
                Key::Backspace => {
                    if pos > 0 {
                        pos -= 1;
                        buf.remove(pos);
                    }
                }
                Key::Ctrl(0x01) | Key::Home => pos = 0,
                Key::Ctrl(0x05) | Key::End => {
                    if pos < buf.len() {
                        pos = buf.len();
                    } else {
                        let g = self.ghost_suffix(&buf, pos);
                        if !g.is_empty() {
                            buf.extend(g.chars());
                            pos = buf.len();
                        }
                    }
                }
                Key::Ctrl(0x02) | Key::Left => pos = pos.saturating_sub(1),
                Key::Ctrl(0x06) | Key::Right => {
                    if pos < buf.len() {
                        pos += 1;
                    } else {
                        let g = self.ghost_suffix(&buf, pos);
                        if !g.is_empty() {
                            buf.extend(g.chars());
                            pos = buf.len();
                        }
                    }
                }
                Key::Alt('b') | Key::WordLeft => pos = word_left(&buf, pos),
                Key::Alt('f') | Key::WordRight => {
                    if pos < buf.len() {
                        pos = word_right(&buf, pos);
                    } else {
                        let g = self.ghost_suffix(&buf, pos);
                        if !g.is_empty() {
                            let gchars: Vec<char> = g.chars().collect();
                            let n = word_right(&gchars, 0);
                            buf.extend(&gchars[..n]);
                            pos = buf.len();
                        }
                    }
                }
                Key::Ctrl(0x0b) => self.yank = buf.drain(pos..).collect(),
                Key::Ctrl(0x15) => {
                    self.yank = buf.drain(..pos).collect();
                    pos = 0;
                }
                Key::Ctrl(0x17) => {
                    // Ctrl-W: back to the previous blank.
                    let mut i = pos;
                    while i > 0 && buf[i - 1].is_whitespace() {
                        i -= 1;
                    }
                    while i > 0 && !buf[i - 1].is_whitespace() {
                        i -= 1;
                    }
                    self.yank = buf.drain(i..pos).collect();
                    pos = i;
                }
                Key::AltBackspace => {
                    let i = word_left(&buf, pos);
                    self.yank = buf.drain(i..pos).collect();
                    pos = i;
                }
                Key::Alt('d') => {
                    let i = word_right(&buf, pos);
                    self.yank = buf.drain(pos..i).collect();
                }
                Key::Alt('u') => {
                    let end = word_right(&buf, pos);
                    let mut next = Vec::with_capacity(end - pos);
                    for &ch in &buf[pos..end] {
                        next.extend(ch.to_uppercase());
                    }
                    let n = next.len();
                    buf.splice(pos..end, next);
                    pos += n;
                }
                Key::Alt('l') => {
                    let end = word_right(&buf, pos);
                    let mut next = Vec::with_capacity(end - pos);
                    for &ch in &buf[pos..end] {
                        next.extend(ch.to_lowercase());
                    }
                    let n = next.len();
                    buf.splice(pos..end, next);
                    pos += n;
                }
                Key::Alt('c') => {
                    let end = word_right(&buf, pos);
                    let mut first = true;
                    let mut next = Vec::with_capacity(end - pos);
                    for &ch in &buf[pos..end] {
                        if ch.is_alphanumeric() {
                            if first {
                                next.extend(ch.to_uppercase());
                                first = false;
                            } else {
                                next.extend(ch.to_lowercase());
                            }
                        } else {
                            next.push(ch);
                        }
                    }
                    let n = next.len();
                    buf.splice(pos..end, next);
                    pos += n;
                }
                Key::Alt('t') => {
                    let mut w2_end = word_right(&buf, pos);
                    let mut w2_start = word_left(&buf, w2_end);
                    if w2_start >= w2_end {
                        w2_end = pos;
                        w2_start = word_left(&buf, w2_end);
                    }
                    let w1_start = word_left(&buf, w2_start);
                    let w1_end = word_right(&buf, w1_start);
                    if w1_start < w1_end && w1_end <= w2_start && w2_start < w2_end {
                        let mut swapped = Vec::with_capacity(w2_end - w1_start);
                        swapped.extend_from_slice(&buf[w2_start..w2_end]);
                        swapped.extend_from_slice(&buf[w1_end..w2_start]);
                        swapped.extend_from_slice(&buf[w1_start..w1_end]);
                        buf.splice(w1_start..w2_end, swapped);
                        pos = w2_end;
                    }
                }
                Key::Ctrl(0x19) => {
                    for c in self.yank.chars() {
                        buf.insert(pos, c);
                        pos += 1;
                    }
                }
                Key::Ctrl(0x14) => {
                    // Ctrl-T: swap the characters around the cursor.
                    if buf.len() >= 2 && pos > 0 {
                        let p = if pos == buf.len() { pos - 1 } else { pos };
                        buf.swap(p - 1, p);
                        pos = p + 1;
                    }
                }
                Key::Ctrl(0x0c) => {
                    out("\x1b[H\x1b[2J");
                    self.cursor_row = 0;
                }
                Key::Up => {
                    let line_start = buf[..pos].iter().rposition(|&c| c == '\n').map_or(0, |i| i + 1);
                    if line_start > 0 && hist_prefix.is_none() {
                        let col = pos - line_start;
                        let prev_end = line_start - 1;
                        let prev_start = buf[..prev_end].iter().rposition(|&c| c == '\n').map_or(0, |i| i + 1);
                        pos = (prev_start + col).min(prev_end);
                    } else {
                        if hist_prefix.is_none() {
                            if hidx == self.history.len() {
                                scratch = buf.clone();
                            }
                            hist_prefix = Some(buf[..pos].iter().collect());
                        }
                        let pfx = hist_prefix.as_deref().unwrap_or("");
                        if let Some(found) = (0..hidx).rev().find(|&i| self.history[i].starts_with(pfx)) {
                            hidx = found;
                            buf = self.history[hidx].chars().collect();
                            pos = buf.len();
                        }
                    }
                }
                Key::Down => {
                    let line_end = buf[pos..].iter().position(|&c| c == '\n').map_or(buf.len(), |i| pos + i);
                    if line_end < buf.len() && hist_prefix.is_none() {
                        let line_start = buf[..pos].iter().rposition(|&c| c == '\n').map_or(0, |i| i + 1);
                        let col = pos - line_start;
                        let next_start = line_end + 1;
                        let next_end = buf[next_start..].iter().position(|&c| c == '\n').map_or(buf.len(), |i| next_start + i);
                        pos = (next_start + col).min(next_end);
                    } else if hidx < self.history.len() {
                        let pfx = hist_prefix.as_deref().unwrap_or("");
                        if let Some(found) = (hidx + 1..self.history.len()).find(|&i| self.history[i].starts_with(pfx)) {
                            hidx = found;
                            buf = self.history[hidx].chars().collect();
                            pos = buf.len();
                        } else {
                            hidx = self.history.len();
                            buf = scratch.clone();
                            pos = buf.len();
                            hist_prefix = None;
                        }
                    }
                }
                Key::Ctrl(0x10) => {
                    if hidx > 0 {
                        if hidx == self.history.len() {
                            scratch = buf.clone();
                        }
                        hidx -= 1;
                        buf = self.history[hidx].chars().collect();
                        pos = buf.len();
                    }
                }
                Key::Ctrl(0x0e) => {
                    if hidx < self.history.len() {
                        hidx += 1;
                        buf = if hidx == self.history.len() { scratch.clone() } else { self.history[hidx].chars().collect() };
                        pos = buf.len();
                    }
                }
                Key::Alt('p') => {
                    // Prefix history search backward (`buf[..pos]` stays anchored).
                    let prefix: String = buf[..pos].iter().collect();
                    if let Some(found) = (0..hidx).rev().find(|&i| self.history[i].starts_with(&prefix)) {
                        if hidx == self.history.len() {
                            scratch = buf.clone();
                        }
                        hidx = found;
                        buf = self.history[hidx].chars().collect();
                    }
                }
                Key::Alt('n') => {
                    // Prefix history search forward.
                    if hidx < self.history.len() {
                        let prefix: String = buf[..pos].iter().collect();
                        if let Some(found) = (hidx + 1..self.history.len()).find(|&i| self.history[i].starts_with(&prefix)) {
                            hidx = found;
                            buf = self.history[hidx].chars().collect();
                        } else {
                            hidx = self.history.len();
                            buf = scratch.clone();
                            pos = pos.min(buf.len());
                        }
                    }
                }
                Key::Alt('.' | '_') => {
                    // Insert the last word of the newest history entry.
                    if let Some(last_entry) = self.history.last() {
                        let spans = token_spans(last_entry);
                        if let Some((_, s, e)) = spans.iter().rev().find(|(t, _, _)| matches!(t, Tok::Word(_))) {
                            let chars: Vec<char> = last_entry.chars().collect();
                            let word_chars = &chars[(*s).min(chars.len())..(*e).min(chars.len())];
                            buf.splice(pos..pos, word_chars.iter().copied());
                            pos += word_chars.len();
                        }
                    }
                }
                Key::Ctrl(0x12) => {
                    search = Some(Search { query: String::new(), at: self.history.len(), failed: false, saved: (buf.clone(), pos) });
                    prompt = "(reverse-i-search)`': ".to_string();
                }
                Key::Tab | Key::BackTab => {
                    let backward = key == Key::BackTab;
                    let cycled = if let Some((m_start, ref mut m_end, ref cands, ref mut idx)) = menu {
                        if pos == *m_end && cands.len() > 1 {
                            let next = match (*idx, backward) {
                                (None, false) => 0,
                                (None, true) => cands.len() - 1,
                                (Some(cur), false) => (cur + 1) % cands.len(),
                                (Some(cur), true) => (cur + cands.len() - 1) % cands.len(),
                            };
                            *idx = Some(next);
                            let c = &cands[next];
                            let text = if c.end == "}" { format!("{}}}", c.text) } else { c.text.clone() };
                            buf.splice(m_start..*m_end, text.chars());
                            let new_end = m_start + text.chars().count();
                            *m_end = new_end;
                            pos = new_end;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !cycled {
                        menu = None;
                        self.paths.refresh(&shell.var("PATH").unwrap_or_default());
                        let (start, cands) = complete(shell, &self.paths, &buf, pos);
                        let typed: String = buf[start..pos].iter().collect();
                        let insert = match cands.len() {
                            0 => None,
                            1 => Some(format!("{}{}", cands[0].text, cands[0].end)),
                            _ if backward => None,
                            _ => Some(common_prefix(&cands)).filter(|p| p.chars().count() > typed.chars().count()),
                        };
                        match insert {
                            Some(text) => {
                                buf.splice(start..pos, text.chars());
                                pos = start + text.chars().count();
                            }
                            None if cands.len() > 1 && (was_tab || backward) => {
                                let names: Vec<&str> = cands.iter().map(|c| c.show.as_str()).collect();
                                self.list(&prompt, &buf, &names);
                                if backward {
                                    let last = cands.len() - 1;
                                    let c = &cands[last];
                                    let text = if c.end == "}" { format!("{}}}", c.text) } else { c.text.clone() };
                                    buf.splice(start..pos, text.chars());
                                    pos = start + text.chars().count();
                                    menu = Some((start, pos, cands, Some(last)));
                                } else {
                                    menu = Some((start, pos, cands, None));
                                }
                            }
                            None => out("\x07"),
                        }
                    }
                }
                _ => {}
            }
            if !is_undo && buf != prev_state.0 {
                if undo.len() >= 128 {
                    undo.remove(0);
                }
                undo.push(prev_state);
            }
            let ghost = if search.is_none() { self.ghost_suffix(&buf, pos) } else { String::new() };
            self.refresh_ghost(shell, &prompt, &buf, pos, &ghost);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_widget(
        &mut self,
        shell: &mut Shell,
        func: &str,
        prompt: &str,
        buf: &mut Vec<char>,
        pos: &mut usize,
        undo: &mut Vec<(Vec<char>, usize)>,
        prev_state: (Vec<char>, usize),
    ) -> Option<Read> {
        let last_hist = self.history.last().cloned().unwrap_or_default();
        self.raw_off();
        let outcome = shell.run_widget(func, buf, *pos, &last_hist);
        self.raw_on();
        self.cols = term_cols();
        if let Some(w) = outcome {
            if w.clear_screen {
                out("\x1b[H\x1b[2J");
                self.cursor_row = 0;
                self.drawn_end_row = 0;
            } else if w.forked && !cfg!(test) {
                self.cursor_row = 0;
                self.drawn_end_row = 0;
                out(&format!("\x1b[7m%\x1b[0m{}\r\x1b[K", " ".repeat(self.cols.saturating_sub(1))));
            }
            if w.push_input {
                if !w.buf.is_empty() {
                    self.pushed_input = Some(w.buf.iter().collect());
                }
                buf.clear();
                *pos = 0;
            } else {
                *buf = w.buf;
                *pos = w.pos;
            }
            if *buf != prev_state.0 {
                if undo.len() >= 128 {
                    undo.remove(0);
                }
                undo.push(prev_state);
            }
            if w.accept {
                *pos = buf.len();
                self.refresh(shell, prompt, buf, *pos);
                self.end_line();
                let mut line: String = buf.iter().collect();
                line.push('\n');
                return Some(Read::Line(line));
            }
        }
        None
    }
}

fn key_to_spec(k: &Key) -> Option<String> {
    match k {
        Key::Ctrl(0) => Some("^@".into()),
        Key::Ctrl(b @ 1..=26) => Some(format!("^{}", (b + b'@') as char)),
        Key::Ctrl(27) | Key::Esc => Some("^[".into()),
        Key::Ctrl(28) => Some("^\\".into()),
        Key::Ctrl(29) => Some("^]".into()),
        Key::Ctrl(30) => Some("^^".into()),
        Key::Ctrl(31) => Some("^_".into()),
        Key::Tab => Some("^I".into()),
        Key::Enter => Some("^M".into()),
        Key::Backspace => Some("^?".into()),
        Key::Alt(c) => Some(format!("^[{}", c.to_ascii_lowercase())),
        _ => None,
    }
}

// ---------------------------------------------------------------- vi mode

// Indexes of the terminal's special characters in `Termios::cc` (Linux).
const VINTR: usize = 0;
const VERASE: usize = 2;
const VKILL: usize = 3;
const VEOF: usize = 4;

/// The line being edited in vi mode (POSIX sh "Command Line Editing
/// (vi-mode)"). The edit line is the newest history line: changing an
/// older line shown with `k` first makes a copy of it the edit line.
struct Vi {
    buf: Vec<char>,
    pos: usize,
    insert: bool,
    /// `R`: typed characters replace the ones under the cursor.
    replace: bool,
    /// History index of the line shown; `history.len()` is the edit line.
    hidx: usize,
    /// The edit line while an older line is shown.
    edit_line: Vec<char>,
    /// The edit line before its changes, for `U`.
    orig: Vec<char>,
    /// The line before the last change, for `u`.
    undo: (Vec<char>, usize),
    /// `@` aliases expanded on this line (a loop guard).
    macros: usize,
}

impl Vi {
    /// A new line: empty, in insert mode (POSIX), after `newest` history lines.
    fn new(newest: usize) -> Self {
        Vi {
            buf: Vec::new(),
            pos: 0,
            insert: true,
            replace: false,
            hidx: newest,
            edit_line: Vec::new(),
            orig: Vec::new(),
            undo: (Vec::new(), 0),
            macros: 0,
        }
    }
}

/// vi word classes: blank, word (letters, digits, `_`) and other; in a
/// bigword every non-blank is alike.
fn class(c: char, big: bool) -> u8 {
    if c.is_whitespace() {
        0
    } else if big || c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

/// Start of the next word after `i`, or `buf.len()`.
fn next_word(buf: &[char], mut i: usize, big: bool) -> usize {
    let n = buf.len();
    if i >= n {
        return n;
    }
    let k = class(buf[i], big);
    if k != 0 {
        while i < n && class(buf[i], big) == k {
            i += 1;
        }
    }
    while i < n && class(buf[i], big) == 0 {
        i += 1;
    }
    i
}

/// End of the word at `i`, or of the next one when `i` ends a word; `i`
/// when there is none.
fn word_end(buf: &[char], i: usize, big: bool) -> usize {
    let n = buf.len();
    let mut j = i + 1;
    while j < n && class(buf[j], big) == 0 {
        j += 1;
    }
    if j >= n {
        return i;
    }
    let k = class(buf[j], big);
    while j + 1 < n && class(buf[j + 1], big) == k {
        j += 1;
    }
    j
}

/// Start of the word at `i`, or of the previous one when `i` starts a word.
fn word_back(buf: &[char], i: usize, big: bool) -> usize {
    let mut j = i.min(buf.len());
    while j > 0 && class(buf[j - 1], big) == 0 {
        j -= 1;
    }
    if j == 0 {
        return 0;
    }
    let k = class(buf[j - 1], big);
    while j > 0 && class(buf[j - 1], big) == k {
        j -= 1;
    }
    j
}

/// `f` `F` `t` `T` (`again` for `;` and `,`: a `t` or `T` must get past the
/// character it stopped next to): the target and whether it is inclusive.
fn find_char(buf: &[char], pos: usize, kind: char, ch: char, n: usize, again: bool) -> Option<(usize, bool)> {
    if matches!(kind, 'f' | 't') {
        let from = pos + 1 + (kind == 't' && again) as usize;
        let i = (from..buf.len()).filter(|&i| buf[i] == ch).nth(n - 1)?;
        Some((if kind == 't' { i - 1 } else { i }, true))
    } else {
        let below = pos.saturating_sub((kind == 'T' && again) as usize);
        let i = (0..below).rev().filter(|&i| buf[i] == ch).nth(n - 1)?;
        Some((if kind == 'T' { i + 1 } else { i }, false))
    }
}

/// The bigword at `pos`, or the empty one after it when `pos` is a blank.
fn bigword(buf: &[char], pos: usize) -> (usize, usize) {
    if pos >= buf.len() || buf[pos].is_whitespace() {
        let p = (pos + 1).min(buf.len());
        return (p, p);
    }
    let (mut s, mut e) = (pos, pos);
    while s > 0 && !buf[s - 1].is_whitespace() {
        s -= 1;
    }
    while e < buf.len() && !buf[e].is_whitespace() {
        e += 1;
    }
    (s, e)
}

/// Pathname expansions of a bigword for vi `=`, `\` and `*`, with whether
/// each is a directory. Without `?`, `*` or `[` a `*` is added; a leading
/// `~/` is HOME. Only pathname expansion: nothing typed is run.
fn expansions(word: &str, home: &str) -> Vec<(String, bool)> {
    let mut pat = dequote(word);
    if !pat.contains(['*', '?', '[']) {
        pat.push('*');
    }
    let home = home.trim_end_matches('/');
    let tilde = pat.starts_with("~/") && !home.is_empty();
    if tilde {
        let mut escaped = String::new();
        for c in home.chars() {
            if "*?[\\".contains(c) {
                escaped.push('\\');
            }
            escaped.push(c);
        }
        pat = format!("{}{}", escaped, &pat[1..]);
    }
    crate::exec::glob_expand(&pat)
        .into_iter()
        .map(|p| {
            let dir = Path::new(&*crate::bytes::os(&p)).is_dir();
            let shown = match p.strip_prefix(home).filter(|_| tilde) {
                Some(rest) => format!("~{}", rest),
                None => p,
            };
            (shown, dir)
        })
        .collect()
}

/// A path as typed back on the line: quoted, a leading `~` kept.
fn requote(path: &str) -> String {
    match path.strip_prefix('~') {
        Some(rest) => format!("~{}", quote_inner(rest)),
        None => quote(path),
    }
}

impl Editor {
    fn edit_vi(&mut self, shell: &mut Shell, prompt: &str) -> Read {
        let mut v = Vi::new(self.history.len());
        self.keyq.clear();
        self.vi_rec = None;
        self.cursor_row = 0;
        self.refresh(shell, prompt, &v.buf, v.pos);
        loop {
            if INTERRUPTED.load(SeqCst) {
                return Read::End;
            }
            self.signals(shell, prompt, &v.buf, v.pos);
            let key = match self.keyq.pop_front() {
                Some(k) => k,
                None => self.read_key(),
            };
            if let Some(read) = self.vi_key(shell, &mut v, key, prompt) {
                return read;
            }
            self.refresh(shell, prompt, &v.buf, v.pos);
        }
    }

    fn vi_key(&mut self, shell: &mut Shell, v: &mut Vi, key: Key, prompt: &str) -> Option<Read> {
        match key {
            Key::Signal => None, // handled at the top of the loop
            Key::Eof => {
                self.end_line(); // the terminal went away
                Some(Read::End)
            }
            Key::Enter => {
                self.vi_finish_rec();
                Some(self.vi_accept(shell, v, prompt))
            }
            Key::Paste(text) => {
                self.vi_change(v);
                let pasted: Vec<char> = text.chars().collect();
                let n = pasted.len();
                if n > 0 {
                    let at = if v.insert || v.buf.is_empty() { v.pos } else { (v.pos + 1).min(v.buf.len()) };
                    v.buf.splice(at..at, pasted);
                    v.pos = if v.insert { at + n } else { (at + n).saturating_sub(1) };
                }
                None
            }
            k if self.is_cc(&k, VINTR, 0x03) => {
                // Like emacs mode: the line is dropped and `$?` is 130.
                self.vi_rec = None;
                self.refresh(shell, prompt, &v.buf, v.buf.len());
                out("^C");
                INTERRUPTED.store(true, SeqCst);
                Some(Read::End)
            }
            k if v.insert => self.vi_insert(v, k),
            k => self.vi_command(shell, v, k, prompt),
        }
    }

    /// The terminal's `stty` character `idx` (default `dflt`), as POSIX
    /// asks of vi insert mode. The usual Backspace bytes always erase.
    fn is_cc(&self, key: &Key, idx: usize, dflt: u8) -> bool {
        let b = self.cooked.map_or(dflt, |t| t.cc[idx]);
        match key {
            _ if b == 0 => false, // disabled
            Key::Ctrl(x) => *x == b,
            Key::Backspace => b == 0x7f || b == 0x08,
            Key::Char(c) => *c == b as char,
            _ => false,
        }
    }

    fn vi_accept(&mut self, shell: &Shell, v: &Vi, prompt: &str) -> Read {
        self.refresh(shell, prompt, &v.buf, v.buf.len());
        self.end_line();
        let mut line: String = v.buf.iter().collect();
        line.push('\n');
        Read::Line(line)
    }

    /// The next key of a command being typed (a `.` repeat's first).
    fn vi_next(&mut self) -> Key {
        loop {
            let k = match self.keyq.pop_front() {
                Some(k) => k,
                None => self.read_key(),
            };
            if k != Key::Signal {
                return k;
            }
        }
    }

    /// An insert ends: what it typed becomes the change `.` repeats.
    fn vi_finish_rec(&mut self) {
        if let Some((n, mut keys)) = self.vi_rec.take() {
            if keys.last() != Some(&Key::Esc) {
                keys.push(Key::Esc);
            }
            self.vi_dot = Some((n, keys));
        }
    }

    /// Before a change: a line shown from the history becomes the edit line.
    fn vi_own(&self, v: &mut Vi) {
        if v.hidx != self.history.len() {
            v.hidx = self.history.len();
            v.orig = v.buf.clone();
            v.undo = (v.buf.clone(), v.pos);
        }
    }

    /// Before a command that changes the line: also remember it for `u`.
    fn vi_change(&self, v: &mut Vi) {
        self.vi_own(v);
        v.undo = (v.buf.clone(), v.pos);
    }

    /// Show history line `idx` (`history.len()`: the edit line).
    fn vi_goto(&self, v: &mut Vi, idx: usize) {
        let newest = self.history.len();
        if v.hidx == newest {
            v.edit_line = v.buf.clone();
        }
        v.hidx = idx;
        v.buf = if idx == newest { v.edit_line.clone() } else { self.history[idx].chars().collect() };
        v.pos = 0;
        v.undo = (v.buf.clone(), 0);
    }

    fn vi_insert(&mut self, v: &mut Vi, key: Key) -> Option<Read> {
        // Cursor keys (not POSIX) end the text `.` repeats.
        if matches!(key, Key::Left | Key::Right | Key::Up | Key::Down | Key::Home | Key::End | Key::Delete) {
            self.vi_finish_rec();
        } else if let Some((_, keys)) = &mut self.vi_rec {
            keys.push(key.clone());
        }
        let c = match key {
            Key::Esc => {
                v.insert = false;
                v.replace = false;
                v.pos = v.pos.saturating_sub(1); // onto the last character typed
                self.vi_finish_rec();
                return None;
            }
            k if self.is_cc(&k, VEOF, 0x04) => {
                if v.buf.is_empty() {
                    self.end_line();
                    return Some(Read::End);
                }
                return None; // unspecified elsewhere on the line: ignored
            }
            k if k == Key::Backspace || self.is_cc(&k, VERASE, 0x7f) => {
                if v.pos > 0 {
                    self.vi_own(v);
                    v.pos -= 1;
                    v.buf.remove(v.pos);
                }
                return None;
            }
            k if self.is_cc(&k, VKILL, 0x15) => {
                self.vi_own(v);
                v.buf.clear();
                v.pos = 0;
                return None;
            }
            Key::Ctrl(0x17) => {
                // Back over blanks and punctuation, then over the word.
                let i = word_left(&v.buf, v.pos);
                if i < v.pos {
                    self.vi_own(v);
                    v.buf.drain(i..v.pos);
                    v.pos = i;
                }
                return None;
            }
            Key::Ctrl(0x16) => {
                // Ctrl-V: the next character as it is.
                let next = self.vi_next();
                if let Some((_, keys)) = &mut self.vi_rec {
                    keys.push(next.clone());
                }
                match next {
                    Key::Char(c) => c,
                    Key::Ctrl(b) => b as char,
                    Key::Tab => '\t',
                    Key::Enter => '\r',
                    Key::Backspace => '\x7f',
                    Key::Esc => '\x1b',
                    _ => return None,
                }
            }
            Key::Left => {
                v.pos = v.pos.saturating_sub(1);
                return None;
            }
            Key::Right => {
                v.pos = (v.pos + 1).min(v.buf.len());
                return None;
            }
            Key::Home => {
                v.pos = 0;
                return None;
            }
            Key::End => {
                v.pos = v.buf.len();
                return None;
            }
            Key::Delete => {
                if v.pos < v.buf.len() {
                    self.vi_own(v);
                    v.buf.remove(v.pos);
                }
                return None;
            }
            Key::Up | Key::Down => {
                let newest = self.history.len();
                let to = if key == Key::Up { v.hidx.checked_sub(1) } else { Some(v.hidx + 1).filter(|&i| i <= newest) };
                match to {
                    Some(i) => {
                        self.vi_goto(v, i);
                        v.pos = v.buf.len();
                    }
                    None => bell(),
                }
                return None;
            }
            // Everything else, Tab and control characters included, is text.
            Key::Char(c) => c,
            Key::Tab => '\t',
            Key::Ctrl(b) => b as char,
            _ => return None,
        };
        self.vi_own(v);
        if v.replace && v.pos < v.buf.len() {
            v.buf[v.pos] = c;
        } else {
            v.buf.insert(v.pos, c);
        }
        v.pos += 1;
        None
    }

    /// A count: digits that do not start with 0.
    fn vi_count(&mut self, mut key: Key) -> (Option<usize>, Key) {
        let mut count: Option<usize> = None;
        while let Key::Char(d @ '0'..='9') = key {
            if d == '0' && count.is_none() {
                break; // the `0` motion
            }
            count = Some(count.unwrap_or(0).saturating_mul(10).saturating_add(d as usize - '0' as usize));
            key = self.vi_next();
        }
        (count, key)
    }

    /// Where motion `m` goes from `pos`: the target and whether the
    /// character there is part of the range. Forward motions may give
    /// `buf.len()` (the end, for an operator). `None`: it cannot be done.
    /// `rec` gets the character an `f`-like motion reads.
    fn vi_motion(&mut self, buf: &[char], pos: usize, m: char, count: Option<usize>, rec: &mut Vec<Key>) -> Option<(usize, bool)> {
        let n = count.unwrap_or(1);
        let len = buf.len();
        let last = len.saturating_sub(1);
        let repeat = |f: &dyn Fn(usize) -> usize| (0..n).fold(pos, |i, _| f(i));
        Some(match m {
            'l' | ' ' => ((pos + n).min(len), false),
            'h' => (pos.saturating_sub(n), false),
            'w' | 'W' => (repeat(&|i| next_word(buf, i, m == 'W')), false),
            'e' | 'E' => (repeat(&|i| word_end(buf, i, m == 'E')), true),
            'b' | 'B' => (repeat(&|i| word_back(buf, i, m == 'B')), false),
            '^' => (buf.iter().position(|c| !c.is_whitespace()).unwrap_or(last), false),
            '$' => (last, true),
            '0' => (0, false),
            '|' => ((n - 1).min(last), false),
            'f' | 'F' | 't' | 'T' => {
                let Key::Char(ch) = self.vi_next() else {
                    return None;
                };
                rec.push(Key::Char(ch));
                self.vi_find = Some((m, ch));
                return find_char(buf, pos, m, ch, n, false);
            }
            ';' | ',' => {
                let (kind, ch) = self.vi_find?;
                let kind = match (m, kind) {
                    (';', k) => k,
                    (_, 'f') => 'F',
                    (_, 'F') => 'f',
                    (_, 't') => 'T',
                    _ => 't',
                };
                return find_char(buf, pos, kind, ch, n, true);
            }
            _ => return None,
        })
    }

    fn vi_command(&mut self, shell: &mut Shell, v: &mut Vi, key: Key, prompt: &str) -> Option<Read> {
        let (count, key) = self.vi_count(key);
        // Cursor keys (not POSIX) act as the commands of the same moves.
        let c = match key {
            Key::Char(c) => c,
            Key::Left | Key::Backspace => 'h',
            Key::Right => 'l',
            Key::Up => 'k',
            Key::Down => 'j',
            Key::Home => '0',
            Key::End => '$',
            Key::Delete => 'x',
            Key::Ctrl(0x0c) => return None, // Ctrl-L: the line is drawn again
            Key::Enter | Key::Eof => return self.vi_key(shell, v, key, prompt),
            k if self.is_cc(&k, VINTR, 0x03) => return self.vi_key(shell, v, k, prompt),
            _ => {
                bell();
                return None;
            }
        };
        let n = count.unwrap_or(1);
        let len = v.buf.len();
        let newest = self.history.len();
        match c {
            'h' | 'l' | ' ' | 'w' | 'W' | 'e' | 'E' | 'b' | 'B' | '^' | '$' | '0' | '|' | 'f' | 'F' | 't' | 'T' | ';' | ',' => {
                match self.vi_motion(&v.buf, v.pos, c, count, &mut Vec::new()) {
                    // The cursor stays on a character; a move that cannot
                    // go anywhere alerts.
                    Some((t, _)) if !(t.min(len.saturating_sub(1)) == v.pos && "hl wWeEbB".contains(c)) => {
                        v.pos = t.min(len.saturating_sub(1));
                    }
                    _ => bell(),
                }
            }
            'c' | 'd' | 'y' => {
                let next = self.vi_next();
                let (count2, mkey) = self.vi_count(next);
                let total = match (count, count2) {
                    (Some(a), Some(b)) => Some(a.saturating_mul(b)),
                    (a, b) => a.or(b),
                };
                let Key::Char(m) = mkey else {
                    bell();
                    return None;
                };
                let mut rec = vec![Key::Char(c), Key::Char(m)];
                let on_word = v.pos < len && !v.buf[v.pos].is_whitespace();
                let range = if m == c {
                    Some((0, len)) // cc dd yy: the whole line
                } else if c == 'c' && matches!(m, 'w' | 'W') && on_word {
                    // As in vi, `cw` on a word changes to its end.
                    let big = m == 'W';
                    let mut e = v.pos;
                    while e + 1 < len && class(v.buf[e + 1], big) == class(v.buf[v.pos], big) {
                        e += 1;
                    }
                    let e = (1..total.unwrap_or(1)).fold(e, |i, _| word_end(&v.buf, i, big));
                    Some((v.pos, e + 1))
                } else {
                    self.vi_motion(&v.buf, v.pos, m, total, &mut rec).map(|(t, incl)| {
                        // Toward the end the cursor's character goes too;
                        // toward the start it stays.
                        if t >= v.pos {
                            (v.pos, (t + incl as usize).min(len))
                        } else {
                            (t, v.pos)
                        }
                    })
                };
                let Some((a, b)) = range.filter(|(a, b)| a < b || m == c) else {
                    bell();
                    return None;
                };
                let text: String = v.buf[a..b].iter().collect();
                if c == 'y' {
                    self.yank = text; // the cursor does not move
                    return None;
                }
                self.vi_change(v);
                v.buf.drain(a..b);
                self.yank = text;
                v.pos = a;
                if c == 'd' {
                    v.pos = a.min(v.buf.len().saturating_sub(1));
                    self.vi_dot = Some((total, rec));
                } else {
                    v.insert = true;
                    self.vi_rec = Some((total, rec));
                }
            }
            'C' | 'D' => {
                self.vi_change(v);
                self.yank = v.buf.drain(v.pos.min(len)..).collect();
                if c == 'D' {
                    v.pos = v.pos.min(v.buf.len().saturating_sub(1));
                    self.vi_dot = Some((None, vec![Key::Char('D')]));
                } else {
                    v.pos = v.buf.len();
                    v.insert = true;
                    self.vi_rec = Some((None, vec![Key::Char('C')]));
                }
            }
            'S' => {
                self.vi_change(v);
                self.yank = v.buf.drain(..).collect();
                v.pos = 0;
                v.insert = true;
                self.vi_rec = Some((None, vec![Key::Char('S')]));
            }
            'Y' => self.yank = v.buf[v.pos.min(len)..].iter().collect(),
            'x' | 'X' => {
                let (a, b) = if c == 'x' { (v.pos, (v.pos + n).min(len)) } else { (v.pos.saturating_sub(n), v.pos) };
                if a >= b {
                    bell();
                    return None;
                }
                self.vi_change(v);
                self.yank = v.buf.drain(a..b).collect();
                v.pos = a.min(v.buf.len().saturating_sub(1));
                self.vi_dot = Some((count, vec![Key::Char(c)]));
            }
            'p' | 'P' => {
                if self.yank.is_empty() {
                    bell();
                    return None;
                }
                self.vi_change(v);
                let at = if c == 'p' && len > 0 { v.pos + 1 } else { v.pos };
                let put: Vec<char> = self.yank.chars().collect::<Vec<_>>().repeat(n);
                v.pos = at + put.len() - 1;
                v.buf.splice(at..at, put);
                self.vi_dot = Some((count, vec![Key::Char(c)]));
            }
            'r' => {
                let Key::Char(ch) = self.vi_next() else {
                    bell();
                    return None;
                };
                if len == 0 {
                    bell();
                    return None;
                }
                self.vi_change(v);
                let end = (v.pos + n).min(len);
                v.buf[v.pos..end].fill(ch);
                v.pos = end - 1;
                self.vi_dot = Some((count, vec![Key::Char('r'), Key::Char(ch)]));
            }
            '~' => {
                if len == 0 {
                    bell();
                    return None;
                }
                self.vi_change(v);
                let end = (v.pos + n).min(len);
                for ch in &mut v.buf[v.pos..end] {
                    let mut swapped = if ch.is_lowercase() { ch.to_uppercase().collect::<Vec<_>>() } else { ch.to_lowercase().collect() };
                    if swapped.len() == 1 {
                        *ch = swapped.remove(0);
                    }
                }
                v.pos = end.min(len - 1);
                self.vi_dot = Some((count, vec![Key::Char('~')]));
            }
            'a' | 'A' | 'i' | 'I' | 'R' => {
                self.vi_change(v);
                v.pos = match c {
                    'a' => (v.pos + 1).min(len),
                    'A' => len,
                    'I' => 0,
                    _ => v.pos,
                };
                v.insert = true;
                v.replace = c == 'R';
                self.vi_rec = Some((None, vec![Key::Char(c)]));
            }
            '_' => {
                // A bigword of the previous line (the last, or the count-th).
                let prev = self.history.last().cloned().unwrap_or_default();
                let words: Vec<&str> = prev.split_whitespace().collect();
                let Some(word) = (match count {
                    Some(k) => k.checked_sub(1).and_then(|k| words.get(k)),
                    None => words.last(),
                }) else {
                    bell();
                    return None;
                };
                self.vi_change(v);
                let at = (v.pos + 1).min(len);
                let text: Vec<char> = std::iter::once(' ').chain(word.chars()).collect();
                v.pos = at + text.len();
                v.buf.splice(at..at, text);
                v.insert = true;
                self.vi_rec = Some((count, vec![Key::Char('_')]));
            }
            '#' => {
                // A comment, each line of it, entered into the history.
                self.vi_change(v);
                let mut i = 0;
                while i <= v.buf.len() {
                    if i == 0 || v.buf[i - 1] == '\n' {
                        v.buf.insert(i, '#');
                    }
                    i += 1;
                }
                return Some(self.vi_accept(shell, v, prompt));
            }
            'u' => {
                let now = (v.buf.clone(), v.pos);
                (v.buf, v.pos) = std::mem::replace(&mut v.undo, now);
                v.pos = v.pos.min(v.buf.len().saturating_sub(1));
            }
            'U' => {
                if v.hidx == newest {
                    v.undo = (v.buf.clone(), v.pos);
                    v.buf = v.orig.clone();
                    v.pos = 0;
                }
            }
            'k' | '-' => match v.hidx.checked_sub(n) {
                Some(i) => self.vi_goto(v, i),
                None => bell(),
            },
            'j' | '+' => {
                if v.hidx + n > newest {
                    bell(); // past the edit line: back on it
                }
                if v.hidx != newest {
                    self.vi_goto(v, (v.hidx + n).min(newest));
                }
            }
            'G' => {
                // The oldest line, or the one numbered as `fc` numbers it.
                let i = match count {
                    None => 0,
                    Some(num) => num.wrapping_sub(self.hist_base),
                };
                if i < newest {
                    self.vi_goto(v, i);
                } else {
                    bell();
                }
            }
            '/' | '?' => {
                // The pattern is typed on the line, after the `/` or `?`.
                let mut pat = String::new();
                loop {
                    let shown: Vec<char> = std::iter::once(c).chain(pat.chars()).collect();
                    let color = std::mem::replace(&mut self.color, false); // not a command
                    self.refresh(shell, prompt, &shown, shown.len());
                    self.color = color;
                    match self.vi_next() {
                        Key::Enter => break,
                        Key::Char(ch) => pat.push(ch),
                        Key::Tab => pat.push('\t'),
                        k if k == Key::Backspace || self.is_cc(&k, VERASE, 0x7f) => {
                            pat.pop()?;
                        }
                        k if self.is_cc(&k, VINTR, 0x03) => return self.vi_key(shell, v, k, prompt),
                        Key::Esc | Key::Eof => return None,
                        _ => {}
                    }
                }
                // An empty pattern searches for the last one again.
                match (pat.is_empty(), self.vi_search.take()) {
                    (false, _) => self.vi_search = Some((pat, c == '/')),
                    (true, Some((last, _))) => self.vi_search = Some((last, c == '/')),
                    (true, None) => {
                        bell();
                        return None;
                    }
                }
                self.vi_search_again(v, false);
            }
            'n' | 'N' => self.vi_search_again(v, c == 'N'),
            '.' => {
                let Some((c0, keys)) = self.vi_dot.clone() else {
                    bell();
                    return None;
                };
                // A count here replaces the one the change had.
                let digits = count.or(c0).map(|k| k.to_string()).unwrap_or_default();
                for k in digits.chars().map(Key::Char).chain(keys).rev() {
                    self.keyq.push_front(k);
                }
            }
            '@' => {
                // Alias `_x`: its value is input, as if typed here.
                let Key::Char(l) = self.vi_next() else {
                    bell();
                    return None;
                };
                if let Some(value) = shell.aliases.get(&format!("_{}", l)) {
                    v.macros += 1;
                    if v.macros > 1000 {
                        bell(); // an alias that keeps calling itself
                        return None;
                    }
                    for &b in crate::bytes::encode(value).iter().rev() {
                        self.pending.push_front(b);
                    }
                }
            }
            'v' => {
                // Edit the line (or line number `count`) with vi, then run it.
                let text = match count {
                    None => v.buf.iter().collect(),
                    Some(num) => match num.checked_sub(self.hist_base).and_then(|i| self.history.get(i)) {
                        Some(line) => line.clone(),
                        None => {
                            bell();
                            return None;
                        }
                    },
                };
                self.refresh(shell, prompt, &v.buf, v.buf.len());
                self.end_line();
                return Some(Read::Edit(text));
            }
            '=' | '\\' | '*' => {
                let (s, e) = bigword(&v.buf, v.pos);
                let word: String = v.buf[s..e].iter().collect();
                let found = expansions(&word, &shell.var("HOME").unwrap_or_default());
                if found.is_empty() {
                    bell();
                    return None;
                }
                let text = match c {
                    '=' => {
                        let names: Vec<String> = found.iter().map(|(p, dir)| format!("{}{}", p, if *dir { "/" } else { "" })).collect();
                        let names: Vec<&str> = names.iter().map(String::as_str).collect();
                        self.list(prompt, &v.buf, &names);
                        return None;
                    }
                    '*' => found.iter().map(|(p, _)| requote(p)).collect::<Vec<_>>().join(" "),
                    // `\`: the one match, or as much as all of them share.
                    _ => match found.as_slice() {
                        [(p, dir)] => format!("{}{}", requote(p), if *dir { "/" } else { " " }),
                        _ if word.contains(['*', '?', '[']) => {
                            bell();
                            return None;
                        }
                        _ => {
                            let first: Vec<char> = found[0].0.chars().collect();
                            let n = found.iter().map(|(p, _)| first.iter().zip(p.chars()).take_while(|(a, b)| **a == *b).count()).min().unwrap_or(0);
                            requote(&first[..n].iter().collect::<String>())
                        }
                    },
                };
                self.vi_change(v);
                let text: Vec<char> = text.chars().collect();
                v.pos = s + text.len();
                v.buf.splice(s..e, text);
                v.insert = true;
            }
            _ => bell(),
        }
        None
    }

    /// `n` (`reverse`: `N`): the last `/` or `?` search again. History
    /// lines match as strings; a leading `^` anchors the pattern.
    fn vi_search_again(&mut self, v: &mut Vi, reverse: bool) {
        let Some((pat, older)) = self.vi_search.clone() else {
            bell();
            return;
        };
        let glob = match pat.strip_prefix('^') {
            Some(rest) => format!("{}*", rest),
            None => format!("*{}*", pat),
        };
        let hit = |i: &usize| crate::exec::glob_match(&glob, &self.history[*i]);
        let found = if older != reverse { (0..v.hidx).rev().find(hit) } else { (v.hidx + 1..self.history.len()).find(hit) };
        match found {
            Some(i) => self.vi_goto(v, i),
            None => bell(),
        }
    }
}

fn word_left(buf: &[char], mut i: usize) -> usize {
    while i > 0 && !buf[i - 1].is_alphanumeric() {
        i -= 1;
    }
    while i > 0 && buf[i - 1].is_alphanumeric() {
        i -= 1;
    }
    i
}

fn word_right(buf: &[char], mut i: usize) -> usize {
    while i < buf.len() && !buf[i].is_alphanumeric() {
        i += 1;
    }
    while i < buf.len() && buf[i].is_alphanumeric() {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::is_builtin;

    fn chars(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    #[test]
    fn builtin_names_match_is_builtin() {
        assert!(BUILTIN_NAMES.iter().all(|n| is_builtin(n)));
    }

    #[test]
    fn widths() {
        assert_eq!(str_width("abc"), 3);
        assert_eq!(str_width("日本語"), 6);
        assert_eq!(str_width("ｱ"), 1); // halfwidth katakana
        assert_eq!(str_width("Ａ"), 2); // fullwidth
        assert_eq!(str_width("e\u{301}"), 1); // combining accent
        assert_eq!(str_width("\x01"), 2); // ^A
        assert_eq!(visible("\x1b[1;32muser\x1b[0m$ \x1b]0;title\x07"), "user$ ");
    }

    #[test]
    fn wrapping() {
        // 10 columns: "$ " then 8 chars fills the row and waits to wrap.
        assert_eq!(advance((0, 0), "$ abcdefgh".chars(), 10), (0, 10));
        assert_eq!(shown((0, 10), 10), (1, 0));
        assert_eq!(advance((0, 0), "$ abcdefghi".chars(), 10), (1, 1));
        // A wide char that does not fit in the last column moves down whole.
        assert_eq!(advance((0, 0), "$ abcdefg日".chars(), 10), (1, 2));
        // Multi-line prompts and buffers.
        assert_eq!(advance((0, 0), "line1\n$ ab".chars(), 10), (1, 4));
        assert_eq!(advance((0, 0), visible("\x1b[31mred\x1b[0m\n> ").chars(), 10), (1, 2));
    }

    #[test]
    fn highlighting() {
        let found = |n: &str| n == "echo" || n == "ls";
        let src = "if ls; then nope 'a' \"$x\" $y # hi\nfi >out";
        let st = highlight(&chars(src), &found);
        let at = |sub: &str| st[src.find(sub).unwrap()];
        assert_eq!(at("if"), Style::Keyword);
        assert_eq!(at("ls"), Style::Command);
        assert_eq!(at("then"), Style::Keyword);
        assert_eq!(at("nope"), Style::Missing);
        assert_eq!(at("'a'"), Style::Str);
        assert_eq!(at("\"$x"), Style::Str);
        assert_eq!(at("$x"), Style::Var);
        assert_eq!(at("$y"), Style::Var);
        assert_eq!(at("# hi"), Style::Comment);
        assert_eq!(at("fi"), Style::Keyword);
        assert_eq!(at(">out"), Style::Op);
        assert_eq!(at("out"), Style::Plain);
        // Assignments keep command position; `for` names and `in` are not commands.
        let src = "A=1 echo x | for i in a; do ls; done";
        let st = highlight(&chars(src), &found);
        let at = |sub: &str| st[src.find(sub).unwrap()];
        assert_eq!((at("A=1"), at("echo"), at("x |")), (Style::Plain, Style::Command, Style::Plain));
        assert_eq!((at("|"), at("for"), at("i in"), at("in"), at("do")), (Style::Op, Style::Keyword, Style::Plain, Style::Keyword, Style::Keyword));
        // Unterminated quote while typing.
        let st = highlight(&chars("echo 'abc"), &found);
        assert_eq!(st[5..], [Style::Str; 4]);
        // Adjacent `} catch` / `} always` and `$'\c''` highlighting.
        let src = "{ ls; } catch e { echo $'\\c'' hi; } always { ls; }";
        let st = highlight(&chars(src), &found);
        let at = |sub: &str| st[src.find(sub).unwrap()];
        assert_eq!((at("catch"), at("e {"), at("always"), at("$'\\c''"), at("hi")), (Style::Keyword, Style::Plain, Style::Keyword, Style::Str, Style::Plain));
        // Recursive command/keyword highlighting inside `$(...)` (including inside double quotes).
        let src = "x=\"$(if ls; then nope 'hi'; fi)\"";
        let st = highlight(&chars(src), &found);
        let at = |sub: &str| st[src.find(sub).unwrap()];
        assert_eq!(
            (at("\"$("), at("$("), at("if"), at("ls"), at("nope"), at("'hi'"), at(")\"")),
            (Style::Str, Style::Var, Style::Keyword, Style::Command, Style::Missing, Style::Str, Style::Var)
        );
    }

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zrsh-editor-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn completion_candidates() {
        let mut shell = Shell::default();
        shell.aliases.insert("zzalias".into(), "ls".into());
        shell.globals.insert("ZZVAR_ONE".into(), "1".into());
        shell.globals.insert("ZZVAR_TWO".into(), "2".into());
        shell.run_script("arr=(1 2); map=([k]=v); zzfunc() { :; }", &[]);
        let mut paths = PathCache::default();
        paths.names.insert("zzexe".into());
        let texts = |(start, c): (usize, Vec<Cand>)| (start, c.into_iter().map(|c| c.text + c.end).collect::<Vec<_>>());
        let at_end = |shell: &mut Shell, s: &str| {
            let b = chars(s);
            texts(complete(shell, &paths, &b, b.len()))
        };
        assert_eq!(at_end(&mut shell, "zz"), (0, vec!["zzalias ".to_string(), "zzexe ".to_string(), "zzfunc ".to_string()]));
        assert_eq!(at_end(&mut shell, "echo a; zze"), (8, vec!["zzexe ".to_string()]));
        assert_eq!(at_end(&mut shell, "echo $ZZVAR_O"), (6, vec!["ZZVAR_ONE".to_string()]));
        assert_eq!(at_end(&mut shell, "echo \"${ZZVAR_T"), (8, vec!["ZZVAR_TWO}".to_string()]));
        // Files: quoted, `/` after directories, dotfiles only when asked.
        let d = tmpdir("complete");
        std::fs::create_dir(d.join("sub dir")).unwrap();
        std::fs::write(d.join("a&b"), "").unwrap();
        std::fs::write(d.join(".hidden"), "").unwrap();
        let ds = d.to_str().unwrap();
        assert_eq!(at_end(&mut shell, &format!("cat {}/s", ds)).1, vec![format!("{}/sub\\ dir/", ds)]);
        assert_eq!(at_end(&mut shell, &format!("cat {}/a", ds)).1, vec![format!("{}/a\\&b ", ds)]);
        assert_eq!(at_end(&mut shell, &format!("cat {}/", ds)).1.len(), 2);
        assert_eq!(at_end(&mut shell, &format!("cat {}/.h", ds)).1, vec![format!("{}/.hidden ", ds)]);
        // After a redirection, and in a quoted word being typed.
        assert_eq!(at_end(&mut shell, &format!("echo >{}/a", ds)).1, vec![format!("{}/a\\&b ", ds)]);
        assert_eq!(at_end(&mut shell, &format!("cat \"{}/sub", ds)).1, vec![format!("{}/sub\\ dir/", ds)]);
        // `cd` completes directories only; `VAR=path` and `--opt=path` complete after `=`.
        assert_eq!(at_end(&mut shell, &format!("cd {}/", ds)).1, vec![format!("{}/sub\\ dir/", ds)]);
        assert_eq!(at_end(&mut shell, &format!("OUT={}/s", ds)), (4, vec![format!("{}/sub\\ dir/", ds)]));
        assert_eq!(at_end(&mut shell, &format!("export OUT={}/s", ds)), (11, vec![format!("{}/sub\\ dir/", ds)]));
        assert_eq!(at_end(&mut shell, &format!("cmd --out={}/a", ds)), (10, vec![format!("{}/a\\&b ", ds)]));
        // Array/assoc methods, `${assoc.keys}`, glob qualifiers, and builtin options/signals.
        assert!(resolves(&shell, &paths, "arr.push(3)"));
        assert!(resolves(&shell, &paths, "map.has(k)"));
        assert!(!resolves(&shell, &paths, "arr.has(1)"));
        assert_eq!(at_end(&mut shell, "arr.p"), (4, vec!["pop() ".into(), "push(".into()]));
        assert_eq!(at_end(&mut shell, "map.h"), (4, vec!["has(".into()]));
        assert_eq!(at_end(&mut shell, "echo ${map.k"), (11, vec!["keys}".into()]));
        assert_eq!(at_end(&mut shell, "ls *.rs(br"), (8, vec!["broken".into()]));
        assert_eq!(at_end(&mut shell, "ls *.rs(rec"), (8, vec!["recursive".into()]));
        assert_eq!(at_end(&mut shell, "ls *.rs(file; rec"), (14, vec!["recursive".into()]));
        assert_eq!(at_end(&mut shell, "ls *.rs(symlink_t"), (8, vec!["symlink_target: ".into()]));
        assert_eq!(at_end(&mut shell, "ls *(file; sort -s"), (16, vec!["-size".into()]));
        assert_eq!(at_end(&mut shell, "set -o pipe"), (7, vec!["pipefail ".into()]));
        assert_eq!(at_end(&mut shell, "kill -s USR"), (8, vec!["USR1 ".into(), "USR2 ".into()]));
        assert_eq!(at_end(&mut shell, "trap ':' EX"), (9, vec!["EXIT ".into()]));
        assert_eq!(at_end(&mut shell, "builtin ul"), (8, vec!["ulimit ".into()]));
        assert_eq!(at_end(&mut shell, "type zzf"), (5, vec!["zzfunc ".into()]));
        assert_eq!(at_end(&mut shell, "command -v zze"), (11, vec!["zzexe ".into()]));
        assert_eq!(at_end(&mut shell, "export ZZVAR_O"), (7, vec!["ZZVAR_ONE ".into()]));
        assert_eq!(at_end(&mut shell, "unset -f zz"), (9, vec!["zzfunc ".into()]));
        assert_eq!(at_end(&mut shell, "unalias zza"), (8, vec!["zzalias ".into()]));
        // Recursive completion inside unclosed `$(...)` and `$((...` arithmetic.
        assert_eq!(at_end(&mut shell, "x=$(zze"), (4, vec!["zzexe ".into()]));
        assert_eq!(at_end(&mut shell, "echo \"$(ls *.rs(rec"), (16, vec!["recursive".into()]));
        assert_eq!(at_end(&mut shell, "x=$(echo $(zze"), (11, vec!["zzexe ".into()]));
        assert_eq!(at_end(&mut shell, "echo $((1 + ZZVAR_O"), (12, vec!["ZZVAR_ONE".into()]));
        assert_eq!(at_end(&mut shell, "zrsh --ver"), (5, vec!["--version ".into()]));
        assert_eq!(at_end(&mut shell, "ulimit -H"), (7, vec!["-H ".into()]));
        assert_eq!(at_end(&mut shell, "fc -"), (3, vec!["-e ".into(), "-l ".into(), "-n ".into(), "-r ".into(), "-s ".into()]));
        // Programmable completion (`complete`), alias forwarding, `return 1` file fallback, and `-D`.
        shell.run_script(
            "_git() {\n\
               case $# in\n\
                 2) reply=(checkout commit --author=) ;;\n\
                 3) [ \"$2\" = checkout ] && reply=(main dev) || return 1 ;;\n\
                 *) return 1 ;;\n\
               esac\n\
             }\n\
             alias g='git'\n\
             alias gco='git checkout'\n\
             complete git _git\n",
            &[],
        );
        assert_eq!(at_end(&mut shell, "git ch"), (4, vec!["checkout ".into()]));
        assert_eq!(at_end(&mut shell, "git --au"), (4, vec!["--author=".into()]));
        assert_eq!(at_end(&mut shell, "g co"), (2, vec!["commit ".into()]));
        assert_eq!(at_end(&mut shell, "gco m"), (4, vec!["main ".into()]));
        assert_eq!(at_end(&mut shell, &format!("git commit {}/a", ds)).1, vec![format!("{}/a\\&b ", ds)]);
        assert_eq!(at_end(&mut shell, "complete git zzf"), (13, vec!["zzfunc ".into()]));
        assert_eq!(at_end(&mut shell, "bindkey '^G' zzf"), (13, vec!["zzfunc ".into()]));
        let (_, c) = complete(&mut shell, &paths, &chars("zz"), 2);
        assert_eq!(common_prefix(&c), "zz");
        std::fs::create_dir(d.join("cdpath_proj")).unwrap();
        std::fs::write(d.join("path_helper.sh"), ":").unwrap();
        shell.globals.insert("CDPATH".into(), ds.into());
        shell.globals.insert("PATH".into(), ds.into());
        assert_eq!(
            texts(complete(&mut shell, &paths, &chars("cd cdpath_p"), 11)),
            (3, vec!["cdpath_proj/".to_string()])
        );
        assert_eq!(
            texts(complete(&mut shell, &paths, &chars(". path_help"), 11)),
            (2, vec!["path_helper.sh ".to_string()])
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn history_file_round_trip() {
        let d = tmpdir("history");
        let f = d.join("hist");
        let entries = ["echo one", "if true\nthen echo 'a\\b'\nfi", "echo \\n literal", "echo trailing\\"];
        for e in entries {
            append_history(&f, e);
        }
        assert_eq!(load_history(&f, 100), entries);
        // Over the limit: the newest are kept and the file is cut down.
        assert_eq!(load_history(&f, 2), entries[2..]);
        assert_eq!(std::fs::read_to_string(&f).unwrap().lines().count(), 2);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn spec_warnings() {
        let mut shell = Shell::default();
        shell.run_script("arr=(a b); deploy() { echo a; echo b; }; ok() { true; }", &[]);
        let w = |s: &str| warnings(&shell, s);
        assert_eq!(w("echo $x").len(), 1);
        assert_eq!(w("echo \"${x}\" y").len(), 1);
        assert!(w("echo x $y").is_empty());
        assert!(w("echo \"$(date)\"").is_empty());
        assert!(w("printf '%s\\n' \"$x\"").is_empty());
        assert_eq!(w("[ -n \"$arr\" ]").len(), 1);
        assert_eq!(w("[ -z \"$arr\" ]").len(), 1);
        assert_eq!(w("if test -n \"${arr}\"; then :; fi").len(), 1);
        assert_eq!(w("if test -z \"${arr}\"; then :; fi").len(), 1);
        assert!(w("[ -n \"$scalar\" ]").is_empty());
        assert_eq!(w("printf '%s\\n' $arr[1]").len(), 1);
        assert_eq!(w("printf '%s\\n' \"${arr[0]}\"").len(), 1);
        assert!(w("printf '%s\\n' '${arr[0]}' $'$arr[1]' \"$scalar[1]\"").is_empty());
        assert_eq!(w("[ $x = foo ]").len(), 1);
        assert_eq!(w("test ${x} = foo").len(), 1);
        assert!(w("[ \"$x\" = foo ] && [ $? -eq 0 ] && [ ${#arr} -gt 0 ]").is_empty());
        assert_eq!(w("if deploy; then :; fi").len(), 1);
        assert_eq!(w("if ! deploy && true; then :; elif deploy; then :; fi").len(), 2);
        assert!(w("if ok; then deploy; fi").is_empty());
        assert!(w("deploy").is_empty());
        assert!(w("if (").is_empty()); // parse errors: nothing to say
    }

    /// Type `keys` on a new vi-mode line: (line, cursor, what it returned).
    fn vi_run(ed: &mut Editor, shell: &mut Shell, keys: &str) -> (String, usize, Option<Read>) {
        ed.vi = true;
        ed.pending.extend(keys.bytes());
        let mut v = Vi::new(ed.history.len());
        loop {
            let key = match ed.keyq.pop_front() {
                Some(k) => k,
                None => ed.read_key(),
            };
            if key == Key::Eof {
                return (v.buf.iter().collect(), v.pos, None);
            }
            if let Some(r) = ed.vi_key(shell, &mut v, key, "") {
                return (v.buf.iter().collect(), v.pos, Some(r));
            }
        }
    }

    fn vi(keys: &str) -> (String, usize) {
        let (line, pos, _) = vi_run(&mut Editor::new(), &mut Shell::default(), keys);
        (line, pos)
    }

    fn vi_hist(keys: &str) -> String {
        let mut ed = Editor::new();
        ed.history = vec!["echo one".into(), "echo two".into()];
        vi_run(&mut ed, &mut Shell::default(), keys).0
    }

    #[test]
    fn vi_motions() {
        let at = |keys: &str| vi(keys).1;
        assert_eq!(vi("hello world\x1b"), ("hello world".into(), 10)); // ESC: onto the last character
        assert_eq!((at("hello world\x1b0w"), at("hello world\x1b0ee"), at("hello world\x1bb"), at("hello world\x1b0$")), (6, 10, 6, 10));
        assert_eq!((at("  ab\x1b^"), at("a b c\x1b02w"), at("abcdef\x1b3|"), at("abcdef\x1b0 l"), at("abc\x1b9h")), (2, 4, 2, 2, 0));
        // Words stop at punctuation; bigwords only at blanks.
        assert_eq!((at("foo.bar baz\x1b0w"), at("foo.bar baz\x1b0W"), at("foo.bar baz\x1b0E"), at("foo.bar baz\x1bB")), (3, 8, 6, 8));
        // f F t T, `;` repeats and `,` reverses; `t` again gets past its stop.
        assert_eq!((at("a.b.c.d\x1b0f."), at("a.b.c.d\x1b0f.;"), at("a.b.c.d\x1b0f.;,"), at("a.b.c.d\x1b02f.")), (1, 3, 1, 3));
        assert_eq!((at("a.b.c.d\x1b0t."), at("a.b.c.d\x1b0t.;"), at("a.b.c.d\x1bF."), at("a.b.c.d\x1bT.")), (0, 2, 5, 6));
        assert_eq!(at("abc\x1b0fz"), 0); // not found: no move
    }

    #[test]
    fn vi_changes() {
        assert_eq!(vi("foo bar baz\x1b0dw").0, "bar baz");
        assert_eq!((vi("a b c d\x1b0d2w").0, vi("a b c d\x1b02dw").0, vi("a b c d\x1b02d2w").0), ("c d".into(), "c d".into(), "".into()));
        assert_eq!((vi("a.b.c\x1b0df.").0, vi("a.b.c\x1bdb").0, vi("abc\x1bd0").0), ("b.c".into(), "a.bc".into(), "c".into()));
        assert_eq!(vi("foo bar\x1b0cwxyz\x1b"), ("xyz bar".into(), 2)); // cw: to the end of the word
        assert_eq!((vi("foo\x1bccbar\x1b").0, vi("foo bar\x1b0wCx\x1b").0, vi("foo bar\x1b0wD"), vi("foo\x1bSx\x1b").0), ("bar".into(), "foo x".into(), ("foo ".into(), 3), "x".into()));
        assert_eq!((vi("abc\x1b0x"), vi("abc\x1bx"), vi("abc\x1bX"), vi("abc\x1b03x").0), (("bc".into(), 0), ("ab".into(), 1), ("ac".into(), 1), "".into()));
        assert_eq!((vi("abc\x1b0xp"), vi("abc\x1b0xP"), vi("ab\x1b0yl$2p")), (("bac".into(), 1), ("abc".into(), 0), ("abaa".into(), 3)));
        assert_eq!((vi("abc\x1b02rx"), vi("abc\x1b05rx"), vi("abc\x1b02~"), vi("aBc\x1b0~~~")), (("xxc".into(), 1), ("xxx".into(), 2), ("ABc".into(), 2), ("AbC".into(), 2)));
        assert_eq!((vi("bc\x1b0iA\x1b").0, vi("ac\x1b0ab\x1b").0, vi("b\x1bIa\x1bAc\x1b").0, vi("abcd\x1b0Rxy\x1b"), vi("ab\x1b0Rxyz\x1b").0), ("Abc".into(), "abc".into(), "abc".into(), ("xycd".into(), 1), "xyz".into()));
        // u undoes the last change (and the undo); U all changes to the line.
        assert_eq!((vi("abc\x1b0xxu").0, vi("abc\x1b0xxuu").0, vi("abc\x1b0xxU").0, vi("abc\x1bu").0), ("bc".into(), "c".into(), "".into(), "".into()));
        // `.` repeats the last change; a count replaces its count.
        assert_eq!((vi("a b c d\x1b0dw.").0, vi("a b c d\x1b0dw2.").0, vi("abcdef\x1b03x.").0, vi("foo foo\x1b0cwbar\x1bw.").0), ("c d".into(), "d".into(), "".into(), "bar bar".into()));
        // Invalid: nothing changes.
        assert_eq!((vi("abc\x1b0dh").0, vi("abc\x1b0dz").0, vi("\x1bx").0, vi("ab\x1b0P").0), ("abc".into(), "abc".into(), "".into(), "ab".into()));
    }

    #[test]
    fn vi_insert_mode_keys() {
        assert_eq!((vi("abc def\x17").0, vi("abc\x15x").0, vi("abc\x7f").0, vi("a\x16\x03b").0, vi("a\tb").0), ("abc ".into(), "x".into(), "ab".into(), "a\x03b".into(), "a\tb".into()));
        let (_, _, r) = vi_run(&mut Editor::new(), &mut Shell::default(), "\x04");
        assert_eq!(r, Some(Read::End));
        assert_eq!(vi("a\x04").0, "a"); // EOF after the start of the line: ignored
        let (_, _, r) = vi_run(&mut Editor::new(), &mut Shell::default(), "echo hi\x1b0iX\x1b\r");
        assert_eq!(r, Some(Read::Line("Xecho hi\n".into())));
        let (_, _, r) = vi_run(&mut Editor::new(), &mut Shell::default(), "echo hi\x1b#");
        assert_eq!(r, Some(Read::Line("#echo hi\n".into())));
        // Bracketed paste inserts embedded newlines and tabs without premature submit.
        let (_, _, r) = vi_run(
            &mut Editor::new(),
            &mut Shell::default(),
            "\x1b[200~echo a\r\necho b\tc\x1b[201~\r",
        );
        assert_eq!(r, Some(Read::Line("echo a\necho b\tc\n".into())));
    }

    #[test]
    fn vi_history() {
        assert_eq!((vi_hist("\x1bk"), vi_hist("\x1bkk"), vi_hist("\x1bkkk"), vi_hist("\x1bkkj"), vi_hist("draft\x1bkj")), ("echo two".into(), "echo one".into(), "echo one".into(), "echo two".into(), "draft".into()));
        // Changing an older line makes it the edit line; the history keeps it.
        assert_eq!((vi_hist("\x1bkxkj"), vi_hist("\x1bkxj"), vi_hist("\x1bkxU")), ("cho two".into(), "cho two".into(), "echo two".into()));
        assert_eq!((vi_hist("\x1bG"), vi_hist("\x1b2G"), vi_hist("\x1b5G")), ("echo one".into(), "echo two".into(), "".into()));
        assert_eq!((vi_hist("\x1b/one\r"), vi_hist("\x1b/echo\r"), vi_hist("\x1b/echo\rn"), vi_hist("\x1b/echo\rnN")), ("echo one".into(), "echo two".into(), "echo one".into(), "echo two".into()));
        assert_eq!((vi_hist("\x1b/^two\r"), vi_hist("\x1b/^e*t\r"), vi_hist("\x1b/one\rj/\r")), ("".into(), "echo two".into(), "echo one".into()));
        assert_eq!((vi_hist("ls\x1b_"), vi_hist("ls\x1b1_"), vi_hist("ls\x1b3_")), ("ls two".into(), "ls echo".into(), "ls".into()));
        let mut ed = Editor::new();
        ed.history = vec!["echo one".into()];
        let (_, _, r) = vi_run(&mut ed, &mut Shell::default(), "\x1b1v");
        assert_eq!(r, Some(Read::Edit("echo one".into())));
    }

    #[test]
    fn vi_repeat_and_aliases_across_lines() {
        let mut ed = Editor::new();
        let mut shell = Shell::default();
        vi_run(&mut ed, &mut shell, "abc\x1b0x\r");
        assert_eq!(vi_run(&mut ed, &mut shell, "xyz\x1b0.").0, "yz");
        shell.aliases.insert("_q".into(), "0x".into());
        assert_eq!(vi_run(&mut ed, &mut shell, "abc\x1b@q").0, "bc");
        shell.aliases.insert("_r".into(), "@r".into());
        assert_eq!(vi_run(&mut ed, &mut shell, "abc\x1b@r").0, "abc"); // stops
    }

    #[test]
    fn vi_pathname_expansion() {
        let d = tmpdir("vi-glob");
        std::fs::create_dir(d.join("alpine")).unwrap();
        std::fs::write(d.join("alpha.txt"), "").unwrap();
        std::fs::write(d.join("beta"), "").unwrap();
        let ds = d.to_str().unwrap();
        let t = |keys: String| vi(&keys);
        assert_eq!(t(format!("ls {ds}/al\x1b\\")).0, format!("ls {ds}/alp"));
        assert_eq!(t(format!("ls {ds}/be\x1b\\")).0, format!("ls {ds}/beta "));
        assert_eq!(t(format!("ls {ds}/alpi\x1b\\x")).0, format!("ls {ds}/alpine/x")); // then insert mode
        assert_eq!(t(format!("ls {ds}/a\x1b*")).0, format!("ls {ds}/alpha.txt {ds}/alpine"));
        assert_eq!(t(format!("ls {ds}/a*e\x1b*")).0, format!("ls {ds}/alpine"));
        assert_eq!(t(format!("ls {ds}/a\x1b=")).0, format!("ls {ds}/a")); // only lists
        assert_eq!(t(format!("ls {ds}/zz\x1b\\")).0, format!("ls {ds}/zz"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn emacs_undo_word_transforms_and_visual_edit() {
        let mut shell = Shell::default();
        let run_emacs = |shell: &mut Shell, keys: &str| {
            let mut ed = Editor::new();
            ed.pending.extend(keys.bytes());
            ed.edit(shell, "")
        };
        // Ctrl-W deletes `world`, Ctrl-_ (`\x1f`) undoes back to `hello world`.
        assert_eq!(
            run_emacs(&mut shell, "hello world\x17\x1f\r"),
            Read::Line("hello world\n".into())
        );
        // Ctrl-U kills line, Ctrl-X Ctrl-U (`\x18\x15`) undoes it.
        assert_eq!(
            run_emacs(&mut shell, "keep me\x15\x18\x15\r"),
            Read::Line("keep me\n".into())
        );
        // Alt-U uppercases, Alt-L lowercases, Alt-C capitalizes, Alt-T transposes words.
        assert_eq!(
            run_emacs(&mut shell, "ab cd ef\x01\x1bu\x1bl\x1bc\x1bt\r"),
            Read::Line("AB Ef cd\n".into())
        );
        // Ctrl-X Ctrl-E (`\x18\x05`) returns Read::VisualEdit with the current buffer.
        assert_eq!(
            run_emacs(&mut shell, "echo draft\x18\x05"),
            Read::VisualEdit("echo draft".into())
        );
        // `bindkey` widget (`Alt-S` toggles `sudo `, undoable with `Ctrl-_`, and `^X^G` sets ACCEPT=1).
        shell.run_script(
            "_sudo() { BUFFER=\"sudo $BUFFER\"; }\n\
             _run_now() { BUFFER=\"echo $BUFFER:$CURSOR\"; ACCEPT=1; }\n\
             bindkey Alt-s _sudo\n\
             bindkey '^X^G' _run_now\n",
            &[],
        );
        assert_eq!(
            run_emacs(&mut shell, "ls -l\x1bs\r"),
            Read::Line("sudo ls -l\n".into())
        );
        assert_eq!(
            run_emacs(&mut shell, "ls -l\x1bs\x1f\r"),
            Read::Line("ls -l\n".into())
        );
        assert_eq!(
            run_emacs(&mut shell, "abc\x02\x18\x07"),
            Read::Line("echo abc:2\n".into())
        );
        // Up/Down prefix history search (`up-line-or-beginning-search`), multi-line cursor motion,
        // and `PUSH_INPUT=1` (`fancy-ctrl-z` buffer stash & pop on next `PS1`).
        let mut ed = Editor::new();
        ed.history = vec!["git diff".into(), "cargo test".into(), "git status".into()];
        shell.at_ps1 = true;
        ed.pending.extend("git \x1b[A\x1b[A\r".bytes());
        assert_eq!(ed.edit(&mut shell, ""), Read::Line("git diff\n".into()));
        // Multi-line buffer: Up moves to line 0, inserts X, Enter submits.
        ed.pending.extend("\x1b[200~ab\ncd\x1b[201~\x1b[AX\r".bytes());
        assert_eq!(ed.edit(&mut shell, ""), Read::Line("abX\ncd\n".into()));
        // `PUSH_INPUT=1`: stashes `cargo check`, runs `fg`, then restores `cargo check` on next PS1.
        shell.run_script(
            "_fcz() { if [ -z \"$BUFFER\" ]; then BUFFER=fg; ACCEPT=1; else PUSH_INPUT=1; CLEAR_SCREEN=1; fi; }\n\
             bindkey '^Z' _fcz\n",
            &[],
        );
        ed.pending.extend("cargo check\x1a\x1a".bytes());
        assert_eq!(ed.edit(&mut shell, ""), Read::Line("fg\n".into()));
        ed.pending.extend(" --release\r".bytes());
        assert_eq!(ed.edit(&mut shell, ""), Read::Line("cargo check --release\n".into()));
    }
}
