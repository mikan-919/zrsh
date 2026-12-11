//! Line editor for an interactive shell reading from a terminal: emacs-style
//! editing, history, completion, highlighting and spec warnings. It only
//! reads input and looks at the shell's state; what runs is exactly what was
//! typed (spec §1, principles 3 and 4). Pipes keep the plain reader in
//! `Shell::read_line`.

use crate::ast::{SimpleCommand, Stmt};
use crate::exec::{is_builtin, Shell, BUILTIN_NAMES, INTERRUPTED};
use crate::parser::{is_reserved_word, subst_end, token_spans, Tok};
use std::collections::{HashSet, VecDeque};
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
    let _ = std::io::stderr().write_all(s.as_bytes());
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
    let mut roles = Vec::with_capacity(spans.len());
    for (tok, _, _) in spans {
        let mut role = Role::Arg;
        match tok {
            Tok::Op(op) => {
                in_next = false;
                match op.as_str() {
                    "<" | ">" | ">>" | "<&" | ">&" | "<>" | ">|" | "<<" => redirect = true,
                    "{" | "}" | "!" => {
                        role = Role::Keyword;
                        cmd = true;
                    }
                    _ => cmd = true,
                }
            }
            Tok::Nl => cmd = true,
            Tok::Word(w) => {
                let raw = w.raw.as_str();
                if redirect {
                    redirect = false;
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
            }
            Tok::IoNumber(_) | Tok::HereDoc(_) | Tok::Error(_) => {}
        }
        roles.push(role);
    }
    (roles, cmd)
}

