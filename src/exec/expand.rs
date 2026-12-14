use super::*;

#[derive(Clone)]
pub(super) enum Expansion {
    Scalar(String),
    Multi(Vec<String>),
    /// `$@` (star = false) or `$*` (star = true): POSIX positional rules,
    /// unlike zrsh arrays.
    Positional { values: Vec<String>, star: bool },
    /// Already-expanded word parts (the word of `${x:-word}` outside quotes).
    Pieces(Vec<Piece>),
}

#[derive(Clone)]
pub(super) struct Piece {
    pub(super) text: String,
    pub(super) split: bool,
    pub(super) glob: bool,
    pub(super) array: Option<Vec<String>>,
    /// `$@`-style elements and whether they were inside double quotes.
    pub(super) positional: Option<(Vec<String>, bool)>,
}

impl Piece {
    pub(super) fn literal(text: String) -> Self {
        Piece { text, split: false, glob: true, array: None, positional: None }
    }
    pub(super) fn quoted(text: String) -> Self {
        Piece { text, split: false, glob: false, array: None, positional: None }
    }
    pub(super) fn expansion(text: String) -> Self {
        Piece { text, split: true, glob: true, array: None, positional: None }
    }
    pub(super) fn array(values: Vec<String>) -> Self {
        Piece { text: String::new(), split: false, glob: false, array: Some(values), positional: None }
    }
}

#[derive(Clone)]
pub(super) struct Field {
    pub(super) text: String,
    pub(super) glob: bool,
    /// `text` as a glob pattern: characters that were quoted are escaped.
    pub(super) pattern: String,
}

impl Field {
    pub(super) fn literal(text: String) -> Self {
        Field { pattern: String::new(), text, glob: false }
    }
}

pub(super) fn split_fields(pieces: &[Piece], ifs: &str) -> Vec<Field> {
    let mut s = Splitter {
        ifs,
        fields: Vec::new(),
        cur: String::new(),
        pattern: String::new(),
        glob: false,
        have: false,
        after_nws: true,
        after_ws: false,
    };
    for p in pieces {
        if let Some(values) = &p.array {
            s.end_field();
            // Array elements are fields on their own, even when empty.
            for v in values {
                s.fields.push(Field::literal(v.clone()));
            }
            continue;
        }
        if let Some((values, quoted)) = &p.positional {
            // `$@` / `$*`: element boundaries are field boundaries; the first
            // element joins what came before and the last what comes after.
            for (k, v) in values.iter().enumerate() {
                if k > 0 {
                    if *quoted {
                        s.have = true;
                    }
                    s.end_field();
                    s.after_nws = false;
                    s.after_ws = true;
                }
                if *quoted {
                    v.chars().for_each(|c| s.push_char(c, false));
                    s.have = true;
                } else {
                    s.split_text(v, true);
                }
            }
            continue;
        }
        if !p.split {
            p.text.chars().for_each(|c| s.push_char(c, p.glob));
            s.have = true;
            continue;
        }
        s.split_text(&p.text, p.glob);
    }
    if s.have || !s.cur.is_empty() {
        s.fields.push(Field { text: s.cur, glob: s.glob, pattern: s.pattern });
    }
    s.fields
}

/// IFS field splitting state. After a non-whitespace IFS delimiter (or at
/// the start) another one produces an empty field (`a::b` -> a, "", b); a
/// whitespace run next to it is part of the same delimiter.
pub(super) struct Splitter<'a> {
    pub(super) ifs: &'a str,
    pub(super) fields: Vec<Field>,
    pub(super) cur: String,
    pub(super) pattern: String,
    pub(super) glob: bool,
    pub(super) have: bool,
    pub(super) after_nws: bool,
    pub(super) after_ws: bool,
}

impl Splitter<'_> {
    pub(super) fn push_char(&mut self, c: char, glob: bool) {
        self.cur.push(c);
        if !glob && pattern_special(c) {
            self.pattern.push('\\');
        }
        self.pattern.push(c);
        self.glob |= glob;
    }

    pub(super) fn end_field(&mut self) {
        if self.have {
            let text = std::mem::take(&mut self.cur);
            let pattern = std::mem::take(&mut self.pattern);
            self.fields.push(Field { text, glob: self.glob, pattern });
            self.have = false;
            self.glob = false;
        }
    }

    pub(super) fn split_text(&mut self, text: &str, glob: bool) {
        for c in text.chars() {
            if !self.ifs.contains(c) {
                self.push_char(c, glob);
                self.have = true;
                self.after_nws = false;
                self.after_ws = false;
                continue;
            }
            let ws = matches!(c, ' ' | '\t' | '\n');
            if self.have {
                self.end_field();
                self.after_nws = !ws;
                self.after_ws = ws;
            } else if !ws {
                if self.after_nws && !self.after_ws {
                    self.fields.push(Field::literal(String::new()));
                }
                self.after_nws = true;
                self.after_ws = false;
            }
        }
    }
}


impl Shell {
    pub(super) fn expand_word(&mut self, word: &Word, io: &Io) -> Result<Vec<String>, String> {
        self.expand_text(&word.raw, word.quoted, false, io)
    }

