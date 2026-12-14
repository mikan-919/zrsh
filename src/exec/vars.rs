use super::*;

impl Shell {
    #[inline]
    pub(super) fn shell_pid(&self) -> u32 {
        let p = self.pid.get();
        if p != 0 {
            p
        } else {
            let id = std::process::id();
            self.pid.set(id);
            id
        }
    }

    #[inline]
    pub(super) fn ppid_str(&self) -> &str {
        self.ppid_cache.get_or_init(|| std::os::unix::process::parent_id().to_string()).as_str()
    }

    pub(super) fn startup_pwd(&self) -> &str {
        self.pwd_cache
            .get_or_init(|| {
                let env_pwd = raw_getenv_str("PWD").map(str::to_owned);
                let valid = env_pwd
                    .as_deref()
                    .filter(|p| p.starts_with('/') && !p.split('/').any(|c| c == "." || c == ".."));
                match valid {
                    Some(p) if same_dir(p, ".") => p.to_owned(),
                    _ => std::env::current_dir()
                        .map(|p| from_os(p.as_os_str()))
                        .ok()
                        .or(env_pwd)
                        .unwrap_or_default(),
                }
            })
            .as_str()
    }

    #[inline]
    fn default_global_str(&self, name: &str) -> Option<&str> {
        if self.env_imported || (!self.unset_vars.is_empty() && self.unset_vars.contains(name)) {
            return None;
        }
        match name {
            "IFS" => Some(" \t\n"),
            "OPTIND" => Some("1"),
            "_" => Some(""),
            "PPID" => Some(self.ppid_str()),
            "PWD" => Some(self.startup_pwd()),
            "PATH" => Some(raw_getenv_str("PATH").unwrap_or(DEFAULT_COMMAND_PATH)),
            "PS4" => Some(raw_getenv_str("PS4").unwrap_or("+ ")),
            _ => raw_getenv_str(name),
        }
    }

    #[inline]
    pub(super) fn is_exported(&self, name: &str) -> bool {
        if self.exported.contains(name) {
            return true;
        }
        if self.env_imported
            || name == "_"
            || (!self.unexported_vars.is_empty() && self.unexported_vars.contains(name))
            || (!self.unset_vars.is_empty() && self.unset_vars.contains(name))
        {
            return false;
        }
        name == "PWD" || raw_env_has(name)
    }

    #[inline]
    pub(super) fn mark_exported(&mut self, name: impl Into<String>) {
        let k = name.into();
        if !self.env_imported && !self.unexported_vars.is_empty() {
            self.unexported_vars.remove(&k);
        }
        self.exported.insert(k);
    }

    #[inline]
    pub(super) fn mark_unexported(&mut self, name: &str) {
        self.exported.remove(name);
        if !self.env_imported {
            self.unexported_vars.insert(name.to_string());
        }
    }

    #[inline]
    pub(super) fn remove_global_value(&mut self, name: &str) {
        self.globals.remove(name);
        if !self.env_imported {
            self.unset_vars.insert(name.to_string());
        }
    }

    pub(crate) fn ensure_env_imported(&mut self) {
        if self.env_imported {
            return;
        }
        let startup_pwd = self.startup_pwd().to_owned();
        let ppid = self.ppid_str().to_owned();
        self.env_imported = true;
        for (kb, vb) in raw_env_iter() {
            let k = decode(kb);
            if k != "_" && !self.unexported_vars.contains(&k) {
                self.exported.insert(k.clone());
            }
            if !self.unset_vars.contains(&k)
                && !self.globals.contains_key(&k)
                && !self.arrays.contains_key(&k)
                && !self.assocs.contains_key(&k)
                && !matches!(k.as_str(), "IFS" | "OPTIND" | "PPID" | "_" | "PWD")
            {
                self.globals.insert(k, decode(vb));
            }
        }
        let defaults: [(&str, String); 7] = [
            ("IFS", " \t\n".to_owned()),
            ("PATH", DEFAULT_COMMAND_PATH.to_owned()),
            ("PS4", "+ ".to_owned()),
            ("PPID", ppid),
            ("OPTIND", "1".to_owned()),
            ("_", String::new()),
            ("PWD", startup_pwd),
        ];
        for (name, val) in defaults {
            if !self.unset_vars.contains(name)
                && !self.globals.contains_key(name)
                && !self.arrays.contains_key(name)
                && !self.assocs.contains_key(name)
            {
                self.globals.insert(name.to_owned(), val);
            }
        }
        if !self.unexported_vars.contains("PWD") {
            self.exported.insert("PWD".to_owned());
        }
        self.unset_vars.clear();
        self.unexported_vars.clear();
    }

