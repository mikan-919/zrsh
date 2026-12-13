use super::*;

#[derive(Clone)]
pub(super) enum Cond {
    Recursive,
    File,
    Dir,
    Link,
    Broken,
    Exec,
    Fifo,
    Socket,
    Empty,
    Readable,
    Writable,
    Owner(String),
    Group(String),
    SymlinkTarget(String),
    Compare { kind: CompareKind, op: Op, value: f64 },
}

#[derive(Clone, Copy)]
pub(super) enum CompareKind {
    Size,
    Age,
}

#[derive(Clone, Copy)]
pub(super) enum Op {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

#[derive(Clone)]
pub(super) enum Node {
    Atom(Cond),
    Not(Box<Node>),
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
}

pub(super) struct ModParser {
    pub(super) toks: Vec<String>,
    pub(super) pos: usize,
}

impl ModParser {
    pub(super) fn new(src: &str) -> Self {
        let mut toks = Vec::new();
        let mut word = String::new();
        let chars: Vec<char> = src.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c.is_whitespace() {
                if !word.is_empty() {
                    toks.push(std::mem::take(&mut word));
                }
                i += 1;
            } else if matches!(c, '\'' | '"') {
                let q = c;
                i += 1;
                while i < chars.len() && chars[i] != q {
                    if chars[i] == '\\' && q == '"' && i + 1 < chars.len() {
                        i += 1;
                    }
                    word.push(chars[i]);
                    i += 1;
                }
                if i < chars.len() {
                    i += 1;
                }
            } else if matches!(c, '<' | '>' | '!') && chars.get(i + 1) == Some(&'=') {
                if !word.is_empty() {
                    toks.push(std::mem::take(&mut word));
                }
                toks.push(format!("{}=", c));
                i += 2;
            } else if "!&|()><=".contains(c) {
                if !word.is_empty() {
                    toks.push(std::mem::take(&mut word));
                }
                toks.push(c.to_string());
                i += 1;
            } else {
                word.push(c);
                i += 1;
            }
        }
        if !word.is_empty() {
            toks.push(word);
        }
        ModParser { toks, pos: 0 }
    }

    pub(super) fn peek(&self) -> Option<&str> {
        self.toks.get(self.pos).map(String::as_str)
    }