    /// Push expanded fields of `word` directly into `out`, avoiding temporary
    /// per-word `Vec<String>` allocations on common plain, `$var`, and `$((...))` words.
    pub(super) fn expand_word_into(&mut self, word: &Word, out: &mut Vec<String>, io: &Io) -> Result<(), String> {
        let raw = word.raw.as_str();
        let quoted = word.quoted;
        if quoted == QuoteKind::Unquoted
            && !raw.contains(['$', '`', '\'', '"', '\\', '~', '*', '?', '[', '('])
        {
            self.profile.expansions += 1;
            out.push(raw.to_string());
            return Ok(());
        }
        if quoted == QuoteKind::Unquoted {
            if let Some(expr) = raw.strip_prefix("$((").and_then(|r| r.strip_suffix("))")) {
                if !expr.contains(['$', '`', '\'', '"', '\\', '(', ')']) {
                    self.profile.expansions += 1;
                    let n = eval_arith(expr, self)?;
                    let mut buf = [0u8; 24];
                    out.push(fmt_i64(n, &mut buf).to_string());
                    return Ok(());
                }
            }
        }
        let (inner, dq) = match quoted {
            QuoteKind::Double => (raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')).unwrap_or(""), true),
            QuoteKind::Unquoted => (raw, false),
            _ => ("", false),
        };
        if let Some(name) = inner.strip_prefix('$').filter(|n| !matches!(*n, "LINENO" | "EPOCHSECONDS" | "EPOCHREALTIME") && valid_name(n)) {
            if !self.is_array(name) {
                if let Some(v) = self.var_str(name) {
                    if dq {
                        out.push(v.to_string());
                        self.profile.expansions += 1;
                        return Ok(());
                    }
                    if v.is_empty() {
                        self.profile.expansions += 1;
                        return Ok(());
                    }
                    if !v.contains([' ', '\t', '\n', '*', '?', '[']) && self.ifs_is_default() {
                        out.push(v.to_string());
                        self.profile.expansions += 1;
                        return Ok(());
                    }
                } else if !self.opts.nounset {
                    self.profile.expansions += 1;
                    if dq {
                        out.push(String::new());
                    }
                    return Ok(());
                }
            }
        }
        out.extend(self.expand_text(raw, quoted, false, io)?);
        Ok(())
    }

    /// Zero-allocation fast path for bare `key=literal`, `key=$var`, and `key=$((expr))`.
    pub(super) fn try_fast_scalar_assign(
        &mut self,
        key: &str,
        val: &str,
        quoted: QuoteKind,
    ) -> Option<Result<(), String>> {
        if quoted == QuoteKind::Unquoted && !val.contains(['$', '`', '\'', '"', '\\', '~']) {
            self.profile.expansions += 1;
            if self.readonly.contains(key) {
                return Some(Err(format!("{}: is read only", key)));
            }
            self.set_var_str(key, val);
            return Some(Ok(()));
        }
        if matches!(quoted, QuoteKind::Unquoted | QuoteKind::Mixed) {
            if let Some(expr) = val.strip_prefix("$((").and_then(|r| r.strip_suffix("))")) {
                if !expr.contains(['$', '`', '\'', '"', '\\', '(', ')']) {
                    self.profile.expansions += 1;
                    let n = match eval_arith(expr, self) {
                        Ok(n) => n,
                        Err(e) => return Some(Err(e)),
                    };
                    if self.readonly.contains(key) {
                        return Some(Err(format!("{}: is read only", key)));
                    }
                    let mut buf = [0u8; 24];
                    self.set_var_str(key, fmt_i64(n, &mut buf));
                    return Some(Ok(()));
                }
            }
        }
        let inner = match quoted {
            QuoteKind::Double | QuoteKind::Mixed => {
                val.strip_prefix('"').and_then(|r| r.strip_suffix('"')).unwrap_or("")
            }
            QuoteKind::Unquoted => val,
            QuoteKind::Single => return None,
        };
        if let Some(name) = inner.strip_prefix('$').filter(|n| !matches!(*n, "LINENO" | "EPOCHSECONDS" | "EPOCHREALTIME") && valid_name(n)) {
            if !self.is_array(name) {
                let mut stack = [0u8; 64];
                let len = match self.var_str(name) {
                    Some(v) if v.len() <= stack.len() => {
                        stack[..v.len()].copy_from_slice(v.as_bytes());
                        Some(v.len())
                    }
                    Some(_) => return None,
                    None if self.opts.nounset => {
                        self.profile.expansions += 1;
                        return Some(Err(format!("{}: unbound variable", name)));
                    }
                    None => Some(0),
                };
                if let Some(n) = len {
                    self.profile.expansions += 1;
                    if self.readonly.contains(key) {
                        return Some(Err(format!("{}: is read only", key)));
                    }
                    let s = unsafe { std::str::from_utf8_unchecked(&stack[..n]) };
                    self.set_var_str(key, s);
                    return Some(Ok(()));
                }
            }
        }
        None
    }


    /// Unquoted here-doc bodies expand `$`, `` ` `` and `\` like double quotes,
    /// except that `"` is an ordinary character (`\"` stays `\"`).
    pub(super) fn expand_here_doc(&mut self, body: &str, io: &Io) -> Result<String, String> {
        let mut quoted = String::with_capacity(body.len() + 2);
        quoted.push('"');
        let mut chars = body.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\\' if chars.peek() == Some(&'"') => {
                    chars.next();
                    quoted.push_str("\\\\\\\"");
                }
                '"' => quoted.push_str("\\\""),
                _ => quoted.push(c),
            }
        }
        quoted.push('"');
        Ok(self.expand_text(&quoted, QuoteKind::Double, true, io)?.join(""))
    }


    /// An assignment value: no splitting or globbing, and tilde prefixes
    /// also after unquoted `:` (`PATH=~/bin:~x/bin`).
    pub(super) fn expand_assignment(&mut self, value: &str, quoted: QuoteKind, io: &Io) -> Result<String, String> {
        self.tilde_colon = true;
        let fields = self.expand_text(value, quoted, true, io);
        self.tilde_colon = false;
        Ok(fields?.join(""))
    }


    /// `~` or `~login` at `chars[i]`, ending at `/` (or `:` in an
    /// assignment): the home directory and the index after the prefix.
    pub(super) fn tilde_prefix(&self, chars: &[char], i: usize) -> Option<(String, usize)> {
        let end = chars[i..]
            .iter()
            .position(|&c| c == '/' || (self.tilde_colon && c == ':'))
            .map_or(chars.len(), |p| i + p);
        let user: String = chars[i + 1..end].iter().collect();
        let home = if user.is_empty() { self.var("HOME") } else { home_of(&user) }?;
        Some((home, end))
    }


    pub(super) fn expand_scalar_word(&mut self, word: &Word, io: &Io) -> Result<String, String> {
        let fields = self.expand_text(&word.raw, word.quoted, true, io)?;
        Ok(fields.join(" "))
    }


    /// Returns fields. Array expansions produce one field per element,
    /// including empty elements; literals and scalar expansions follow the
    /// usual IFS split and glob rules.
    pub(super) fn expand_text(
        &mut self,
        raw: &str,
        quoted: QuoteKind,
        scalar: bool,
        io: &Io,
    ) -> Result<Vec<String>, String> {
        self.profile.expansions += 1;
        // Fast path: a plain word (no quotes, expansions, escapes or glob
        // syntax) is itself.
        if quoted == QuoteKind::Unquoted
            && !raw.contains(['$', '`', '\'', '"', '\\', '~', '*', '?', '[', '('])
        {
            return Ok(vec![raw.to_string()]);
        }
        // Fast path: a word that is just `$((expr))` with nothing inside to
        // expand, e.g. `$((i + 1))`.
        if quoted == QuoteKind::Unquoted {
            if let Some(expr) = raw.strip_prefix("$((").and_then(|r| r.strip_suffix("))")) {
                if !expr.contains(['$', '`', '\'', '"', '\\', '(', ')']) {
                    return Ok(vec![eval_arith(expr, self)?.to_string()]);
                }
            }
        }
        // Fast path: `$name` or `"$name"` alone, the common loop word. Values
        // that would split or glob take the general path below.
        let (inner, dq) = match quoted {
            QuoteKind::Double => (raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')).unwrap_or(""), true),
            QuoteKind::Unquoted => (raw, false),
            _ => ("", false),
        };
        if let Some(name) = inner.strip_prefix('$').filter(|n| valid_name(n)) {
            if self.array_values(name).is_none() && self.assoc_entries(name).is_none() {
                match self.var(name) {
                    Some(v) if dq || scalar => return Ok(vec![v]),
                    Some(v) if v.is_empty() => return Ok(Vec::new()),
                    Some(v) if !v.contains([' ', '\t', '\n', '*', '?', '[']) && self.ifs_is_default() => {
                        return Ok(vec![v]);
                    }
                    None if !self.opts.nounset => return Ok(if dq || scalar { vec![String::new()] } else { Vec::new() }),
                    _ => {}
                }
            }
        }
        if let Some((pattern, mods)) = glob_modifier_parts(raw, quoted) {
            return glob_modified(pattern, mods);
        }
        let pieces = self.expand_pieces(raw, scalar, io)?;
        self.finish_fields(pieces, quoted, scalar)
    }


    /// A `case` pattern: expansions stay pattern syntax, quoted parts match
    /// literally (escaped with `\`).
    pub(super) fn expand_pattern(&mut self, word: &Word, io: &Io) -> Result<String, String> {
        let pieces = self.expand_pieces(&word.raw, true, io)?;
        Ok(pieces
            .iter()
            .map(|p| {
                if p.glob {
                    return p.text.clone();
                }
                p.text.chars().fold(String::new(), |mut s, c| {
                    if pattern_special(c) {
                        s.push('\\');
                    }
                    s.push(c);
                    s
                })
            })
            .collect())
    }


    /// Expand a word into pieces that remember whether each part was quoted.
    pub(super) fn expand_pieces(&mut self, raw: &str, scalar: bool, io: &Io) -> Result<Vec<Piece>, String> {
        let chars: Vec<char> = raw.chars().collect();
        let mut pieces: Vec<Piece> = Vec::new();
        let mut i = 0;
        if chars.first() == Some(&'~') {
            if let Some((home, end)) = self.tilde_prefix(&chars, 0) {
                pieces.push(Piece::quoted(home));
                i = end;
            }
        }
        let mut quote: Option<char> = None;
        let mut quote_start_len = 0;
        let mut literal = String::new();
        while i < chars.len() {
            let c = chars[i];
            match quote {
                Some('\'') => {
                    if c == '\'' {
                        // An empty quoted segment still contributes one field,
                        // but must not add a second piece next to `${a[@]}`.
                        if pieces.len() == quote_start_len {
                            pieces.push(Piece::quoted(std::mem::take(&mut literal)));
                        }
                        quote = None;
                    } else {
                        literal.push(c);
                    }
                    i += 1;
                }
                Some('"') => {
                    if c == '"' {
                        if pieces.len() == quote_start_len {
                            pieces.push(Piece::quoted(std::mem::take(&mut literal)));
                        }
                        quote = None;
                        i += 1;
                    } else if c == '\\'
                        && matches!(chars.get(i + 1), Some('$' | '`' | '"' | '\\' | '\n'))
                    {
                        if chars[i + 1] != '\n' {
                            literal.push(chars[i + 1]);
                        }
                        i += 2;
                    } else if c == '$' {
                        if !literal.is_empty() {
                            pieces.push(Piece::quoted(std::mem::take(&mut literal)));
                        }
                        let (exp, next) = self.expand_dollar(&chars, i + 1, true, scalar, io)?;
                        self.push_expansion(&mut pieces, exp, true, scalar)?;
                        i = next;
                    } else if c == '`' {
                        if !literal.is_empty() {
                            pieces.push(Piece::quoted(std::mem::take(&mut literal)));
                        }
                        let end = crate::parser::subst_end(&chars, i, true).map_or(chars.len(), |e| e - 1);
                        let src = backquote_source(&chars[i + 1..end], true);
                        pieces.push(Piece::quoted(self.command_substitution(&src, io)?));
                        i = end + 1;
                    } else {
                        literal.push(c);
                        i += 1;
                    }
                }
                _ => match c {
                    '\'' | '"' => {
                        if !literal.is_empty() {
                            pieces.push(Piece::literal(std::mem::take(&mut literal)));
                        }
                        quote = Some(c);
                        quote_start_len = pieces.len();
                        i += 1;
                    }
                    // A line continuation kept inside `${x-a \<newline>b}`.
                    '\\' if chars.get(i + 1) == Some(&'\n') => i += 2,
                    '\\' if i + 1 < chars.len() => {
                        // An escaped character is quoted: `\*` must not glob.
                        if !literal.is_empty() {
                            pieces.push(Piece::literal(std::mem::take(&mut literal)));
                        }
                        pieces.push(Piece::quoted(chars[i + 1].to_string()));
                        i += 2;
                    }
                    '$' if chars.get(i + 1) == Some(&'\'') => {
                        if !literal.is_empty() {
                            pieces.push(Piece::literal(std::mem::take(&mut literal)));
                        }
                        let (text, next) = dollar_single_quote(&chars, i + 2);
                        pieces.push(Piece::quoted(text));
                        i = next;
                    }
                    '$' => {
                        if !literal.is_empty() {
                            pieces.push(Piece::literal(std::mem::take(&mut literal)));
                        }
                        let (exp, next) = self.expand_dollar(&chars, i + 1, false, scalar, io)?;
                        self.push_expansion(&mut pieces, exp, false, scalar)?;
                        i = next;
                    }
                    ':' if self.tilde_colon && chars.get(i + 1) == Some(&'~') => {
                        literal.push(':');
                        i += 1;
                        if let Some((home, end)) = self.tilde_prefix(&chars, i) {
                            pieces.push(Piece::literal(std::mem::take(&mut literal)));
                            pieces.push(Piece::quoted(home));
                            i = end;
                        }
                    }
                    '`' => {
                        if !literal.is_empty() {
                            pieces.push(Piece::literal(std::mem::take(&mut literal)));
                        }
                        let end = crate::parser::subst_end(&chars, i, false).map_or(chars.len(), |e| e - 1);
                        let src = backquote_source(&chars[i + 1..end], false);
                        pieces.push(Piece::expansion(self.command_substitution(&src, io)?));
                        i = end + 1;
                    }
                    _ => {
                        literal.push(c);
                        i += 1;
                    }
                },
            }
        }
        if !literal.is_empty() {
            pieces.push(if quote == Some('\'') || quote == Some('"') {
                Piece::quoted(literal)
            } else {
                Piece::literal(literal)
            });
        }
        Ok(pieces)
    }


    pub(super) fn finish_fields(&self, pieces: Vec<Piece>, quoted: QuoteKind, scalar: bool) -> Result<Vec<String>, String> {
        if pieces.len() > 1 && pieces.iter().any(|p| p.array.is_some()) {
            return Err("array expansion must occupy a whole word (use ${a[*]} to join)".into());
        }
        // Scalar contexts (assignments, redirect targets, here-docs, `${x:-w}`)
        // get neither field splitting nor pathname expansion.
        if scalar {
            return Ok(vec![normalize(pieces_text(&pieces))]);
        }
        let ifs = if scalar { String::new() } else { self.var("IFS").unwrap_or_else(|| " \t\n".into()) };
        let fields = split_fields(&pieces, &ifs);
        if scalar || self.opts.noglob || quoted == QuoteKind::Single {
            return Ok(fields.into_iter().map(|f| normalize(f.text)).collect());
        }
        let mut out = Vec::new();
        for f in fields {
            // No match leaves the word as it was.
            let matches = if f.glob && contains_glob(&f.pattern) { glob_expand(&normalize(f.pattern)) } else { Vec::new() };
            if matches.is_empty() {
                out.push(normalize(f.text));
            } else {
                out.extend(matches);
            }
        }
        Ok(out)
    }


    pub(super) fn push_expansion(
        &self,
        pieces: &mut Vec<Piece>,
        exp: Expansion,
        quoted: bool,
        scalar: bool,
    ) -> Result<(), String> {
        match exp {
            Expansion::Scalar(text) => {
                pieces.push(if quoted { Piece::quoted(text) } else { Piece::expansion(text) });
            }
            Expansion::Multi(values) => {
                if scalar {
                    return Err("array expansion in scalar context (use ${a[*]})".into());
                }
                let _ = quoted; // array elements are never split or globbed
                pieces.push(Piece::array(values));
            }
            // Scalar contexts join `$@` with spaces and `$*` with IFS[0]; so does
            // `"$*"`. Otherwise the elements stay separate fields.
            Expansion::Positional { values, star } if scalar || (quoted && star) => {
                let sep = if star { self.ifs_join_sep() } else { " ".to_string() };
                let text = values.join(&sep);
                pieces.push(if quoted { Piece::quoted(text) } else { Piece::expansion(text) });
            }
            Expansion::Pieces(parts) if scalar => pieces.push(Piece::quoted(pieces_text(&parts))),
            Expansion::Pieces(parts) => pieces.extend(parts),
            Expansion::Positional { values, .. } => pieces.push(Piece {
                text: String::new(),
                split: false,
                glob: false,
                array: None,
                positional: Some((values, quoted)),
            }),
        }
        Ok(())
    }


    pub(super) fn expand_dollar(
        &mut self,
        chars: &[char],
        start: usize,
        in_dq: bool,
        scalar: bool,
        io: &Io,
    ) -> Result<(Expansion, usize), String> {
        if start >= chars.len() {
            return Ok((Expansion::Scalar("$".into()), start));
        }
        let join_star = in_dq || scalar;
        match chars[start] {
            '{' | '(' => {
                // `start - 1` is the `$`; the scan skips quotes and nesting.
                let end = crate::parser::subst_end(chars, start - 1, in_dq)
                    .ok_or_else(|| format!("unmatched '{}'", chars[start]))?;
                if chars[start] == '{' {
                    let inner: String = chars[start + 1..end - 1].iter().collect();
                    return Ok((self.expand_braced(&inner, in_dq, scalar, io)?, end));
                }
                if chars.get(start + 1) == Some(&'(') && end >= start + 4 && chars[end - 2] == ')' {
                    // `$((expr))` (POSIX 2.6.4): expanded as if within double
                    // quotes (`$`, backquotes, `\`), leaving `'` and `"` literal.
                    let expr: String = chars[start + 2..end - 2].iter().collect();
                    let expanded: String = if expr.contains(['$', '`', '\\']) {
                        self.expand_here_doc(&expr, io)?
                    } else {
                        expr // nothing to expand: `$((i + 1))`
                    };
                    return Ok((Expansion::Scalar(eval_arith(&expanded, self)?.to_string()), end));
                }
                let src: String = chars[start + 1..end - 1].iter().collect();
                Ok((Expansion::Scalar(self.command_substitution(&src, io)?), end))
            }
            c if c.is_ascii_digit() || "@*#?$!-".contains(c) => {
                Ok((self.expand_parameter(&c.to_string(), join_star)?, start + 1))
            }
            c if is_name_start(c) => {
                let mut end = start + 1;
                while end < chars.len() && is_name_char(chars[end]) {
                    end += 1;
                }
                let name: String = chars[start..end].iter().collect();
                Ok((self.expand_parameter(&name, join_star)?, end))
            }
            _ => Ok((Expansion::Scalar("$".into()), start)),
        }
    }


    /// IFS unset or `<space><tab><newline>`, checked without cloning it.
    pub(super) fn ifs_is_default(&self) -> bool {
        self.var_str("IFS").is_none_or(|i| i == " \t\n")
    }


    /// Separator for `"$*"` and `"${a[*]}"`: a space when IFS is unset, else
    /// its first character (nothing when IFS is empty).
    pub(super) fn ifs_join_sep(&self) -> String {
        match self.var("IFS") {
            None => " ".into(),
            Some(ifs) => ifs.chars().next().map(String::from).unwrap_or_default(),
        }
    }


    pub(super) fn resolve_key(&self, s: &str) -> String {
        if let Some(expr) = s.strip_prefix("$((").and_then(|r| r.strip_suffix("))")) {
            let mut tmp = self.clone();
            return eval_arith(expr, &mut tmp).map(|n| n.to_string()).unwrap_or_default();
        }
        if let Some(inner) = s.strip_prefix("${").and_then(|r| r.strip_suffix('}')) {
            return match self.expand_parameter(inner, true) {
                Ok(Expansion::Scalar(v)) => v,
                _ => String::new(),
            };
        }
        if let Some(rest) = s.strip_prefix('$') {
            return match self.expand_parameter(rest, true) {
                Ok(Expansion::Scalar(v)) => v,
                _ => String::new(),
            };
        }
        s.to_string()
    }


    pub(super) fn indexed_expansion(&self, name: &str, spec: &str, join_star: bool) -> Result<Expansion, String> {
        if let Some(vals) = self.array_values(name) {
            if spec == "@" {
                return Ok(Expansion::Multi(vals));
            }
            if spec == "*" {
                return Ok(if join_star {
                    Expansion::Scalar(vals.join(&self.ifs_join_sep()))
                } else {
                    Expansion::Multi(vals)
                });
            }
            let parse = |s: &str| -> Result<usize, String> {
                let s = self.resolve_key(s);
                s.parse::<usize>().map_err(|_| format!("bad array index '{}'", s))
            };
            if let Some((a, b)) = spec.split_once("..") {
                let lo = parse(a)?;
                let hi = parse(b)?;
                let out = if lo == 0 || lo > hi {
                    Vec::new()
                } else {
                    vals.get(lo - 1..hi.min(vals.len() + 1)).unwrap_or_default().to_vec()
                };
                return Ok(Expansion::Multi(out));
            }
            let idx = parse(spec)?;
            if idx == 0 {
                return Ok(Expansion::Scalar(String::new()));
            }
            match vals.get(idx - 1) {
                Some(v) => Ok(Expansion::Scalar(v.clone())),
                None if self.opts.nounset => Err(format!("{}[{}]: unbound array index", name, idx)),
                None => Ok(Expansion::Scalar(String::new())),
            }
        } else if let Some(entries) = self.assoc_entries(name) {
            let key = self.resolve_key(spec);
            if key == "keys" {
                return Ok(Expansion::Multi(entries.into_iter().map(|(k, _)| k).collect()));
            }
            if key == "values" {
                return Ok(Expansion::Multi(entries.into_iter().map(|(_, v)| v).collect()));
            }
            match entries.iter().find(|(k, _)| *k == key) {
                Some((_, v)) => Ok(Expansion::Scalar(v.clone())),
                None if self.opts.nounset => Err(format!("{}[{}]: unbound key", name, key)),
                None => Ok(Expansion::Scalar(String::new())),
            }
        } else if self.opts.nounset {
            Err(format!("{}: unbound array", name))
        } else if spec == "@" || (spec == "*" && !join_star) || spec.contains("..") {
            Ok(Expansion::Multi(Vec::new()))
        } else {
            // `"${nope[*]}"` and `${nope[1]}` are empty strings, usable inside a word.
            Ok(Expansion::Scalar(String::new()))
        }
    }


    /// `${...}`: POSIX operators (`-`, `=`, `?`, `+`, each with optional `:`,
    /// and `%`, `%%`, `#`, `##`). Plain names, `${#x}` and zrsh's array forms
    /// (`${a[1]}`, `${m.keys}`) go to `expand_parameter`.
    pub(super) fn expand_braced(
        &mut self,
        inner: &str,
        in_dq: bool,
        scalar: bool,
        io: &Io,
    ) -> Result<Expansion, String> {
        let join_star = in_dq || scalar;
        let chars: Vec<char> = inner.chars().collect();
        let bad = || format!("bad substitution: ${{{}}}", inner);
        let name_end = match chars.first() {
            // `${#name}` is a length; otherwise `#` is `$#` before an
            // operator: `${##}` is the length of `$#`, `${##2}` trims it.
            Some('#') if chars.len() > 1 => {
                let p = &inner[1..];
                let name_len = p.find(|c: char| !is_name_char(c)).unwrap_or(p.len());
                let parameter = match p.chars().next() {
                    Some(c) if is_name_start(c) => name_len == p.len() || p[name_len..].starts_with('['),
                    Some(c) if c.is_ascii_digit() => name_len == p.len() && p.chars().all(|c| c.is_ascii_digit()),
                    Some(c) => p.len() == 1 && "@*#?$!-".contains(c),
                    None => false,
                };
                if parameter {
                    return self.expand_parameter(inner, join_star);
                }
                1
            }
            Some(&c) if is_name_start(c) => {
                let mut e = 1;
                while e < chars.len() && is_name_char(chars[e]) {
                    e += 1;
                }
                if e < chars.len() && chars[e] == '.' {
                    return self.expand_parameter(inner, join_star);
                }
                if e < chars.len() && chars[e] == '[' {
                    let mut close = e + 1;
                    let mut depth = 1usize;
                    while close < chars.len() {
                        match chars[close] {
                            '[' => depth += 1,
                            ']' => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        close += 1;
                    }
                    if close >= chars.len() {
                        return Err(bad());
                    }
                    if close + 1 == chars.len() {
                        return self.expand_parameter(inner, join_star);
                    }
                    close + 1
                } else {
                    e
                }
            }
            Some(c) if c.is_ascii_digit() => chars.iter().take_while(|c| c.is_ascii_digit()).count(),
            Some(&c) if "@*#?$!-".contains(c) => 1,
            _ => return Err(bad()),
        };
        if name_end == chars.len() {
            return self.expand_parameter(inner, join_star);
        }
        let name: String = chars[..name_end].iter().collect();
        let rest: String = chars[name_end..].iter().collect();
        let (op, word) = ["%%", "##", ":-", ":=", ":?", ":+", "%", "#", "-", "=", "?", "+"]
            .iter()
            .find_map(|op| rest.strip_prefix(op).map(|w| (*op, w)))
            .ok_or_else(bad)?;
        // Unquoted, `$*` / `${a[*]}` are fields like `$@` / `${a[@]}`; quoted they join with IFS[0].
        let lookup = if name == "*" && !in_dq {
            std::borrow::Cow::Borrowed("@")
        } else if let Some(base) = name.strip_suffix("[*]").filter(|_| !in_dq) {
            std::borrow::Cow::Owned(format!("{}[@]", base))
        } else {
            std::borrow::Cow::Borrowed(name.as_str())
        };
        let value = self.param_value(&lookup);
        let use_word = match &value {
            None => true,
            Some(v) => op.starts_with(':') && v.is_empty(),
        };
        // The word keeps its quoting: outside double quotes its quoted parts
        // are not split; inside them a single quote is an ordinary character.
        let word_pieces = |shell: &mut Self| -> Result<Vec<Piece>, String> {
            let w = if in_dq { escape_single_quotes(word) } else { word.to_string() };
            shell.expand_pieces(&w, false, io)
        };
        let expand_word = |shell: &mut Self| -> Result<String, String> { Ok(pieces_text(&word_pieces(shell)?)) };
        // `${@-w}` / `${*:=w}` / `${a[*]:-w}` that keep the value expand like
        // `$@` / `$*` / `${a[*]}` (fields, IFS joining), not one space-joined string.
        if (matches!(name.as_str(), "@" | "*") || name.ends_with("[@]") || name.ends_with("[*]"))
            && !use_word
            && matches!(op.trim_start_matches(':'), "-" | "=" | "?")
        {
            return self.expand_parameter(&name, join_star);
        }
        let result = match op.trim_start_matches(':') {
            "-" | "+" if use_word == (op.trim_start_matches(':') == "-") => {
                let mut pieces = word_pieces(self)?;
                if !in_dq {
                    // Unquoted literal text in the word splits too (`${u:-"a b" c}`).
                    for p in pieces.iter_mut().filter(|p| p.glob && p.array.is_none() && p.positional.is_none()) {
                        p.split = true;
                    }
                }
                return Ok(if in_dq { Expansion::Scalar(pieces_text(&pieces)) } else { Expansion::Pieces(pieces) });
            }
            "=" if use_word => {
                if !valid_name(&name) {
                    return Err(format!("${{{}}}: cannot assign in this way", inner));
                }
                let w = expand_word(self)?;
                self.set_var(&name, w.clone());
                w
            }
            "?" if use_word => {
                let w = expand_word(self)?;
                return Err(if w.is_empty() { format!("{}: parameter null or not set", name) } else { format!("{}: {}", name, w) });
            }
            "+" => String::new(),
            "-" | "=" | "?" => value.unwrap_or_default(),
            trim => {
                // Quoted parts of the pattern match literally.
                let pattern = self.expand_pattern(&Word { raw: word.to_string(), quoted: QuoteKind::Mixed }, io)?;
                if matches!(name.as_str(), "@" | "*") {
                    let star = name == "*";
                    let vals: Vec<String> = self.positional.iter().map(|v| trim_pattern(v, &pattern, trim)).collect();
                    return Ok(Expansion::Positional { values: vals, star });
                }
                if let Some((base, spec)) = name.split_once('[').map(|(b, s)| (b, s.trim_end_matches(']'))) {
                    if matches!(spec, "@" | "*") || spec.contains("..") {
                        return match self.indexed_expansion(base, spec, false)? {
                            Expansion::Multi(vals) => {
                                let trimmed: Vec<String> = vals.iter().map(|v| trim_pattern(v, &pattern, trim)).collect();
                                if spec == "*" && join_star {
                                    Ok(Expansion::Scalar(trimmed.join(&self.ifs_join_sep())))
                                } else {
                                    Ok(Expansion::Multi(trimmed))
                                }
                            }
                            Expansion::Scalar(s) => Ok(Expansion::Scalar(trim_pattern(&s, &pattern, trim))),
                            other => Ok(other),
                        };
                    }
                }
                if value.is_none() && self.opts.nounset {
                    return Err(format!("{}: unbound variable", name));
                }
                trim_pattern(&value.unwrap_or_default(), &pattern, trim)
            }
        };
        Ok(Expansion::Scalar(result))
    }


    /// Value of a parameter for `${...}` operators; `None` when unset.
    pub(super) fn param_value(&self, name: &str) -> Option<String> {
        if let Some((base, spec)) = name.split_once('[') {
            let spec = spec.trim_end_matches(']');
            if let Some(vals) = self.array_values(base) {
                if spec == "@" {
                    return (!vals.is_empty()).then(|| vals.join(" "));
                }
                if spec == "*" {
                    return (!vals.is_empty()).then(|| vals.join(&self.ifs_join_sep()));
                }
                let idx = self.resolve_key(spec).parse::<usize>().ok()?;
                return (idx >= 1).then(|| vals.get(idx - 1).cloned()).flatten();
            }
            if let Some(entries) = self.assoc_entries(base) {
                let key = self.resolve_key(spec);
                return entries.into_iter().find(|(k, _)| *k == key).map(|(_, v)| v);
            }
            return None;
        }
        match name {
            "@" => (!self.positional.is_empty()).then(|| self.positional.join(" ")),
            // As "$*" joins them: with IFS empty, `set -- "" ""` makes "$*"
            // null for `"${*:-w}"` (as in dash and bash).
            "*" => (!self.positional.is_empty()).then(|| self.positional.join(&self.ifs_join_sep())),
            "#" => Some(self.positional.len().to_string()),
            "?" => Some(self.status.to_string()),
            "$" => Some(self.shell_pid().to_string()),
            "!" => self.last_bg_pid.map(|p| p.to_string()),
            "-" => Some(self.option_letters()),
            n if n.chars().all(|c| c.is_ascii_digit()) => match n.parse::<usize>().unwrap_or(0) {
                0 => Some(self.script.clone()),
                i => self.positional.get(i - 1).cloned(),
            },
            n => self
                .var(n)
                .or_else(|| self.array_values(n).map(|v| v.join(" ")))
                .or_else(|| {
                    self.assoc_entries(n)
                        .map(|e| e.into_iter().map(|(_, v)| v).collect::<Vec<_>>().join(" "))
                }),
        }
    }


    pub(super) fn expand_parameter(&self, name: &str, join_star: bool) -> Result<Expansion, String> {
        if let Some(base) = name.strip_suffix(".keys") {
            if let Some(entries) = self.assoc_entries(base) {
                return Ok(Expansion::Multi(entries.into_iter().map(|(k, _)| k).collect()));
            }
        }
        if let Some(base) = name.strip_suffix(".values") {
            if let Some(entries) = self.assoc_entries(base) {
                return Ok(Expansion::Multi(entries.into_iter().map(|(_, v)| v).collect()));
            }
        }
        if let Some(rest) = name.strip_prefix('#') {
            if rest.is_empty() {
                return Ok(Expansion::Scalar(self.positional.len().to_string()));
            }
            if let Some((base, spec)) = rest.split_once('[') {
                let spec = spec.trim_end_matches(']');
                let exp = self.indexed_expansion(base, spec, false)?;
                let len = match exp {
                    Expansion::Scalar(s) => s.chars().count(),
                    Expansion::Multi(v) | Expansion::Positional { values: v, .. } => v.len(),
                    Expansion::Pieces(p) => pieces_text(&p).chars().count(),
                };
                return Ok(Expansion::Scalar(len.to_string()));
            }
            if let Some(vals) = self.array_values(rest) {
                return Ok(Expansion::Scalar(vals.len().to_string()));
            }
            if let Some(entries) = self.assoc_entries(rest) {
                return Ok(Expansion::Scalar(entries.len().to_string()));
            }
            // `${#@}` / `${#*}` are unspecified in POSIX; like zsh, the count.
            if matches!(rest, "@" | "*") {
                return Ok(Expansion::Scalar(self.positional.len().to_string()));
            }
            let value = self.param_value(rest);
            if value.is_none() && self.opts.nounset {
                return Err(format!("{}: unbound variable", rest));
            }
            return Ok(Expansion::Scalar(value.unwrap_or_default().chars().count().to_string()));
        }
        if let Some((base, spec)) = name.split_once('[') {
            let spec = spec.trim_end_matches(']');
            return self.indexed_expansion(base, spec, join_star);
        }
        let exp = match name {
            "?" => Expansion::Scalar(self.status.to_string()),
            "#" => Expansion::Scalar(self.positional.len().to_string()),
            "$" => Expansion::Scalar(self.shell_pid().to_string()),
            "-" => Expansion::Scalar(self.option_letters()),
            "@" => Expansion::Positional { values: self.positional.clone(), star: false },
            "*" => Expansion::Positional { values: self.positional.clone(), star: true },
            // `$!` and positional parameters can be unset; `set -u` reports them.
            n if n == "!" || n.chars().all(|c| c.is_ascii_digit()) => match self.param_value(n) {
                Some(v) => Expansion::Scalar(v),
                None if self.opts.nounset => return Err(format!("{}: unbound variable", n)),
                None => Expansion::Scalar(String::new()),
            },
            n => {
                if let Some(vals) = self.array_values(n) {
                    Expansion::Multi(vals)
                } else if let Some(entries) = self.assoc_entries(n) {
                    Expansion::Multi(entries.into_iter().map(|(k, _)| k).collect())
                } else {
                    let v = self.var(n);
                    if self.opts.nounset && v.is_none() {
                        return Err(format!("{}: unbound variable", n));
                    }
                    Expansion::Scalar(v.unwrap_or_default())
                }
            }
        };
        Ok(exp)
    }


    /// `$(src)` / `` `src` ``: the captured output without trailing newlines.
    /// The whole substitution is parsed first with the current aliases, as
    /// dash parses it with the command around it: a syntax error inside
    /// runs none of it and fails the expansion with status 2.
    pub(super) fn command_substitution(&mut self, src: &str, io: &Io) -> Result<String, String> {
        let (tokens, lines) = crate::parser::token_lines(src, self.lineno.max(1));
        if let Some(crate::parser::Tok::Error(msg)) = tokens.iter().find(|t| matches!(t, crate::parser::Tok::Error(_))) {
            return Err(format!("parse error: {}", msg));
        }
        let mut parser = crate::parser::Parser::new(tokens, lines);
        parser.set_aliases(&self.aliases);
        let mut stmts = Vec::new();
        loop {
            match parser.parse_next_line() {
                Ok(None) => break,
                Ok(Some(mut line)) => stmts.append(&mut line),
                Err(e) => return Err(format!("parse error: {}", e.message)),
            }
        }
        let buf: Capture = Rc::new(RefCell::new(Vec::new()));
        // The substitution inherits the current stdin, stderr and fds; only
        // stdout is captured.
        let io = Io {
            stdin: io.stdin.clone(),
            stdout: OutputStream::Capture(buf.clone()),
            stderr: io.stderr.clone(),
            extra: io.extra.clone(),
        };
        let ctx = ExecCtx { suppress_errexit: true, in_function: false };
        let flow = self.run_subshell(&io, &ctx, |sub, c| {
            sub.tilde_colon = false;
            // `$()` runs no command: status 0, like an empty script.
            if stmts.is_empty() {
                sub.status = 0;
            }
            sub.exec_list(&stmts, &io, c)
        });
        // An assignment-only command reports the last substitution's status.
        self.last_subst_status = Some(flow.status);
        // Spec §7/§8: inside a `{ }` body a failed substitution is a failure
        // even when the command around it succeeds.
        if self.strict && flow.status != 0 && self.subst_failure.is_none() {
            self.subst_failure = Some((src.trim().to_string(), flow.status));
        }
        let mut out = decode_vec(std::mem::take(&mut *buf.borrow_mut()));
        while out.ends_with('\n') {
            out.pop();
        }
        Ok(out)
    }

    // ---------- builtins ----------

}

/// `${v%p}`, `${v%%p}`, `${v#p}`, `${v##p}`: remove the shortest/longest
/// suffix or prefix matching the glob `pattern`.
pub(super) fn trim_pattern(value: &str, pattern: &str, op: &str) -> String {
    let cuts: Vec<usize> = value.char_indices().map(|(i, _)| i).chain([value.len()]).collect();
    let found = match op {
        "#" => cuts.iter().find(|&&i| glob_match(pattern, &value[..i])).map(|&i| value[i..].to_string()),
        "##" => cuts.iter().rev().find(|&&i| glob_match(pattern, &value[..i])).map(|&i| value[i..].to_string()),
        "%" => cuts.iter().rev().find(|&&i| glob_match(pattern, &value[i..])).map(|&i| value[..i].to_string()),
        _ => cuts.iter().find(|&&i| glob_match(pattern, &value[i..])).map(|&i| value[..i].to_string()),
    };
    found.unwrap_or_else(|| value.to_string())
}


/// Inside backquotes, `\$`, `` \` `` and `\\` lose their backslash before
/// the command is parsed; inside double quotes `\"` does too (POSIX 2.2.3).
pub(super) fn backquote_source(chars: &[char], in_dq: bool) -> String {
    let mut out = String::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        let next = chars.get(i + 1).copied();
        if chars[i] == '\\' && (matches!(next, Some('$' | '`' | '\\')) || (in_dq && next == Some('"'))) {
            out.push(chars[i + 1]);
            i += 2;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// `$'...'` (POSIX.1-2024): backslash escapes are decoded, nothing else is
/// special. `start` is just past the opening quote; returns the text and the
/// index after the closing quote.
pub(super) fn dollar_single_quote(chars: &[char], start: usize) -> (String, usize) {
    let mut out = String::new();
    let mut i = start;
    let radix_char = |digits: &[char], radix: u32| {
        u32::from_str_radix(&digits.iter().collect::<String>(), radix).ok().and_then(char::from_u32)
    };
    // `\ooo` and `\xHH` are bytes; `\u` and `\U` are characters.
    let radix_byte = |digits: &[char], radix: u32| {
        u32::from_str_radix(&digits.iter().collect::<String>(), radix).ok().map(|v| match v as u8 {
            b @ 0..0x80 => b as char,
            b => byte_char(b),
        })
    };
    while i < chars.len() && chars[i] != '\'' {
        if chars[i] != '\\' || i + 1 >= chars.len() {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let c = chars[i + 1];
        i += 2;
        let take = |i: usize, max: usize, ok: fn(char) -> bool| {
            let mut j = i;
            while j < chars.len() && j < i + max && ok(chars[j]) {
                j += 1;
            }
            j
        };
        match c {
            'a' => out.push('\x07'),
            'b' => out.push('\x08'),
            'e' | 'E' => out.push('\x1b'),
            'f' => out.push('\x0c'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'v' => out.push('\x0b'),
            '0'..='7' => {
                let end = take(i - 1, 3, |c| c.is_digit(8));
                out.extend(radix_byte(&chars[i - 1..end], 8));
                i = end;
            }
            'x' => {
                let end = take(i, 2, |c| c.is_ascii_hexdigit());
                if end == i {
                    out.push('\\');
                    out.push('x');
                } else {
                    out.extend(radix_byte(&chars[i..end], 16));
                    i = end;
                }
            }
            'u' | 'U' => {
                let end = take(i, if c == 'u' { 4 } else { 8 }, |c| c.is_ascii_hexdigit());
                if end > i {
                    if let Some(ch) = radix_char(&chars[i..end], 16) {
                        out.push(ch);
                        i = end;
                    } else {
                        out.push('\\');
                        out.push(c);
                    }
                } else {
                    out.push('\\');
                    out.push(c);
                }
            }
            'c' => {
                if chars.get(i) == Some(&'\\') && chars.get(i + 1) == Some(&'\\') {
                    out.push(char::from(b'\\' & 0x1f));
                    i += 2;
                } else if i < chars.len() {
                    out.push(char::from(chars[i] as u8 & 0x1f));
                    i += 1;
                } else {
                    out.push('\\');
                    out.push('c');
                }
            }
            '\\' | '\'' | '"' | '?' => out.push(c),
            other => {
                out.push('\\');
                out.push(other);
            }
        }
    }
    // A NUL byte ends the string, as in bash: shell strings hold no NUL.
    if let Some(k) = out.find('\0') {
        out.truncate(k);
    }
    (normalize(out), (i + 1).min(chars.len()))
}

/// Text of expanded pieces with no splitting (positional elements joined
/// by spaces).
pub(super) fn pieces_text(pieces: &[Piece]) -> String {
    pieces
        .iter()
        .map(|p| match (&p.positional, &p.array) {
            (Some((values, _)), _) | (_, Some(values)) => values.join(" "),
            _ => p.text.clone(),
        })
        .collect()
}