    pub(crate) fn global_scalar_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.globals.keys().cloned().collect();
        if !self.env_imported {
            for (kb, _) in raw_env_iter() {
                let k = decode(kb);
                if !self.unset_vars.contains(&k) && !self.arrays.contains_key(&k) && !self.assocs.contains_key(&k) {
                    names.push(k);
                }
            }
            for &def in &["IFS", "PATH", "PS4", "PPID", "OPTIND", "_", "PWD"] {
                if !self.unset_vars.contains(def) && !self.arrays.contains_key(def) && !self.assocs.contains_key(def) {
                    names.push(def.to_owned());
                }
            }
        }
        names
    }

    /// Innermost local frame index (`0..self.locals.len()`) that declared `name`.
    #[inline]
    pub(super) fn innermost_local_frame(&self, name: &str) -> Option<usize> {
        (0..self.locals.len()).rev().find(|&d| self.locals[d].contains_key(name))
    }

    pub(super) fn push_local_frame(&mut self) {
        self.locals.push(HashMap::default());
        self.local_arrays.push(HashMap::default());
        self.local_assocs.push(HashMap::default());
    }

    /// Zero-copy borrow of a scalar variable (`None` for unset, array/assoc, or computed `LINENO`).
    pub(super) fn var_str(&self, name: &str) -> Option<&str> {
        if !self.locals.is_empty() {
            if let Some(d) = self.innermost_local_frame(name) {
                if self.local_arrays[d].contains_key(name) || self.local_assocs[d].contains_key(name) {
                    return None;
                }
                return self.locals[d].get(name).and_then(|l| l.value.as_deref());
            }
        }
        if !self.arrays.is_empty() && self.arrays.contains_key(name) {
            return None;
        }
        if !self.assocs.is_empty() && self.assocs.contains_key(name) {
            return None;
        }
        self.globals.get(name).map(String::as_str).or_else(|| self.default_global_str(name))
    }


    pub fn var(&self, name: &str) -> Option<String> {
        if let Some(s) = self.var_str(name) {
            return Some(s.to_owned());
        }
        // `$LINENO`, `$EPOCHSECONDS`, and `$EPOCHREALTIME` are computed unless
        // the script assigned (or shadowed) them.
        if matches!(name, "LINENO" | "EPOCHSECONDS" | "EPOCHREALTIME") {
            let shadowed = (!self.locals.is_empty() && self.innermost_local_frame(name).is_some())
                || (!self.arrays.is_empty() && self.arrays.contains_key(name))
                || (!self.assocs.is_empty() && self.assocs.contains_key(name));
            if !shadowed {
                return match name {
                    "LINENO" => Some(self.lineno.to_string()),
                    "EPOCHSECONDS" => {
                        let d = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default();
                        Some(d.as_secs().to_string())
                    }
                    "EPOCHREALTIME" => {
                        let d = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default();
                        Some(format!("{}.{:06}", d.as_secs(), d.subsec_micros()))
                    }
                    _ => None,
                };
            }
        }
        None
    }


    /// Zero-allocation in-place scalar variable update when `name` already exists.
    pub(super) fn set_var_str(&mut self, name: &str, value: &str) {
        if self.readonly.contains(name) {
            self.pending_error = Some(format!("{}: is read only", name));
            return;
        }
        if self.opts.allexport && !self.is_exported(name) {
            self.mark_exported(name.to_string());
        }
        if !self.locals.is_empty() {
            if let Some(d) = self.innermost_local_frame(name) {
                self.local_arrays[d].remove(name);
                self.local_assocs[d].remove(name);
                if let Some(l) = self.locals[d].get_mut(name) {
                    match &mut l.value {
                        Some(slot) => {
                            slot.clear();
                            slot.push_str(value);
                        }
                        None => l.value = Some(value.to_string()),
                    }
                }
                return;
            }
        }
        if !self.env_imported && !self.unset_vars.is_empty() {
            self.unset_vars.remove(name);
        }
        if let Some(slot) = self.globals.get_mut(name) {
            slot.clear();
            slot.push_str(value);
            return;
        }
        if !self.arrays.is_empty() {
            self.arrays.remove(name);
        }
        if !self.assocs.is_empty() {
            self.assocs.remove(name);
        }
        self.globals.insert(name.to_string(), value.to_string());
    }


    /// Assign with dynamic scope: the innermost function frame that declared
    /// `name` with `local`, otherwise the global. Readonly names are left
    /// alone and reported through `pending_error`.
    pub fn set_var(&mut self, name: &str, value: impl Into<String>) {
        if self.readonly.contains(name) {
            self.pending_error = Some(format!("{}: is read only", name));
            return;
        }
        if self.opts.allexport && !self.is_exported(name) {
            self.mark_exported(name.to_string());
        }
        if !self.locals.is_empty() {
            if let Some(d) = self.innermost_local_frame(name) {
                self.local_arrays[d].remove(name);
                self.local_assocs[d].remove(name);
                if let Some(l) = self.locals[d].get_mut(name) {
                    l.value = Some(value.into());
                }
                return;
            }
        }
        if !self.env_imported && !self.unset_vars.is_empty() {
            self.unset_vars.remove(name);
        }
        if let Some(slot) = self.globals.get_mut(name) {
            *slot = value.into();
            return;
        }
        if !self.arrays.is_empty() {
            self.arrays.remove(name);
        }
        if !self.assocs.is_empty() {
            self.assocs.remove(name);
        }
        self.globals.insert(name.to_string(), value.into());
    }


    pub(super) fn set_underscore(&mut self, value: &str) {
        if !self.readonly.contains("_") {
            self.set_var_str("_", value);
        }
    }


    /// `local name`: a binding in the current function frame, starting from
    /// the visible value and attributes (as dash does; unset stays unset).
    /// Outside a function it is the global.
    pub(super) fn make_local(&mut self, name: &str) {
        if self.locals.last().is_none_or(|f| f.contains_key(name)) {
            return;
        }
        let local = Local {
            value: self.var(name),
            exported: self.is_exported(name),
            readonly: self.readonly.contains(name),
        };
        self.locals.last_mut().unwrap().insert(name.to_string(), local);
    }


    /// Leave a function frame: outer variables get their attributes back.
    pub(super) fn pop_locals(&mut self) {
        self.local_arrays.pop();
        self.local_assocs.pop();
        for (k, l) in self.locals.pop().unwrap_or_default() {
            if l.exported {
                self.mark_exported(k.clone());
            } else {
                self.mark_unexported(&k);
            }
            if l.readonly {
                self.readonly.insert(k);
            } else {
                self.readonly.remove(&k);
            }
        }
    }


    pub(super) fn make_local_array(&mut self, name: &str, assoc: bool) {
        self.make_local(name);
        if let Some(frame) = self.locals.last_mut() {
            if let Some(l) = frame.get_mut(name) {
                l.value = None;
            }
        }
        if assoc {
            if let Some(frame) = self.local_arrays.last_mut() {
                frame.remove(name);
            }
            if let Some(frame) = self.local_assocs.last_mut() {
                frame.entry(name.to_string()).or_default();
            }
        } else {
            if let Some(frame) = self.local_assocs.last_mut() {
                frame.remove(name);
            }
            if let Some(frame) = self.local_arrays.last_mut() {
                frame.entry(name.to_string()).or_default();
            }
        }
    }


    /// `name` is a zrsh array or associative array.
    pub(crate) fn is_array(&self, name: &str) -> bool {
        self.is_indexed_array(name) || self.is_assoc_array(name)
    }

    pub(crate) fn is_indexed_array(&self, name: &str) -> bool {
        if let Some(d) = self.innermost_local_frame(name) {
            return self.local_arrays[d].contains_key(name);
        }
        self.arrays.contains_key(name)
    }

    pub(crate) fn is_assoc_array(&self, name: &str) -> bool {
        if let Some(d) = self.innermost_local_frame(name) {
            return self.local_assocs[d].contains_key(name);
        }
        self.assocs.contains_key(name)
    }


    pub(super) fn array_values(&self, name: &str) -> Option<Vec<String>> {
        if let Some(d) = self.innermost_local_frame(name) {
            return self.local_arrays[d].get(name).cloned();
        }
        self.arrays.get(name).cloned()
    }


    pub(super) fn set_array(&mut self, name: &str, values: Vec<String>) {
        if self.readonly.contains(name) {
            self.pending_error = Some(format!("{}: is read only", name));
            return;
        }
        if let Some(d) = self.innermost_local_frame(name) {
            if let Some(l) = self.locals[d].get_mut(name) {
                l.value = None;
            }
            self.local_assocs[d].remove(name);
            self.local_arrays[d].insert(name.to_string(), values);
        } else {
            self.remove_global_value(name);
            self.assocs.remove(name);
            self.arrays.insert(name.to_string(), values);
        }
    }


    pub(super) fn assoc_entries(&self, name: &str) -> Option<Vec<(String, String)>> {
        if let Some(d) = self.innermost_local_frame(name) {
            return self.local_assocs[d].get(name).cloned();
        }
        self.assocs.get(name).cloned()
    }


    pub(super) fn set_assoc(&mut self, name: &str, entries: Vec<(String, String)>) {
        if self.readonly.contains(name) {
            self.pending_error = Some(format!("{}: is read only", name));
            return;
        }
        if let Some(d) = self.innermost_local_frame(name) {
            if let Some(l) = self.locals[d].get_mut(name) {
                l.value = None;
            }
            self.local_arrays[d].remove(name);
            self.local_assocs[d].insert(name.to_string(), entries);
        } else {
            self.remove_global_value(name);
            self.arrays.remove(name);
            self.assocs.insert(name.to_string(), entries);
        }
    }


    pub(super) fn assoc_set(&mut self, name: &str, key: &str, value: &str) {
        let mut entries = self.assoc_entries(name).unwrap_or_default();
        if let Some(pair) = entries.iter_mut().find(|(k, _)| k == key) {
            pair.1 = value.to_string();
        } else {
            entries.push((key.to_string(), value.to_string()));
        }
        self.set_assoc(name, entries);
    }

    // ---------- expansion ----------

}