/// End of the expansion starting at `i` (`$name`, `$1`, `${...}`, `$(...)`,
/// backquotes), at most `end`.
fn expansion_end(chars: &[char], i: usize, end: usize) -> usize {
    let next = chars.get(i + 1).copied();
    if chars[i] == '`' || matches!(next, Some('(' | '{')) {
        return subst_end(chars, i).unwrap_or(end).min(end);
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

/// Colour the quotes and expansions inside the word at `s..e`.
fn style_word(chars: &[char], s: usize, e: usize, styles: &mut [Style]) {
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
                            let end = expansion_end(chars, i, e);
                            styles[i..end].fill(Style::Var);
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
                    j += if chars[j] == '\\' { 2 } else { 1 };
                }
                let end = (j + 1).min(e);
                styles[i..end].fill(Style::Str);
                i = end;
            }
            '$' | '`' => {
                let end = expansion_end(chars, i, e);
                styles[i..end].fill(Style::Var);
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
            Tok::Error(_) => styles[s..e].fill(Style::Str),            // unterminated quote
            Tok::Word(w) => match role {
                Role::Keyword => styles[s..e].fill(Style::Keyword),
                Role::Command if !w.raw.contains(['$', '`']) => {
                    styles[s..e].fill(if found(&dequote(&w.raw)) { Style::Command } else { Style::Missing });
                }
                _ => style_word(chars, s, e, &mut styles),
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
    path: String,
    stamps: Vec<Option<SystemTime>>,
    names: HashSet<String>,
}

impl PathCache {
    fn refresh(&mut self, path: &str) {
        let dirs: Vec<&str> = path.split(':').map(|d| if d.is_empty() { "." } else { d }).collect();
        let stamps: Vec<_> = dirs.iter().map(|d| std::fs::metadata(d).and_then(|m| m.modified()).ok()).collect();
        if path == self.path && stamps == self.stamps {
            return;
        }
        self.names.clear();
        for d in dirs {
            for entry in std::fs::read_dir(d).into_iter().flatten().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !self.names.contains(&name) && is_executable(&entry.path()) {
                    self.names.insert(name);
                }
            }
        }
        self.path = path.to_string();
        self.stamps = stamps;
    }
}

fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// A command name resolves: builtin, function, alias, or executable.
fn resolves(shell: &Shell, paths: &PathCache, name: &str) -> bool {
    if name.contains('/') {
        return is_executable(Path::new(name));
    }
    is_builtin(name) || shell.functions.contains_key(name) || shell.aliases.contains_key(name) || paths.names.contains(name)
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

/// Completions for the word ending at `pos`: (where the replaced text
/// starts, candidates sorted by name).
pub(crate) fn complete(shell: &Shell, paths: &PathCache, buf: &[char], pos: usize) -> (usize, Vec<Cand>) {
    let src: String = buf[..pos].iter().collect();
    let spans = token_spans(&src);
    let (roles, cmd_after) = roles(&spans);
    let (start, raw, command) = match spans.last() {
        Some((Tok::Word(_) | Tok::Error(_), s, e)) if *e == pos => {
            (*s, buf[*s..pos].iter().collect::<String>(), roles[roles.len() - 1] != Role::Arg)
        }
        _ => (pos, String::new(), cmd_after),
    };
    // `$NA` / `${NA`: variable names.
    if let Some(d) = raw.rfind('$') {
        let after = &raw[d + 1..];
        let (brace, name) = match after.strip_prefix('{') {
            Some(n) => (true, n),
            None => (false, after),
        };
        if name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            let mut names: Vec<String> = shell.globals.keys().cloned().collect();
            names.extend(shell.locals.iter().flat_map(|f| f.keys().cloned()));
            names.extend(shell.arrays.keys().cloned());
            names.extend(shell.assocs.keys().cloned());
            names.retain(|n| n.starts_with(name));
            names.sort();
            names.dedup();
            let at = start + raw[..d].chars().count() + 1 + brace as usize;
            let end = if brace { "}" } else { "" };
            return (at, names.into_iter().map(|n| Cand { show: n.clone(), text: n, end }).collect());
        }
    }
    let word = dequote(&raw);
    if command && !word.contains('/') {
        let mut names: Vec<String> = BUILTIN_NAMES.iter().map(|s| s.to_string()).collect();
        names.extend(shell.functions.keys().cloned());
        names.extend(shell.aliases.keys().cloned());
        names.extend(paths.names.iter().cloned());
        names.retain(|n| n.starts_with(&word));
        names.sort();
        names.dedup();
        return (start, names.into_iter().map(|n| Cand { text: quote(&n), show: n, end: " " }).collect());
    }
    // File names, relative to the directory part of the word.
    let (dir, prefix) = match word.rfind('/') {
        Some(i) => (&word[..=i], &word[i + 1..]),
        None => ("", word.as_str()),
    };
    let home = shell.var("HOME").unwrap_or_default();
    let (shown_dir, real_dir) = match dir.strip_prefix("~/") {
        Some(rest) => (format!("~/{}", quote(rest)), format!("{}/{}", home, rest)),
        None => (quote(dir), if dir.is_empty() { ".".to_string() } else { dir.to_string() }),
    };
    let mut cands: Vec<Cand> = std::fs::read_dir(&real_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with(prefix) || (name.starts_with('.') && !prefix.starts_with('.')) {
                return None;
            }
            let is_dir = e.path().is_dir();
            let slash = if is_dir { "/" } else { "" };
            // A leading `#` / `~` needs its backslash only at the start of the word.
            let quoted = if shown_dir.is_empty() { quote(&name) } else { format!("{}{}", shown_dir, quote_inner(&name)) };
            Some(Cand { text: format!("{}{}", quoted, slash), end: if is_dir { "" } else { " " }, show: format!("{}{}", name, slash) })
        })
        .collect();
    cands.sort_by(|a, b| a.show.cmp(&b.show));
    (start, cands)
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

fn warn_simple(shell: &Shell, c: &SimpleCommand, cond: bool, out: &mut Vec<String>) {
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
    // Spec §6: an empty array makes `[ -n "$a" ]` into `[ -n ]`, which is true.
    if (name == "[" || name == "test") && args.first() == Some(&"-n") {
        if let Some(v) = args.get(1).and_then(|a| var_word(a)).filter(|v| shell.is_array(v)) {
            out.push(format!("[ -n \"${v}\" ] は配列 {v} が空でも真になります。[ \"${{#{v}}}\" -gt 0 ] を使ってください"));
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

#[derive(Debug, PartialEq)]
enum Key {
    Char(char),
    /// Control character (`\x01` for Ctrl-A, ...).
    Ctrl(u8),
    Alt(char),
    Enter,
    Tab,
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
    pending: VecDeque<u8>,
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
            pending: VecDeque::new(),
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

    /// Read one line with `prompt`, ending in a newline. `None` at end of
    /// input (Ctrl-D on an empty line) or on Ctrl-C (`INTERRUPTED` set).
    /// `shell` is mutable only for `set -b` job reports while reading.
    pub fn read_line(&mut self, shell: &mut Shell, prompt: &str) -> Option<String> {
        self.open_history(shell, true);
        self.paths.refresh(&shell.var("PATH").unwrap_or_default());
        self.color = shell.var("NO_COLOR").is_none_or(|v| v.is_empty());
        self.cols = term_cols();
        self.raw_on();
        // Output that did not end in a newline: mark it and start the prompt
        // on a fresh line (zsh's PROMPT_SP).
        out(&format!("\x1b[7m%\x1b[0m{}\r\x1b[K", " ".repeat(self.cols - 1)));
        let line = self.edit(shell, prompt);
        self.raw_off();
        line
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
    }

    fn raw_off(&self) {
        if let Some(t) = &self.cooked {
            unsafe { tcsetattr(0, TCSADRAIN, t) };
        }
    }

    fn next_byte(&mut self, timeout: i32) -> Input {
        if let Some(b) = self.pending.pop_front() {
            return Input::Byte(b);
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
            Some(0x7f | 0x08) => Key::AltBackspace,
            Some(c) if c.is_ascii_alphabetic() => Key::Alt(c.to_ascii_lowercase() as char),
            _ => Key::Other,
        }
    }

    fn refresh(&mut self, shell: &Shell, prompt: &str, buf: &[char], pos: usize) {
        let cols = self.cols;
        let p_end = advance((0, 0), visible(prompt).chars(), cols);
        let end = advance(p_end, buf.iter().copied(), cols);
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
        out(&s);
    }

    /// Move below the edited text (before printing under it).
    fn below(&mut self, prompt: &str, buf: &[char]) {
        let p_end = advance((0, 0), visible(prompt).chars(), self.cols);
        let end = shown(advance(p_end, buf.iter().copied(), self.cols), self.cols);
        let mut s = String::new();
        if end.0 > self.cursor_row {
            let _ = write!(s, "\x1b[{}B", end.0 - self.cursor_row);
        }
        s.push_str("\r\n");
        out(&s);
        self.cursor_row = 0;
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

    fn edit(&mut self, shell: &mut Shell, ps: &str) -> Option<String> {
        let mut buf: Vec<char> = Vec::new();
        let mut pos = 0;
        let mut hidx = self.history.len();
        let mut scratch: Vec<char> = Vec::new();
        let mut search: Option<Search> = None;
        let mut tabbed = false;
        self.cursor_row = 0;
        let mut prompt = ps.to_string();
        self.refresh(shell, &prompt, &buf, pos);
        loop {
            if INTERRUPTED.load(SeqCst) {
                return None;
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
            let was_tab = std::mem::replace(&mut tabbed, key == Key::Tab);
            match key {
                Key::Char(c) => {
                    buf.insert(pos, c);
                    pos += 1;
                }
                Key::Enter => {
                    pos = buf.len();
                    self.refresh(shell, &prompt, &buf, pos);
                    out("\r\n");
                    let mut line: String = buf.into_iter().collect();
                    line.push('\n');
                    return Some(line);
                }
                Key::Ctrl(0x03) => {
                    // Ctrl-C: the caller drops the line and sets `$?` to 130.
                    self.refresh(shell, &prompt, &buf, buf.len());
                    out("^C");
                    INTERRUPTED.store(true, SeqCst);
                    return None;
                }
                Key::Ctrl(0x04) if buf.is_empty() => {
                    out("\r\n");
                    return None;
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
                Key::Ctrl(0x05) | Key::End => pos = buf.len(),
                Key::Ctrl(0x02) | Key::Left => pos = pos.saturating_sub(1),
                Key::Ctrl(0x06) | Key::Right => pos = (pos + 1).min(buf.len()),
                Key::Alt('b') | Key::WordLeft => pos = word_left(&buf, pos),
                Key::Alt('f') | Key::WordRight => pos = word_right(&buf, pos),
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
                Key::Up | Key::Ctrl(0x10) => {
                    if hidx > 0 {
                        if hidx == self.history.len() {
                            scratch = buf.clone();
                        }
                        hidx -= 1;
                        buf = self.history[hidx].chars().collect();
                        pos = buf.len();
                    }
                }
                Key::Down | Key::Ctrl(0x0e) => {
                    if hidx < self.history.len() {
                        hidx += 1;
                        buf = if hidx == self.history.len() { scratch.clone() } else { self.history[hidx].chars().collect() };
                        pos = buf.len();
                    }
                }
                Key::Ctrl(0x12) => {
                    search = Some(Search { query: String::new(), at: self.history.len(), failed: false, saved: (buf.clone(), pos) });
                    prompt = "(reverse-i-search)`': ".to_string();
                }
                Key::Tab => {
                    let (start, cands) = complete(shell, &self.paths, &buf, pos);
                    let typed: String = buf[start..pos].iter().collect();
                    let insert = match cands.len() {
                        0 => None,
                        1 => Some(format!("{}{}", cands[0].text, cands[0].end)),
                        _ => Some(common_prefix(&cands)).filter(|p| p.chars().count() > typed.chars().count()),
                    };
                    match insert {
                        Some(text) => {
                            buf.splice(start..pos, text.chars());
                            pos = start + text.chars().count();
                        }
                        None if was_tab && cands.len() > 1 => {
                            let names: Vec<&str> = cands.iter().map(|c| c.show.as_str()).collect();
                            self.list(&prompt, &buf, &names);
                        }
                        None => out("\x07"),
                    }
                }
                _ => {}
            }
            self.refresh(shell, &prompt, &buf, pos);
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
        let mut paths = PathCache::default();
        paths.names.insert("zzexe".into());
        let texts = |(start, c): (usize, Vec<Cand>)| (start, c.into_iter().map(|c| c.text + c.end).collect::<Vec<_>>());
        let at_end = |s: &str| {
            let b = chars(s);
            texts(complete(&shell, &paths, &b, b.len()))
        };
        assert_eq!(at_end("zz"), (0, vec!["zzalias ".to_string(), "zzexe ".to_string()]));
        assert_eq!(at_end("echo a; zze"), (8, vec!["zzexe ".to_string()]));
        assert_eq!(at_end("echo $ZZVAR_O"), (6, vec!["ZZVAR_ONE".to_string()]));
        assert_eq!(at_end("echo \"${ZZVAR_T"), (8, vec!["ZZVAR_TWO}".to_string()]));
        // Files: quoted, `/` after directories, dotfiles only when asked.
        let d = tmpdir("complete");
        std::fs::create_dir(d.join("sub dir")).unwrap();
        std::fs::write(d.join("a&b"), "").unwrap();
        std::fs::write(d.join(".hidden"), "").unwrap();
        let ds = d.to_str().unwrap();
        assert_eq!(at_end(&format!("cat {}/s", ds)).1, vec![format!("{}/sub\\ dir/", ds)]);
        assert_eq!(at_end(&format!("cat {}/a", ds)).1, vec![format!("{}/a\\&b ", ds)]);
        assert_eq!(at_end(&format!("cat {}/", ds)).1.len(), 2);
        assert_eq!(at_end(&format!("cat {}/.h", ds)).1, vec![format!("{}/.hidden ", ds)]);
        // After a redirection, and in a quoted word being typed.
        assert_eq!(at_end(&format!("echo >{}/a", ds)).1, vec![format!("{}/a\\&b ", ds)]);
        assert_eq!(at_end(&format!("cat \"{}/sub", ds)).1, vec![format!("{}/sub\\ dir/", ds)]);
        let (_, c) = complete(&shell, &paths, &chars("zz"), 2);
        assert_eq!(common_prefix(&c), "zz");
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
        assert_eq!(w("if test -n \"${arr}\"; then :; fi").len(), 1);
        assert!(w("[ -n \"$scalar\" ]").is_empty());
        assert_eq!(w("if deploy; then :; fi").len(), 1);
        assert_eq!(w("if ! deploy && true; then :; elif deploy; then :; fi").len(), 2);
        assert!(w("if ok; then deploy; fi").is_empty());
        assert!(w("deploy").is_empty());
        assert!(w("if (").is_empty()); // parse errors: nothing to say
    }
}
