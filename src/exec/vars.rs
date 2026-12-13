use super::*;

impl Shell {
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
        self.globals.get(name).map(String::as_str)
    }


    pub fn var(&self, name: &str) -> Option<String> {
        if !self.locals.is_empty() {
            if let Some(d) = self.innermost_local_frame(name) {
                if self.local_arrays[d].contains_key(name) || self.local_assocs[d].contains_key(name) {
                    return None;
                }
                return self.locals[d].get(name).and_then(|l| l.value.clone());
            }
        }
        if (!self.arrays.is_empty() && self.arrays.contains_key(name))
            || (!self.assocs.is_empty() && self.assocs.contains_key(name))
        {
            return None;
        }
        // `$LINENO` is computed unless the script assigned it.
        self.globals.get(name).cloned().or_else(|| (name == "LINENO").then(|| self.lineno.to_string()))
    }


    /// Zero-allocation in-place scalar variable update when `name` already exists.
    pub(super) fn set_var_str(&mut self, name: &str, value: &str) {
        if self.readonly.contains(name) {
            self.pending_error = Some(format!("{}: is read only", name));
            return;
        }
        if self.opts.allexport && !self.exported.contains(name) {
            self.exported.insert(name.to_string());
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
        if self.opts.allexport && !self.exported.contains(name) {
            self.exported.insert(name.to_string());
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
        if self.locals.last().map_or(true, |f| f.contains_key(name)) {
            return;
        }
        let local = Local {
            value: self.var(name),
            exported: self.exported.contains(name),
            readonly: self.readonly.contains(name),
        };
        self.locals.last_mut().unwrap().insert(name.to_string(), local);
    }


    /// Leave a function frame: outer variables get their attributes back.
    pub(super) fn pop_locals(&mut self) {
        self.local_arrays.pop();
        self.local_assocs.pop();
        for (k, l) in self.locals.pop().unwrap_or_default() {
            for (set, on) in [(&mut self.exported, l.exported), (&mut self.readonly, l.readonly)] {
                if on {
                    set.insert(k.clone());
                } else {
                    set.remove(&k);
                }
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
            self.globals.remove(name);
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
            self.globals.remove(name);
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