pub(super) fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}
pub(super) fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

pub(super) fn array_literal_parts(raw: &str) -> Option<(String, bool, Vec<Word>)> {
    let body = raw.strip_suffix(')')?;
    let (lhs, inner) = body.split_once('(')?;
    if !lhs.ends_with('=') {
        return None;
    }
    let name = &lhs[..lhs.len() - 1];
    if !valid_name(name) {
        return None;
    }
    let mut items = Vec::new();
    for tok in crate::parser::token_stream(inner) {
        match tok {
            crate::parser::Tok::Word(w) => items.push(w),
            crate::parser::Tok::Nl => {}
            _ => return None,
        }
    }
    let assoc = items.first().is_some_and(|w| w.raw.starts_with('[') && w.raw.contains("]="));
    Some((name.to_string(), assoc, items))
}

pub(super) fn method_parts(raw: &str) -> Option<(String, String, Vec<Word>)> {
    let body = raw.strip_suffix(')')?;
    let (lhs, inner) = body.split_once('(')?;
    let (var, method) = lhs.split_once('.')?;
    if !valid_name(var) || !valid_name(method) {
        return None;
    }
    let mut args = Vec::new();
    for tok in crate::parser::token_stream(inner) {
        match tok {
            crate::parser::Tok::Word(w) => args.push(w),
            crate::parser::Tok::Nl => {}
            _ => return None,
        }
    }
    Some((var.to_string(), method.to_string(), args))
}