    pub(super) fn take(&mut self) -> Option<String> {
        let t = self.toks.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    pub(super) fn parse_or(&mut self) -> Result<Node, String> {
        let mut left = self.parse_and()?;
        while self.peek() == Some("|") {
            self.pos += 1;
            let right = self.parse_and()?;
            left = Node::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    pub(super) fn parse_and(&mut self) -> Result<Node, String> {
        let mut left = self.parse_not()?;
        while self.peek() == Some("&") {
            self.pos += 1;
            let right = self.parse_not()?;
            left = Node::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    pub(super) fn parse_not(&mut self) -> Result<Node, String> {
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

    pub(super) fn parse_atom(&mut self) -> Result<Node, String> {
        let tok = self.take().ok_or_else(|| "missing glob condition".to_string())?;
        let cond = match tok.as_str() {
            "recursive" => Cond::Recursive,
            "file" => Cond::File,
            "dir" => Cond::Dir,
            "link" => Cond::Link,
            "broken" => Cond::Broken,
            "exec" => Cond::Exec,
            "fifo" => Cond::Fifo,
            "socket" => Cond::Socket,
            "empty" => Cond::Empty,
            "readable" => Cond::Readable,
            "writable" => Cond::Writable,
            "owner:" => Cond::Owner(self.take().ok_or("owner: needs a name")?),
            "group:" => Cond::Group(self.take().ok_or("group: needs a name")?),
            "symlink_target:" | "target:" => {
                Cond::SymlinkTarget(self.take().ok_or("symlink_target: needs a pattern")?)
            }
            s if s.starts_with("owner:") => Cond::Owner(s["owner:".len()..].to_string()),
            s if s.starts_with("group:") => Cond::Group(s["group:".len()..].to_string()),
            s if s.starts_with("symlink_target:") => {
                Cond::SymlinkTarget(s["symlink_target:".len()..].to_string())
            }
            s if s.starts_with("target:") => Cond::SymlinkTarget(s["target:".len()..].to_string()),
            "size" | "age" => {
                let kind = if tok == "size" { CompareKind::Size } else { CompareKind::Age };
                let op = match self.take().as_deref() {
                    Some("<") => Op::Lt,
                    Some("<=") => Op::Le,
                    Some(">") => Op::Gt,
                    Some(">=") => Op::Ge,
                    Some("=") => Op::Eq,
                    Some("!=") => Op::Ne,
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

pub(super) fn parse_compare_value(raw: &str, kind: CompareKind) -> Result<f64, String> {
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

pub(super) fn compare(op: Op, actual: f64, expected: f64) -> bool {
    match op {
        Op::Lt => actual < expected,
        Op::Le => actual <= expected,
        Op::Gt => actual > expected,
        Op::Ge => actual >= expected,
        Op::Eq => (actual - expected).abs() < f64::EPSILON,
        Op::Ne => (actual - expected).abs() >= f64::EPSILON,
    }
}

pub(super) fn uid_of(name: &str) -> Option<u32> {
    if let Ok(uid) = name.parse::<u32>() {
        return Some(uid);
    }
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        if fields.next() == Some(name) {
            let _ = fields.next()?; // password placeholder ('x')
            fields.next()?.parse().ok()
        } else {
            None
        }
    })
}

pub(super) fn gid_of(name: &str) -> Option<u32> {
    if let Ok(gid) = name.parse::<u32>() {
        return Some(gid);
    }
    let group = std::fs::read_to_string("/etc/group").ok()?;
    group.lines().find_map(|line| {
        let mut fields = line.split(':');
        if fields.next() == Some(name) {
            let _ = fields.next()?; // password placeholder ('x')
            fields.next()?.parse().ok()
        } else {
            None
        }
    })
}

pub(super) fn file_access(path: &str, mode: i32) -> bool {
    let mut bytes = Vec::with_capacity(path.len() + 1);
    encode_into(path, &mut bytes);
    if bytes.contains(&0) {
        return false;
    }
    bytes.push(0);
    unsafe { access(bytes.as_ptr(), mode) == 0 }
}

pub(super) fn has_recursive_atom(node: &Node) -> bool {
    match node {
        Node::Atom(Cond::Recursive) => true,
        Node::Atom(_) => false,
        Node::Not(inner) => has_recursive_atom(inner),
        Node::And(a, b) | Node::Or(a, b) => has_recursive_atom(a) || has_recursive_atom(b),
    }
}

pub(super) fn extract_recursive(node: &Node) -> Result<bool, String> {
    match node {
        Node::Atom(Cond::Recursive) => Ok(true),
        Node::Atom(_) => Ok(false),
        Node::And(a, b) => Ok(extract_recursive(a)? || extract_recursive(b)?),
        Node::Not(inner) => {
            if has_recursive_atom(inner) {
                Err("recursive cannot be negated".into())
            } else {
                Ok(false)
            }
        }
        Node::Or(a, b) => {
            if has_recursive_atom(a) || has_recursive_atom(b) {
                Err("recursive cannot be used with '|'".into())
            } else {
                Ok(false)
            }
        }
    }
}

pub(super) fn eval_node(node: &Node, path: &str) -> bool {
    match node {
        Node::Not(inner) => !eval_node(inner, path),
        Node::And(a, b) => eval_node(a, path) && eval_node(b, path),
        Node::Or(a, b) => eval_node(a, path) || eval_node(b, path),
        Node::Atom(Cond::Recursive) => true,
        Node::Atom(cond) => {
            let Ok(meta) = std::fs::symlink_metadata(&*os(path)) else { return false };
            let ft = meta.file_type();
            match cond {
                Cond::Recursive => true,
                Cond::File => ft.is_file() && !ft.is_symlink(),
                Cond::Dir => ft.is_dir() && !ft.is_symlink(),
                Cond::Link => ft.is_symlink(),
                Cond::Broken => ft.is_symlink() && std::fs::metadata(&*os(path)).is_err(),
                Cond::Exec => ft.is_file() && meta.permissions().mode() & 0o111 != 0 && file_access(path, 1),
                Cond::Fifo => ft.is_fifo(),
                Cond::Socket => ft.is_socket(),
                Cond::Empty => {
                    if ft.is_dir() {
                        std::fs::read_dir(&*os(path)).map(|mut d| d.next().is_none()).unwrap_or(false)
                    } else {
                        meta.len() == 0
                    }
                }
                Cond::Readable => file_access(path, 4),
                Cond::Writable => file_access(path, 2),
                Cond::Owner(name) => uid_of(name).is_some_and(|uid| uid == meta.uid()),
                Cond::Group(name) => gid_of(name).is_some_and(|gid| gid == meta.gid()),
                Cond::SymlinkTarget(pat) => {
                    ft.is_symlink()
                        && std::fs::read_link(&*os(path))
                            .ok()
                            .is_some_and(|t| glob_match(pat, &from_os(t.as_os_str())))
                }
                Cond::Compare { kind, op, value } => {
                    let actual = match kind {
                        CompareKind::Size => meta.len() as f64,
                        CompareKind::Age => {
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs_f64())
                                .unwrap_or(0.0);
                            let mtime = meta.mtime() as f64 + (meta.mtime_nsec() as f64) * 1e-9;
                            (now - mtime).max(0.0)
                        }
                    };
                    compare(*op, actual, *value)
                }
            }
        }
    }
}

pub(super) fn glob_candidates(pattern: &str, dotfiles: bool) -> Vec<String> {
    let absolute = pattern.starts_with('/');
    let mut paths = vec![if absolute { "/".to_string() } else { String::new() }];
    let components: Vec<&str> = pattern.split('/').filter(|c| !c.is_empty()).collect();
    for (idx, comp) in components.iter().enumerate() {
        let last = idx + 1 == components.len();
        let mut next = Vec::new();
        for base in &paths {
            if !contains_glob(comp) {
                let name = unescape_glob(comp);
                if name == "." || name == ".." {
                    continue;
                }
                let path = format!("{}{}", base, name);
                let exists = if last {
                    std::fs::symlink_metadata(&*os(&path)).is_ok()
                } else {
                    std::path::Path::new(&*os(&path)).is_dir()
                };
                if exists {
                    next.push(path);
                }
                continue;
            }
            let dir = if base.is_empty() { "." } else { base.as_str() };
            let Ok(entries) = std::fs::read_dir(&*os(dir)) else { continue };
            let mut names: Vec<String> = entries
                .flatten()
                .map(|e| from_os(&e.file_name()))
                .filter(|n| n != "." && n != "..")
                .filter(|n| !n.starts_with('.') || dotfiles || comp.starts_with('.') || comp.starts_with("\\."))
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
        paths = next
            .into_iter()
            .map(|p| if idx + 1 < components.len() { format!("{}/", p) } else { p })
            .collect();
        if paths.is_empty() {
            return Vec::new();
        }
    }
    if pattern.ends_with('/') {
        paths = paths.into_iter().map(|p| format!("{}/", p)).collect();
    }
    paths.sort();
    paths
}

pub(super) fn glob_candidates_recursive(pattern: &str, dotfiles: bool) -> Vec<String> {
    let absolute = pattern.starts_with('/');
    let trailing_slash = pattern.ends_with('/');
    let components: Vec<&str> = pattern.split('/').filter(|c| !c.is_empty()).collect();
    let Some((&leaf, prefix_comps)) = components.split_last() else {
        return Vec::new();
    };
    let bases = if prefix_comps.is_empty() {
        vec![if absolute { "/".to_string() } else { String::new() }]
    } else {
        let prefix_pat = format!("{}{}/", if absolute { "/" } else { "" }, prefix_comps.join("/"));
        glob_candidates(&prefix_pat, dotfiles)
            .into_iter()
            .filter(|p| std::path::Path::new(&*os(p)).is_dir())
            .collect()
    };
    let mut out = Vec::new();
    for root in bases {
        let mut stack = vec![root];
        while let Some(cur_base) = stack.pop() {
            let dir = if cur_base.is_empty() { "." } else { cur_base.as_str() };
            let Ok(entries) = std::fs::read_dir(&*os(dir)) else { continue };
            let mut items: Vec<(String, Option<std::fs::FileType>)> = entries
                .flatten()
                .map(|e| (from_os(&e.file_name()), e.file_type().ok()))
                .filter(|(n, _)| n != "." && n != "..")
                .collect();
            items.sort_by(|a, b| a.0.cmp(&b.0));
            let mut subdirs = Vec::new();
            for (name, ft) in items {
                let is_dot = name.starts_with('.');
                let full = format!("{}{}", cur_base, name);
                let allow_match = !is_dot || dotfiles || leaf.starts_with('.') || leaf.starts_with("\\.");
                let matched = if contains_glob(leaf) {
                    allow_match && glob_match(leaf, &name)
                } else {
                    allow_match && name == unescape_glob(leaf)
                };
                if matched {
                    if trailing_slash {
                        if std::path::Path::new(&*os(&full)).is_dir() {
                            out.push(format!("{}/", full));
                        }
                    } else {
                        out.push(full.clone());
                    }
                }
                if ft.is_some_and(|t| t.is_dir()) && (!is_dot || dotfiles) {
                    subdirs.push(format!("{}/", full));
                }
            }
            for sub in subdirs.into_iter().rev() {
                stack.push(sub);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

pub(super) fn glob_modifier_parts(raw: &str, quoted: QuoteKind) -> Option<(&str, &str)> {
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

pub(super) fn glob_modified(pattern: &str, mods: &str) -> Result<Vec<String>, String> {
    let segments: Vec<&str> = mods.split(';').collect();
    let is_op_word = |w: &str| matches!(w, "dotfiles" | "sort" | "take" | "nomatch" | "nomatch:") || w.starts_with("nomatch:");
    let (cond_src, op_srcs): (&str, &[&str]) = if segments.first().is_some_and(|s| {
        s.trim().split_whitespace().next().is_some_and(is_op_word)
    }) {
        ("", &segments)
    } else if segments.is_empty() || segments[0].trim().is_empty() {
        ("", &segments[1..])
    } else {
        (segments[0], &segments[1..])
    };

    let mut dotfiles = false;
    let mut recursive = false;
    let mut nomatch_empty = false;
    let mut sorts: Vec<(char, bool)> = Vec::new(); // ('a'|'s'|'n', descending)
    let mut takes: Vec<(usize, usize)> = Vec::new();
    for op in op_srcs {
        let mut words = op.split_whitespace();
        match words.next() {
            Some("dotfiles") => dotfiles = true,
            Some("recursive") => recursive = true,
            Some("nomatch:") if words.next() == Some("empty") => nomatch_empty = true,
            Some("nomatch:empty") => nomatch_empty = true,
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

    let parsed_node = if !cond_src.trim().is_empty() {
        let mut parser = ModParser::new(cond_src);
        let node = parser.parse_or()?;
        if parser.pos != parser.toks.len() {
            return Err(format!("unexpected token '{}' in glob condition", parser.toks[parser.pos]));
        }
        recursive |= extract_recursive(&node)?;
        Some(node)
    } else {
        None
    };

    let mut paths = if recursive {
        glob_candidates_recursive(pattern, dotfiles)
    } else {
        glob_candidates(pattern, dotfiles)
    };
    if let Some(node) = &parsed_node {
        paths.retain(|p| eval_node(node, p));
    }
    for (key, desc) in sorts {
        paths.sort_by(|a, b| {
            let ord = match key {
                'n' => a.cmp(b),
                's' => {
                    let sa = std::fs::symlink_metadata(&*os(a)).map(|m| m.len()).unwrap_or(0);
                    let sb = std::fs::symlink_metadata(&*os(b)).map(|m| m.len()).unwrap_or(0);
                    sa.cmp(&sb)
                }
                _ => {
                    // sort age: newest first; -age: oldest first.
                    let ma = std::fs::symlink_metadata(&*os(a)).map(|m| (m.mtime(), m.mtime_nsec())).ok();
                    let mb = std::fs::symlink_metadata(&*os(b)).map(|m| (m.mtime(), m.mtime_nsec())).ok();
                    mb.cmp(&ma)
                }
            };
            let ord = if desc { ord.reverse() } else { ord };
            ord.then_with(|| a.cmp(b))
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
pub(super) fn contains_glob(s: &str) -> bool {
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
pub(super) fn pattern_special(c: char) -> bool {
    matches!(c, '*' | '?' | '[' | ']' | '\\' | '-' | '!' | '^' | ':')
}

pub(super) fn unescape_glob(s: &str) -> String {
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
pub(super) fn bracket(p: &[char], c: char) -> Option<(bool, usize)> {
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