pub(super) fn valid_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if is_name_start(c) => {}
        _ => return false,
    }
    chars.all(is_name_char)
}

/// Quote a variable value for `set` / `export -p` / `readonly -p`. Control
/// characters are written as `$'\n'` (POSIX.1-2024, as zsh does), so each
/// variable stays on one line; other values as `single_quote`.
/// A word in `set -x` output: as it is when nothing in it is special.
pub(super) fn trace_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || "-_./:=+,%@".contains(c)) {
        s.to_string()
    } else {
        quote_value(s)
    }
}

pub(super) fn quote_value(s: &str) -> String {
    if !s.chars().any(|c| c.is_ascii_control()) {
        return single_quote(s);
    }
    let mut out = String::from("$'");
    for c in s.chars() {
        match c {
            '\\' | '\'' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_ascii_control() => out.push_str(&format!("\\{:03o}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// A MAILPATH entry: the path (where `\%` is a `%`) and the message after
/// the first other `%`.
pub(super) fn mail_entry(entry: &str) -> (String, Option<String>) {
    let mut path = String::new();
    let mut chars = entry.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' if chars.peek().is_some_and(|&(_, n)| n == '%') => {
                path.push('%');
                chars.next();
            }
            '%' => return (path, Some(entry[i + 1..].to_string())),
            _ => path.push(c),
        }
    }
    (path, None)
}

/// Quote a word the way dash does: `a'b` becomes `'a'"'"'b'`.
pub(super) fn single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    let mut rest = s;
    loop {
        let n = rest.find('\'').unwrap_or(rest.len());
        out.push('\'');
        out.push_str(&rest[..n]);
        out.push('\'');
        rest = &rest[n..];
        if rest.is_empty() {
            return out;
        }
        let n = rest.len() - rest.trim_start_matches('\'').len();
        out.push('"');
        out.push_str(&rest[..n]);
        out.push('"');
        rest = &rest[n..];
        if rest.is_empty() {
            return out;
        }
    }
}

pub(super) fn is_assignment_word(w: &Word) -> bool {
    w.raw.split_once('=').is_some_and(|(name, _)| valid_name(name))
}

/// Whether expanding the command may assign a variable: `${x=...}`,
/// `${x:=...}` or arithmetic (`$((x=1))`), in its words, redirection
/// targets or here-documents.
pub(super) fn assigns_when_expanded(stage: &Stmt) -> bool {
    let Stmt::Simple(cmd) = stage else {
        return false; // forked anyway
    };
    let targets = cmd.redirects.iter().filter_map(|r| match &r.target {
        RedirectTarget::Word(w) => Some(w.raw.as_str()),
        RedirectTarget::HereDoc { body, expand: true, .. } => Some(body.as_str()),
        RedirectTarget::HereDoc { .. } => None,
    });
    cmd.words.iter().map(|w| w.raw.as_str()).chain(targets).any(|raw| {
        let chars: Vec<char> = raw.chars().collect();
        raw.contains("$((")
            || (0..chars.len()).any(|i| {
                chars[i] == '$' && chars.get(i + 1) == Some(&'{') && {
                    let op = crate::parser::brace_operator(&chars, i + 2);
                    op.starts_with('=') || op == ":="
                }
            })
    })
}

pub(super) fn assignment_parts(w: &Word) -> Result<(String, String), String> {
    let (key, value) = w.raw.split_once('=').ok_or_else(|| format!("{}: not an assignment", w.raw))?;
    Ok((key.to_string(), value.to_string()))
}


/// Make single quotes literal (`\'`), leaving nested substitutions alone;
/// used for `${x:-word}` inside double quotes. A backslash there quotes only
/// `$ ` " \ }`, so `\z` stays `\z`. `~` is quoted too: no tilde expansion
/// inside double quotes.
pub(super) fn escape_single_quotes(word: &str) -> String {
    let chars: Vec<char> = word.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                if chars.get(i + 1).is_some_and(|c| !"$`\"\\}\n".contains(*c)) {
                    out.push('\\');
                }
                out.extend(&chars[i..(i + 2).min(chars.len())]);
                i += 2;
            }
            '$' if matches!(chars.get(i + 1), Some('(' | '{')) => {
                let end = crate::parser::subst_end(&chars, i, true).unwrap_or(chars.len());
                out.extend(&chars[i..end]);
                i = end;
            }
            '\'' | '~' => {
                out.push('\\');
                out.push(chars[i]);
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}
