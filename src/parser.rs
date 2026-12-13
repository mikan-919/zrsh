//! POSIX.1-2024 shell grammar tokenizer + parser (skeleton).
//!
//! Scope: simple commands, pipelines, `if`/`elif`/`else`/`fi`, `while`/`do`/`done`,
//! `for var in list`/`done`, `case word in` item/`;;`/`;&`/`esac`, `name() func` definitions,
//! `{ ... }` brace blocks, redirects (`<`, `>`, `>>`, `<<` here-doc), comments (`#` at word start
//! through newline).
//!
//! Rejected: `!` negation, grouped `( ... )`, `{ ... }` extensions (catch/always).

use crate::exec::HashMap;

use crate::ast::{
    AndOrOp, CaseItem, CatchClause, Program, QuoteKind, Redirect, RedirectOp, RedirectTarget, SimpleCommand,
    Stmt, Word,
};

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Word(Word),
    Op(String),
    /// All-digit word written directly before `<` or `>` (POSIX IO_NUMBER).
    IoNumber(String),
    Nl,
    /// A lexical error (e.g. an unterminated quote), reported by the parser.
    Error(String),
    /// Here-document body that follows the delimiter word emitted for `<<`.
    HereDoc(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParseError {
    pub message: String,
}

impl ParseError {
    pub fn new(message: impl Into<String>) -> Self {
        ParseError { message: message.into() }
    }
}

const RESERVED: &[&str] = &[
    "if", "then", "else", "elif", "fi",
    "while", "do", "done", "until",
    "for", "in", "case", "esac",
    "function",
];

pub fn is_reserved_word(name: &str) -> bool {
    is_reserved(name) || matches!(name, "!" | "{" | "}")
}

fn is_reserved(name: &str) -> bool {
    RESERVED.contains(&name)
}

/// Delimiter text a here-doc body line must match: the word after quote removal.
fn here_doc_delimiter(raw: &str) -> String {
    raw.chars().filter(|c| !matches!(c, '\'' | '"' | '\\')).collect()
}

fn is_digit(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_digit())
}

fn redirect_op_of(op: &str) -> RedirectOp {
    match op {
        ">" => RedirectOp::Output,
        ">>" => RedirectOp::Append,
        "<" => RedirectOp::Input,
        ">&" => RedirectOp::DuplicateOut,
        "<&" => RedirectOp::DuplicateIn,
        ">|" => RedirectOp::Clobber,
        "<>" => RedirectOp::ReadWrite,
        "&>" => RedirectOp::OutputBoth,
        "&>>" => RedirectOp::AppendBoth,
        _ => unreachable!("unknown redirect op: {}", op),
    }
}

fn valid_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_array_prefix(s: &str) -> bool {
    s.strip_suffix('=').is_some_and(valid_name)
}

fn is_method_prefix(s: &str) -> bool {
    s.split_once('.').is_some_and(|(var, method)| valid_name(var) && valid_name(method))
}

fn is_glob_prefix(s: &str) -> bool {
    !s.contains(['\'', '"', '\\']) && s.contains(['*', '?', '['])
}

/// True when `raw` starts with an unquoted `name=(` array literal prefix.
fn is_unquoted_array_open(raw: &str) -> bool {
    raw.split_once('(').is_some_and(|(lhs, _)| is_array_prefix(lhs))
}

fn is_unquoted_method_open(raw: &str) -> bool {
    raw.split_once('(').is_some_and(|(lhs, _)| is_method_prefix(lhs))
}

/// Validate `name=(...)` word-list mode (spec §3.1.2): must end with `)`,
/// contain only words and newlines (no operators, redirects or errors), and
/// contain no nested array literals or method calls.
fn validate_array_literal(raw: &str) -> Result<(), ParseError> {
    let Some(body) = raw.strip_suffix(')') else {
        return Err(ParseError::new(format!("syntax error near unexpected token in '{}'", raw)));
    };
    let Some((lhs, inner)) = body.split_once('(') else {
        return Err(ParseError::new("invalid array literal"));
    };
    if !is_array_prefix(lhs) {
        return Err(ParseError::new("invalid array literal"));
    }
    let (toks, _, open, _) = scan(inner, 1);
    if open {
        return Err(ParseError::new("unterminated construct in array literal"));
    }
    for tok in toks {
        match tok {
            Tok::Word(w) => {
                if is_unquoted_array_open(&w.raw) || is_unquoted_method_open(&w.raw) {
                    return Err(ParseError::new(format!(
                        "syntax error near unexpected token in array literal '{}'",
                        w.raw
                    )));
                }
            }
            Tok::Nl => {}
            Tok::Error(msg) => return Err(ParseError::new(msg)),
            _ => return Err(ParseError::new("syntax error in array literal")),
        }
    }
    Ok(())
}

/// End (exclusive) of `$'...'` starting at `start` (`chars[start] == '$'`).
/// `\'` and POSIX.1-2024 `\c'` / `\c\\` do not end the quote.
fn dollar_quote_end(chars: &[char], start: usize) -> Option<usize> {
    let n = chars.len();
    let mut j = start + 2;
    while j < n {
        match chars[j] {
            '\'' => return Some(j + 1),
            '\\' => {
                j += if chars.get(j + 1) == Some(&'c') {
                    if chars.get(j + 2) == Some(&'\\') { 4 } else { 3 }
                } else {
                    2
                };
            }
            _ => j += 1,
        }
    }
    None
}

/// Consume a parenthesised group into a single word. Quotes, escapes and
/// nested `$(...)` are kept verbatim so the executor can parse the contents.
fn scan_paren_group(chars: &[char], open: usize) -> Option<(usize, String)> {
    let mut depth = 1usize;
    let mut i = open + 1;
    let mut inner = String::new();
    let mut quote: Option<char> = None;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            if q == '"' && ((c == '$' && matches!(chars.get(i + 1), Some('(' | '{'))) || c == '`') {
                let end = subst_end(chars, i, true)?;
                inner.extend(&chars[i..end]);
                i = end;
                continue;
            }
            inner.push(c);
            if c == q {
                quote = None;
            } else if c == '\\' && q == '"' && i + 1 < chars.len() {
                i += 1;
                inner.push(chars[i]);
            }
            i += 1;
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                inner.push(c);
                i += 1;
            }
            '$' if chars.get(i + 1) == Some(&'\'') => {
                let end = dollar_quote_end(chars, i)?;
                inner.extend(&chars[i..end]);
                i = end;
            }
            '$' if matches!(chars.get(i + 1), Some('(' | '{')) => {
                let end = subst_end(chars, i, false)?;
                inner.extend(&chars[i..end]);
                i = end;
            }
            '`' => {
                let end = subst_end(chars, i, false)?;
                inner.extend(&chars[i..end]);
                i = end;
            }
            '\\' if i + 1 < chars.len() => {
                inner.push(c);
                inner.push(chars[i + 1]);
                i += 2;
            }
            '(' => {
                depth += 1;
                inner.push(c);
                i += 1;
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((i + 1, inner));
                }
                inner.push(c);
                i += 1;
            }
            _ => {
                inner.push(c);
                i += 1;
            }
        }
    }
    None
}

pub fn token_stream(src: &str) -> Vec<Tok> {
    token_lines(src, 1).0
}

/// Tokens and the source line each starts on, numbering from `first_line`.
pub fn token_lines(src: &str, first_line: u32) -> (Vec<Tok>, Vec<u32>) {
    let (tokens, lines, _, _) = scan(src, first_line);
    (tokens, lines)
}

/// Tokens with the char range of the source each came from, for the line
/// editor. Comments and blanks fall between ranges; a here-document body is
/// inside the range of the newline token that reads it.
pub fn token_spans(src: &str) -> Vec<(Tok, usize, usize)> {
    let (tokens, _, _, spans) = scan(src, 1);
    tokens.into_iter().zip(spans).map(|(t, (s, e))| (t, s, e)).collect()
}

/// Whether `src` is an unfinished command that more lines could complete:
/// an open quote, substitution or here-document, a trailing `\`-newline, or
/// a parse that ran out of input (`if` without `fi`, a trailing `|` / `&&`).
pub fn needs_more(src: &str, aliases: &HashMap<String, String>) -> bool {
    let (tokens, lines, open, _) = scan(src, 1);
    if open || tokens.iter().any(|t| matches!(t, Tok::Error(_))) {
        return true;
    }
    let mut parser = Parser::new(tokens, lines);
    loop {
        parser.set_aliases(aliases);
        match parser.parse_next_line() {
            Ok(None) => return false,
            Ok(Some(_)) => {}
            Err(_) => return parser.eof_seen.get(),
        }
    }
}

type ScanOutput = (Vec<Tok>, Vec<u32>, bool, Vec<(usize, usize)>);

/// `token_lines`, plus whether the input ended inside a construct
/// (here-document, substitution, `$'...'`, `\`-newline) and the char
/// range each token came from.
fn scan(src: &str, first_line: u32) -> ScanOutput {
    let mut open = false;
    let chars: Vec<char> = src.chars().collect();
    let n = chars.len();
    let mut tokens: Vec<Tok> = Vec::new();
    // Char index each token starts at; every token comes from one loop pass.
    let mut starts: Vec<usize> = Vec::new();
    let mut ends: Vec<usize> = Vec::new();
    // Here-docs whose body has not been read yet: (token index, delimiter, <<-).
    let mut pending_here_docs: Vec<(usize, String, bool)> = Vec::new();
    let mut i = 0usize;
    let mut tok_start = 0usize;
    while i < n {
        starts.resize(tokens.len(), tok_start);
        ends.resize(tokens.len(), i);
        tok_start = i;
        let c = chars[i];
        if c == '\\' && chars.get(i + 1) == Some(&'\n') {
            i += 2; // line continuation between words
            open |= i == n;
            continue;
        }
        if c == ' ' || c == '\t' {
            i += 1;
            continue;
        }
        if c == '\n' {
            i += 1;
            for (idx, delim, strip_tabs) in pending_here_docs.drain(..) {
                let mut body = String::new();
                open = true; // until the delimiter line is found
                while i < n {
                    let end = chars[i..].iter().position(|&c| c == '\n').map_or(n, |p| i + p);
                    let mut line: String = chars[i..end].iter().collect();
                    i = (end + 1).min(n);
                    if strip_tabs {
                        line = line.trim_start_matches('\t').to_string();
                    }
                    if line == delim {
                        open = false;
                        break;
                    }
                    body.push_str(&line);
                    body.push('\n');
                }
                tokens[idx] = Tok::HereDoc(body);
            }
            tokens.push(Tok::Nl);
            continue;
        }
        if c == '#' {
            // comment: skip through newline
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == ';' {
            if i + 1 < n && chars[i + 1] == '&' {
                tokens.push(Tok::Op(";&".into()));
                i += 2;
                continue;
            }
            if i + 1 < n && chars[i + 1] == ';' {
                tokens.push(Tok::Op(";;".into()));
                i += 2;
                continue;
            }
            tokens.push(Tok::Op(";".into()));
            i += 1;
            continue;
        }
        if c == '&' {
            if i + 1 < n && chars[i + 1] == '&' {
                tokens.push(Tok::Op("&&".into()));
                i += 2;
                continue;
            }
            if i + 2 < n && chars[i + 1] == '>' && chars[i + 2] == '>' {
                tokens.push(Tok::Op("&>>".into()));
                i += 3;
                continue;
            }
            if i + 1 < n && chars[i + 1] == '>' {
                tokens.push(Tok::Op("&>".into()));
                i += 2;
                continue;
            }
            tokens.push(Tok::Op("&".into()));
            i += 1;
            continue;
        }
        if c == '|' {
            if i + 1 < n && chars[i + 1] == '|' {
                tokens.push(Tok::Op("||".into()));
                i += 2;
                continue;
            }
            tokens.push(Tok::Op("|".into()));
            i += 1;
            continue;
        }
        if c == '(' {
            tokens.push(Tok::Op("(".into()));
            i += 1;
            continue;
        }
        if c == ')' {
            tokens.push(Tok::Op(")".into()));
            i += 1;
            continue;
        }
        // `!`, `{` and `}` are reserved words: special only when they stand
        // alone, so `a!=b`, `{}` and `x}y` stay ordinary words.
        if matches!(c, '!' | '{' | '}')
            && chars.get(i + 1).is_none_or(|&d| matches!(d, ' ' | '\t' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>'))
        {
            tokens.push(Tok::Op(c.to_string()));
            i += 1;
            continue;
        }
        if c == '<' {
            if i + 1 < n && chars[i + 1] == '&' {
                tokens.push(Tok::Op("<&".into()));
                i += 2;
                continue;
            }
            if i + 1 < n && chars[i + 1] == '>' {
                tokens.push(Tok::Op("<>".into()));
                i += 2;
                continue;
            }
            if i + 1 < n && chars[i + 1] == '<' {
                // here-doc: emit `<<`, a delimiter word, then a HereDoc token with the body
                tokens.push(Tok::Op("<<".into()));
                i += 2;
                // `<<-` strips leading tabs from body lines and the delimiter.
                let strip_tabs = i < n && chars[i] == '-';
                if strip_tabs {
                    i += 1;
                }
                while i < n && (chars[i] == ' ' || chars[i] == '\t') {
                    i += 1;
                }
                let mut delim_raw = String::new();
                while i < n && !matches!(chars[i], '\n' | ' ' | '\t' | ';' | '&' | '|' | '<' | '>' | ')') {
                    delim_raw.push(chars[i]);
                    i += 1;
                }
                // The word keeps its quotes so the parser can tell `<<'EOF'`
                // (literal body) from `<<EOF` (expanded body).
                let delim = here_doc_delimiter(&delim_raw);
                tokens.push(Tok::Word(Word {
                    raw: delim_raw,
                    quoted: QuoteKind::Unquoted,
                }));
                // The body starts after the next unquoted newline; several
                // here-docs on one line are read in order (POSIX 2.7.4).
                tokens.push(Tok::HereDoc(String::new()));
                pending_here_docs.push((tokens.len() - 1, delim, strip_tabs));
                continue;
            }
            tokens.push(Tok::Op("<".into()));
            i += 1;
            continue;
        }
        if c == '>' {
            if i + 1 < n && chars[i + 1] == '&' {
                tokens.push(Tok::Op(">&".into()));
                i += 2;
                continue;
            }
            if i + 1 < n && chars[i + 1] == '>' {
                tokens.push(Tok::Op(">>".into()));
                i += 2;
                continue;
            }
            if i + 1 < n && chars[i + 1] == '|' {
                tokens.push(Tok::Op(">|".into()));
                i += 2;
                continue;
            }
            tokens.push(Tok::Op(">".into()));
            i += 1;
            continue;
        }
        // word scanning
        let start = i;
        let mut raw = String::new();
        let full_start = chars[i] == '"' || chars[i] == '\'';
        let mut quote: Option<QuoteKind> = if full_start {
            Some(if chars[i] == '"' { QuoteKind::Double } else { QuoteKind::Single })
        } else {
            None
        };
        if full_start {
            raw.push(chars[i]);
            i += 1;
        }
        let mut mixed = false;
        let mut unclosed = false;
        while i < n {
            let ch = chars[i];
            if quote == Some(QuoteKind::Single) {
                if ch == '\'' {
                    raw.push(ch);
                    quote = None;
                    i += 1;
                    continue;
                }
                raw.push(ch);
                i += 1;
                continue;
            }
            if quote == Some(QuoteKind::Double) {
                if (ch == '$' && matches!(chars.get(i + 1), Some('(' | '{'))) || ch == '`' {
                    let end = subst_end(&chars, i, true).unwrap_or_else(|| {
                        unclosed = true;
                        n
                    });
                    raw.extend(&chars[i..end]);
                    i = end;
                    continue;
                }
                if ch == '"' {
                    raw.push(ch);
                    quote = None;
                    i += 1;
                    continue;
                }
                if ch == '\\' && i + 1 < n {
                    let next = chars[i + 1];
                    if next == '\n' {
                        i += 2; // line continuation
                        continue;
                    }
                    if next == '$' || next == '"' || next == '\\' || next == '`' {
                        raw.push(ch);
                        raw.push(next);
                        i += 2;
                        continue;
                    }
                }
                raw.push(ch);
                i += 1;
                continue;
            }
            // `$'...'`: `\'` and `\c'` do not end it.
            if ch == '$' && chars.get(i + 1) == Some(&'\'') {
                if let Some(end) = dollar_quote_end(&chars, i) {
                    raw.extend(&chars[i..end]);
                    i = end;
                    mixed = true;
                    continue;
                }
                open = true;
                quote = Some(QuoteKind::Single);
                raw.extend(&chars[i..n]);
                i = n;
                break;
            }
            // unquoted mode: substitutions are scanned before delimiters so
            // spaces and operators inside `$(...)` stay part of the word.
            if (ch == '$' && matches!(chars.get(i + 1), Some('(' | '{'))) || ch == '`' {
                let end = subst_end(&chars, i, false).unwrap_or_else(|| {
                    unclosed = true;
                    n
                });
                raw.extend(&chars[i..end]);
                i = end;
                mixed = true;
                continue;
            }
            if ch == ' ' || ch == '\t' || ch == '\n' {
                break;
            }
            if ch == '\\' && i + 1 < n {
                if chars[i + 1] != '\n' {
                    raw.push(ch);
                    raw.push(chars[i + 1]);
                } else {
                    open |= i + 2 == n;
                }
                i += 2; // `\<newline>` is a line continuation
                continue;
            }
            if ch == '"' || ch == '\'' {
                mixed = true;
                quote = Some(if ch == '"' { QuoteKind::Double } else { QuoteKind::Single });
                raw.push(ch);
                i += 1;
                continue;
            }
            if ch == '(' && !raw.is_empty()
                && (is_array_prefix(&raw) || is_method_prefix(&raw) || is_glob_prefix(&raw))
            {
                if let Some((end, inner)) = scan_paren_group(&chars, i) {
                    raw.push('(');
                    raw.push_str(&inner);
                    raw.push(')');
                    i = end;
                    mixed = true;
                    continue;
                }
            }
            if ch == ';' || ch == '&' || ch == '|' || ch == '(' || ch == ')' || ch == '<' || ch == '>' {
                break;
            }
            raw.push(ch);
            i += 1;
        }
        if unclosed {
            tokens.push(Tok::Error("unterminated substitution".into()));
            break;
        }
        if quote.is_some() {
            tokens.push(Tok::Error("unterminated quote".into()));
            break;
        }
        let quote_count = raw.chars().filter(|c| *c == '"' || *c == '\'').count();
        let q = if chars[start] == '"' { '"' } else { '\'' };
        let ends_with_quote = full_start && raw.ends_with(q);
        let kind = if full_start && quote_count == 2 && !mixed && ends_with_quote {
            match chars[start] {
                '"' => QuoteKind::Double,
                '\'' => QuoteKind::Single,
                _ => QuoteKind::Unquoted,
            }
        } else if quote_count == 0 && !mixed {
            QuoteKind::Unquoted
        } else {
            QuoteKind::Mixed
        };
        if raw.is_empty() {
            continue;
        }
        if kind == QuoteKind::Unquoted && is_digit(&raw) && i < n && (chars[i] == '<' || chars[i] == '>') {
            tokens.push(Tok::IoNumber(raw));
            continue;
        }
        tokens.push(Tok::Word(Word { raw, quoted: kind }));
    }
    starts.resize(tokens.len(), tok_start);
    ends.resize(tokens.len(), i.min(n));
    open |= !pending_here_docs.is_empty();
    let (mut line, mut at) = (first_line, 0);
    let lines = starts
        .iter()
        .map(|&s| {
            line += chars[at..s].iter().filter(|&&c| c == '\n').count() as u32;
            at = s;
            line
        })
        .collect();
    let spans = starts.into_iter().zip(ends).collect();
    (tokens, lines, open, spans)
}

#[derive(Debug, Clone)]
pub struct Parser {
    tokens: Vec<Tok>,
    /// Source line of each token.
    lines: Vec<u32>,
    pos: usize,
    aliases: HashMap<String, String>,
    /// Tokens produced by an alias, as (alias name, end index): the alias is
    /// not expanded again inside its own expansion.
    alias_regions: Vec<(String, usize)>,
    /// Token indices immediately following aliases whose values ended in a
    /// blank (`' '` or `'\t'`); checked for alias expansion when reached.
    alias_next: Vec<usize>,
    /// The parser looked past the last token (see `needs_more`).
    eof_seen: std::cell::Cell<bool>,
}

impl Parser {
    pub fn new(tokens: Vec<Tok>, lines: Vec<u32>) -> Self {
        Parser {
            tokens,
            lines,
            pos: 0,
            aliases: HashMap::default(),
            alias_regions: Vec::new(),
            alias_next: Vec::new(),
            eof_seen: Default::default(),
        }
    }

    /// Aliases to substitute from here on (callers update them between lines).
    pub fn set_aliases(&mut self, aliases: &HashMap<String, String>) {
        if self.aliases.is_empty() && aliases.is_empty() {
            return;
        }
        self.aliases.clone_from(aliases);
    }

    /// Parse the commands on the next line (a compound command may span
    /// several lines). `None` at end of input.
    pub fn parse_next_line(&mut self) -> Result<Option<Vec<Stmt>>, ParseError> {
        self.eof_seen.set(false);
        self.skip_nl();
        self.expand_aliases_at_cmd();
        self.reject_bare_separator()?;
        if self.peek().is_none() {
            return Ok(None);
        }
        let mut stmts = Vec::new();
        loop {
            stmts.push(self.parse_list_item()?);
            if self.peek_op(";") {
                self.next();
            }
            self.expand_aliases_at_cmd();
            match self.peek() {
                None => break,
                Some(Tok::Nl) => {
                    self.next();
                    break;
                }
                _ => {}
            }
        }
        Ok(Some(stmts))
    }

    /// POSIX 2.3.1: replace an alias name at the cursor with the tokens of
    /// its value. Returns true when a substitution happened.
    fn expand_alias_here(&mut self) -> bool {
        let Some(Tok::Word(w)) = self.tokens.get(self.pos) else { return false };
        if w.quoted != QuoteKind::Unquoted {
            return false;
        }
        let Some(value) = self.aliases.get(&w.raw).cloned() else { return false };
        let pos = self.pos;
        self.alias_regions.retain(|(_, end)| *end > pos);
        if self.alias_regions.iter().any(|(name, _)| *name == w.raw) {
            return false;
        }
        let name = w.raw.clone();
        let mut replacement = token_stream(&value);
        while matches!(replacement.last(), Some(Tok::Nl)) && !value.ends_with('\n') {
            replacement.pop();
        }
        let len = replacement.len();
        let line = self.line();
        self.tokens.splice(pos..pos + 1, replacement);
        self.lines.splice(pos..pos + 1, std::iter::repeat_n(line, len));
        for (_, end) in &mut self.alias_regions {
            *end = *end + len - 1;
        }
        for next in &mut self.alias_next {
            if *next > pos {
                *next = *next + len - 1;
            }
        }
        self.alias_regions.push((name, pos + len));
        if value.ends_with([' ', '\t']) && !self.alias_next.contains(&(pos + len)) {
            self.alias_next.push(pos + len);
        }
        true
    }

    fn expand_aliases_at_cmd(&mut self) {
        self.alias_next.retain(|&p| p > self.pos);
        while self.expand_alias_here() {}
        self.alias_next.retain(|&p| p > self.pos);
    }

    fn expand_alias_next(&mut self) {
        if self.alias_next.contains(&self.pos) {
            self.expand_aliases_at_cmd();
        }
    }

    /// Line of the token at the cursor (the last line at end of input).
    fn line(&self) -> u32 {
        self.lines.get(self.pos).or(self.lines.last()).copied().unwrap_or(0)
    }

    fn peek(&self) -> Option<&Tok> {
        self.peek_at(0)
    }

    fn peek_at(&self, i: usize) -> Option<&Tok> {
        let tok = self.tokens.get(self.pos + i);
        if tok.is_none() {
            self.eof_seen.set(true);
        }
        tok
    }

    fn next(&mut self) -> Option<Tok> {
        if self.pos >= self.tokens.len() {
            self.eof_seen.set(true);
            return None;
        }
        let tok = self.tokens[self.pos].clone();
        self.pos += 1;
        Some(tok)
    }

    fn peek_op_at(&self, i: usize, expected: &str) -> bool {
        matches!(self.peek_at(i), Some(Tok::Op(o)) if o == expected)
    }

    fn peek_op(&self, expected: &str) -> bool {
        matches!(self.peek(), Some(Tok::Op(o)) if o == expected)
    }

    fn expect_op(&mut self, expected: &str) -> Result<(), ParseError> {
        match self.next() {
            Some(Tok::Op(o)) => {
                if o == expected {
                    Ok(())
                } else {
                    Err(ParseError::new(format!("expected operator '{}', got '{}'", expected, o)))
                }
            },
            Some(Tok::Word(w)) => Err(ParseError::new(format!("expected operator '{}', got word '{}'", expected, w.raw))),
            _ => Err(ParseError::new(format!("expected operator '{}'", expected))),
        }
    }

    fn expect_word(&mut self, expected: &str) -> Result<(), ParseError> {
        match self.next() {
            Some(Tok::Word(w)) => {
                if w.raw == expected {
                    Ok(())
                } else {
                    Err(ParseError::new(format!("expected '{}', got '{}'", expected, w.raw)))
                }
            },
            _ => Err(ParseError::new(format!("expected '{}'", expected))),
        }
    }

    /// A `;` or `&` where a command should start is a syntax error.
    fn reject_bare_separator(&mut self) -> Result<(), ParseError> {
        match self.peek() {
            Some(Tok::Op(op)) if op == ";" || op == "&" => Err(ParseError::new(format!("syntax error near unexpected '{}'", op))),
            _ => Ok(()),
        }
    }

    fn consume_terminators(&mut self) {
        // Consume list separators only. `&&` / `||` belong to an AND-OR list
        // and are handled by parse_and_or before reaching this point.
        loop {
            match self.peek() {
                Some(Tok::Nl) => self.pos += 1,
                Some(Tok::Op(op)) if op == ";" || op == "&" => self.pos += 1,
                _ => break,
            }
        }
    }

    fn skip_nl(&mut self) {
        while matches!(self.peek(), Some(Tok::Nl)) {
            self.pos += 1;
        }
    }

    fn parse_program(&mut self) -> Result<Program, ParseError> {
        let mut stmts: Vec<Stmt> = Vec::new();
        loop {
            self.skip_nl();
            self.expand_aliases_at_cmd();
            self.reject_bare_separator()?;
            if self.peek().is_none() {
                break;
            }
            let stmt = self.parse_list_item()?;
            stmts.push(stmt);
            self.consume_terminators();
            if self.peek().is_none() {
                break;
            }
        }
        Ok(Program { stmts })
    }

    fn parse_stmt(&mut self) -> Result<Stmt, ParseError> {
        self.expand_aliases_at_cmd();
        let compound = match self.peek() {
            Some(Tok::Op(op)) => op == "{" || op == "(",
            Some(Tok::Word(w)) => matches!(w.raw.as_str(), "if" | "while" | "until" | "for" | "case"),
            _ => false,
        };
        let stmt = self.parse_stmt_inner()?;
        if !compound {
            return Ok(stmt);
        }
        let redirects = self.parse_trailing_redirects()?;
        self.expand_alias_next();
        // Only redirections may follow a compound command: `(a) b` and
        // `(a) if` are errors, but `(a) fi` closes an enclosing `if`.
        if let Some(Tok::Word(w)) = self.peek() {
            if !matches!(w.raw.as_str(), "then" | "else" | "elif" | "fi" | "do" | "done" | "esac") {
                return Err(ParseError::new(format!("syntax error near unexpected word '{}'", w.raw)));
            }
        }
        if redirects.is_empty() {
            return Ok(stmt);
        }
        Ok(Stmt::Redirected { body: Box::new(stmt), redirects })
    }

    fn parse_stmt_inner(&mut self) -> Result<Stmt, ParseError> {
        match self.peek().cloned() {
            Some(Tok::Op(op)) if op == "{" => self.parse_braced(),
            // Redirects may come before the command name: `>out echo hi`.
            Some(Tok::Op(op)) if matches!(op.as_str(), ">" | ">>" | "<" | ">&" | "<&" | "<<" | ">|" | "<>" | "&>" | "&>>") => {
                self.parse_simple()
            }
            Some(Tok::Op(op)) if op == "(" => {
                self.next();
                let body = self.parse_body(&[], &[")"])?;
                self.expect_op(")")?;
                if body.is_empty() {
                    return Err(ParseError::new("empty grouped command"));
                }
                Ok(Stmt::Group(body))
            },
            Some(Tok::Op(op)) if op == ")" => Err(ParseError::new("unexpected ')'")),
            Some(Tok::Op(op)) if op == "}" => Err(ParseError::new("unexpected '}'")),
            Some(Tok::Word(w)) if w.raw == "if" => {
                self.next();
                self.parse_if()
            },
            Some(Tok::Word(w)) if w.raw == "while" => {
                self.next();
                self.parse_while(false)
            },
            Some(Tok::Word(w)) if w.raw == "until" => {
                self.next();
                self.parse_while(true)
            },
            Some(Tok::Word(w)) if w.raw == "for" => {
                self.next();
                self.parse_for()
            },
            Some(Tok::Word(w)) if w.raw == "case" => {
                self.next();
                self.parse_case()
            },
            Some(Tok::Word(w)) if w.raw == "function" => Err(ParseError::new(
                "unsupported 'function' keyword (use 'name()')",
            )),
            Some(Tok::Word(w)) => {
                let name = w.raw.clone();
                if !is_reserved(name.as_str())
                    && self.peek_op_at(1, "(")
                    && self.peek_op_at(2, ")")
                {
                    // POSIX `fname` is a NAME: `foo-bar()` and `$f()` are errors.
                    if !valid_name(&name) {
                        return Err(ParseError::new(format!("bad function name '{}'", name)));
                    }
                    self.next(); // consume name
                    self.next(); // consume '('
                    self.next(); // consume ')'
                    self.skip_nl();
                    self.expand_alias_next();
                    // The body is any compound command; `{ }` here is a plain
                    // list, not the strict block of spec §7.
                    let mut body = if self.peek_op("{") {
                        self.next();
                        let body = self.parse_body(&[], &["}"])?;
                        self.expect_op("}")?;
                        body
                    } else {
                        vec![self.parse_stmt_inner()?]
                    };
                    // Redirects after the body apply on every call.
                    let redirects = self.parse_trailing_redirects()?;
                    if !redirects.is_empty() {
                        body = vec![Stmt::Redirected { body: Box::new(Stmt::Block(body)), redirects }];
                    }
                    return Ok(Stmt::FunctionDef { name, body });
                }
                self.parse_simple()
            },
            Some(Tok::IoNumber(_)) => self.parse_simple(),
            _ => Err(ParseError::new("unexpected token at statement start")),
        }
    }

    /// `{ body } [catch [var] { handler }] [always { cleanup }]`.
    /// `catch`/`always` must touch the closing `}` with no newline or `;`.
    fn parse_braced(&mut self) -> Result<Stmt, ParseError> {
        self.next(); // consume '{'
        let body = self.parse_body(&[], &["}"])?;
        self.expect_op("}")?;
        self.expand_alias_next();

        let mut catch = None;
        if matches!(self.peek(), Some(Tok::Word(w)) if w.raw == "catch") {
            self.next();
            self.expand_alias_next();
            let var = match self.peek().cloned() {
                Some(Tok::Op(op)) if op == "{" => None,
                Some(Tok::Word(w)) => {
                    self.next();
                    self.expand_alias_next();
                    Some(w.raw)
                }
                other => return Err(ParseError::new(format!("expected catch body, got {:?}", other))),
            };
            self.expect_op("{")?;
            let catch_body = self.parse_body(&[], &["}"])?;
            self.expect_op("}")?;
            self.expand_alias_next();
            catch = Some(CatchClause { var, body: catch_body });
        }

        let mut always = None;
        if matches!(self.peek(), Some(Tok::Word(w)) if w.raw == "always") {
            self.next();
            self.expand_alias_next();
            self.expect_op("{")?;
            always = Some(self.parse_body(&[], &["}"])?);
            self.expect_op("}")?;
            self.expand_alias_next();
        }
        Ok(Stmt::Braced { body, catch, always })
    }

    /// `[!] command [| command]...`; `!` negates the whole pipeline.
    fn parse_pipeline(&mut self) -> Result<Stmt, ParseError> {
        if self.peek_op("!") {
            self.next();
            let inner = self.parse_pipeline()?;
            return Ok(Stmt::Not(Box::new(inner)));
        }
        let mut stages = vec![self.parse_stmt()?];
        while self.peek_op("|") {
            self.next();
            self.skip_nl();
            stages.push(self.parse_stmt()?);
        }
        if stages.len() == 1 {
            return Ok(stages.pop().unwrap());
        }
        Ok(Stmt::Pipeline(stages))
    }

    /// An AND-OR list, run asynchronously when followed by `&`.
    fn parse_list_item(&mut self) -> Result<Stmt, ParseError> {
        let stmt = self.parse_and_or()?;
        if self.peek_op("&") {
            self.next();
            return Ok(Stmt::Background(Box::new(stmt)));
        }
        Ok(stmt)
    }

    fn parse_and_or(&mut self) -> Result<Stmt, ParseError> {
        let mut left = self.parse_pipeline()?;
        while self.peek_op("&&") || self.peek_op("||") {
            let op = if self.next() == Some(Tok::Op("&&".into())) {
                AndOrOp::And
            } else {
                AndOrOp::Or
            };
            self.skip_nl();
            let right = self.parse_pipeline()?;
            left = Stmt::AndOr { left: Box::new(left), op, right: Box::new(right) };
        }
        Ok(left)
    }

    fn parse_body(&mut self, stop_words: &[&str], stop_ops: &[&str]) -> Result<Vec<Stmt>, ParseError> {
        let mut body: Vec<Stmt> = Vec::new();
        loop {
            self.skip_nl();
            self.expand_aliases_at_cmd();
            self.reject_bare_separator()?;
            if self.peek().is_none() {
                break;
            }
            if let Some(Tok::Op(o)) = self.peek() {
                if stop_ops.contains(&o.as_str()) {
                    break;
                }
            }
            if let Some(Tok::Word(w)) = self.peek() {
                if stop_words.contains(&w.raw.as_str()) {
                    break;
                }
            }
            let stmt = self.parse_list_item()?;
            body.push(stmt);
            self.consume_terminators();
        }
        Ok(body)
    }

    fn parse_if(&mut self) -> Result<Stmt, ParseError> {
        // 'if' already consumed by caller
        let cond = self.parse_body(&["then", "elif", "else", "fi"], &[])?;
        self.consume_terminators();
        self.expand_alias_next();
        self.expect_word("then")?;
        let then_body = self.parse_body(&["elif", "else", "fi"], &[])?;
        let mut elif: Vec<(Vec<Stmt>, Vec<Stmt>)> = Vec::new();
        let mut else_body: Option<Vec<Stmt>> = None;
        loop {
            self.expand_alias_next();
            if matches!(self.peek(), Some(Tok::Word(w)) if w.raw == "elif") {
                self.next();
                let cond2 = self.parse_body(&["then", "elif", "else", "fi"], &[])?;
                self.expand_alias_next();
                self.expect_word("then")?;
                let body2 = self.parse_body(&["elif", "else", "fi"], &[])?;
                elif.push((cond2, body2));
                continue;
            }
            if matches!(self.peek(), Some(Tok::Word(w)) if w.raw == "else") {
                self.next();
                else_body = Some(self.parse_body(&["fi"], &[])?);
                break;
            }
            break;
        }
        self.expand_alias_next();
        self.expect_word("fi")?;
        Ok(Stmt::If { cond, then_body, elif, else_body })
    }

    fn parse_while(&mut self, until: bool) -> Result<Stmt, ParseError> {
        let cond = self.parse_body(&["do"], &[])?;
        self.consume_terminators();
        self.expand_alias_next();
        self.expect_word("do")?;
        let body = self.parse_body(&["done"], &[])?;
        self.expand_alias_next();
        self.expect_word("done")?;
        Ok(Stmt::While { cond: Some(cond), body, until })
    }

    fn parse_for(&mut self) -> Result<Stmt, ParseError> {
        // 'for' already consumed
        let line = self.line();
        self.expand_alias_next();
        let var = match self.next() {
            Some(Tok::Word(w)) if valid_name(&w.raw) => w.raw,
            Some(Tok::Word(w)) => return Err(ParseError::new(format!("bad for loop variable '{}'", w.raw))),
            _ => return Err(ParseError::new("expected variable after 'for'")),
        };
        // `in` may come after newlines; the list runs to `;` or a newline,
        // and `do` in it is an ordinary word (POSIX 2.4).
        let saved_pos = self.pos;
        let saved_next = self.alias_next.clone();
        if self.alias_next.contains(&self.pos) {
            self.skip_nl();
            self.expand_aliases_at_cmd();
        } else {
            self.skip_nl();
        }
        let list = if matches!(self.peek(), Some(Tok::Word(w)) if w.raw == "in") {
            self.next();
            let mut list_words: Vec<Word> = Vec::new();
            loop {
                self.expand_alias_next();
                let Some(Tok::Word(w)) = self.peek().cloned() else { break };
                if is_unquoted_array_open(&w.raw) {
                    return Err(ParseError::new(format!(
                        "syntax error near unexpected token in '{}'",
                        w.raw
                    )));
                }
                list_words.push(w);
                self.next();
            }
            Some(list_words)
        } else {
            self.pos = saved_pos;
            self.alias_next = saved_next;
            None
        };
        // the list may be followed by a `;` before `do`
        self.consume_terminators();
        self.expand_alias_next();
        if matches!(self.peek(), Some(Tok::Word(w)) if w.raw != "do") {
            self.expand_aliases_at_cmd();
        }
        self.expect_word("do")?;
        let body = self.parse_body(&["done"], &[])?;
        self.expand_alias_next();
        self.expect_word("done")?;
        Ok(Stmt::For { var, list, body, line })
    }

    fn parse_case(&mut self) -> Result<Stmt, ParseError> {
        // 'case' already consumed
        let line = self.line();
        self.expand_alias_next();
        let word = match self.next() {
            Some(Tok::Word(w)) => {
                if is_unquoted_array_open(&w.raw) {
                    return Err(ParseError::new(format!(
                        "syntax error near unexpected token in '{}'",
                        w.raw
                    )));
                }
                w
            }
            _ => return Err(ParseError::new("expected case word")),
        };
        self.skip_nl();
        self.expand_alias_next();
        self.expect_word("in")?;
        let mut items: Vec<CaseItem> = Vec::new();
        loop {
            self.skip_nl();
            self.expand_alias_next();
            if matches!(self.peek(), Some(Tok::Word(w)) if w.raw == "esac") {
                self.next();
                break;
            }
            if self.peek().is_none() {
                return Err(ParseError::new("expected esac"));
            }
            // `(pattern)` is allowed as well as `pattern)`.
            if self.peek_op("(") {
                self.next();
                self.expand_alias_next();
            }
            let mut patterns = Vec::new();
            loop {
                self.expand_alias_next();
                let Some(Tok::Word(w)) = self.peek().cloned() else {
                    return Err(ParseError::new("expected case pattern"));
                };
                if is_unquoted_array_open(&w.raw) {
                    return Err(ParseError::new(format!(
                        "syntax error near unexpected token in '{}'",
                        w.raw
                    )));
                }
                self.next();
                patterns.push(w);
                if !self.peek_op("|") {
                    break;
                }
                self.next();
            }
            self.expect_op(")")?;
            let body = self.parse_body(&["esac"], &[";;", ";&"])?;
            let fallthrough = self.peek_op(";&");
            if fallthrough || self.peek_op(";;") {
                self.next();
            } else {
                self.expand_alias_next();
                if !matches!(self.peek(), Some(Tok::Word(w)) if w.raw == "esac") {
                    return Err(ParseError::new("expected ';;' before the next case item"));
                }
            }
            items.push(CaseItem { patterns, body, fallthrough });
        }
        Ok(Stmt::Case { word, items, line })
    }

    fn parse_simple(&mut self) -> Result<Stmt, ParseError> {
        let simple = self.parse_simple_nopipe()?;
        if simple.words.is_empty() && simple.redirects.is_empty() {
            return Err(ParseError::new(match self.peek() {
                Some(Tok::Word(w)) => format!("syntax error near unexpected word '{}'", w.raw),
                _ => "empty command".to_string(),
            }));
        }
        // `echo (42)`: a `(` after the words is not a new command.
        if !simple.words.is_empty() && self.peek_op("(") {
            return Err(ParseError::new("syntax error near unexpected token '('"));
        }
        Ok(Stmt::Simple(simple))
    }

    fn parse_simple_nopipe(&mut self) -> Result<SimpleCommand, ParseError> {
        let line = self.line();
        let mut words: Vec<Word> = Vec::new();
        let mut redirects: Vec<Redirect> = Vec::new();
        loop {
            // Alias substitution: the command name (after any assignments), and
            // the word after an alias whose value ends in a blank.
            let at_name = words.iter().all(|w| looks_like_assignment(&w.raw) && !is_unquoted_array_open(&w.raw));
            if (at_name || self.alias_next.contains(&self.pos)) && self.expand_alias_here() {
                continue;
            }
            self.alias_next.retain(|&p| p > self.pos);
            if let Some(Tok::Word(w)) = self.peek().cloned() {
                // Reserved words are recognised only as the first word of a
                // command; after a name or a redirect (`>f for`) they are
                // ordinary words (POSIX 2.4).
                if words.is_empty() && redirects.is_empty() && is_reserved(w.raw.as_str()) {
                    break;
                }
                words.push(w);
                self.next();
                continue;
            }
            // After the command name, standalone `{`, `}` and `!` are arguments
            // (`echo }`); only `;`, `&`, `|` or a newline end a command.
            if !words.is_empty() {
                if let Some(Tok::Op(op)) = self.peek() {
                    if matches!(op.as_str(), "{" | "}" | "!") {
                        words.push(Word { raw: op.clone(), quoted: QuoteKind::Unquoted });
                        self.next();
                        continue;
                    }
                }
            }
            match self.parse_redirect()? {
                Some(r) => redirects.push(r),
                None => break,
            }
        }
        if words.iter().any(|w| is_unquoted_array_open(&w.raw)) {
            for w in &words {
                if is_unquoted_array_open(&w.raw) {
                    validate_array_literal(&w.raw)?;
                }
            }
            let cmd_idx = words
                .iter()
                .position(|w| !looks_like_assignment(&w.raw) || is_unquoted_array_open(&w.raw));
            let ok = match cmd_idx {
                Some(i) if is_unquoted_array_open(&words[i].raw) => i == 0 && words.len() == 1 && redirects.is_empty(),
                Some(i) => matches!(words[i].raw.as_str(), "local" | "readonly" | "export"),
                None => false,
            };
            if !ok {
                return Err(ParseError::new("syntax error near unexpected array literal"));
            }
        }
        Ok(SimpleCommand { words, redirects, line })
    }

    /// Redirects written after a compound command (`done <f`, `fi >out`).
    fn parse_trailing_redirects(&mut self) -> Result<Vec<Redirect>, ParseError> {
        let mut redirects = Vec::new();
        while let Some(r) = self.parse_redirect()? {
            redirects.push(r);
        }
        Ok(redirects)
    }

    /// One redirect at the cursor, or `None` when the next token is not one.
    fn parse_redirect(&mut self) -> Result<Option<Redirect>, ParseError> {
        // The tokenizer only emits IoNumber when the digits touch `<`/`>`,
        // so `echo 5 > f` keeps `5` as an argument.
        let descriptor = match self.peek().cloned() {
            Some(Tok::IoNumber(num)) => {
                let d = num
                    .parse::<u8>()
                    .map_err(|_| ParseError::new(format!("bad file descriptor '{}'", num)))?;
                self.next();
                Some(d)
            }
            _ => None,
        };
        let op = match self.peek().cloned() {
            Some(Tok::Op(op)) if matches!(op.as_str(), ">" | ">>" | "<" | ">&" | "<&" | "<<" | ">|" | "<>" | "&>" | "&>>") => op,
            _ if descriptor.is_some() => return Err(ParseError::new("redirect requires operator")),
            _ => return Ok(None),
        };
        self.next();
        let Some(Tok::Word(target)) = self.peek().cloned() else {
            return Err(ParseError::new(if op == "<<" {
                "'<<' requires a delimiter word"
            } else {
                "redirect requires target"
            }));
        };
        self.next();
        if op != "<<" {
            return Ok(Some(Redirect {
                descriptor,
                op: redirect_op_of(&op),
                target: RedirectTarget::Word(target),
            }));
        }
        let body = match self.peek().cloned() {
            Some(Tok::HereDoc(body)) => {
                self.next();
                body
            }
            _ => String::new(),
        };
        // A quoted delimiter (`<<'EOF'`, `<<"EOF"`, `<<\EOF`) keeps the body literal.
        let expand = !target.raw.contains(['\'', '"', '\\']);
        Ok(Some(Redirect {
            descriptor,
            op: RedirectOp::InputHereDoc,
            target: RedirectTarget::HereDoc { delim: here_doc_delimiter(&target.raw), body, expand },
        }))
    }
}

/// Parse a script source into a Program.
pub fn parse(src: &str) -> Result<Program, ParseError> {
    let (tokens, lines) = token_lines(src, 1);
    if let Some(Tok::Error(msg)) = tokens.iter().find(|t| matches!(t, Tok::Error(_))) {
        return Err(ParseError::new(msg.clone()));
    }
    let mut parser = Parser::new(tokens, lines);
    parser.parse_program()
}

/// The operator of the `${` body starting at `i` (its first one or two
/// characters after the parameter), or "" when there is none.
pub fn brace_operator(chars: &[char], i: usize) -> String {
    let at = |k: usize| chars.get(k).copied().unwrap_or('}');
    let mut k = i;
    if at(k).is_ascii_alphabetic() || at(k) == '_' {
        while at(k).is_ascii_alphanumeric() || at(k) == '_' {
            k += 1;
        }
    } else if at(k).is_ascii_digit() {
        while at(k).is_ascii_digit() {
            k += 1;
        }
    } else if "@*#?-$!".contains(at(k)) {
        k += 1;
    } else {
        return String::new();
    }
    if at(k) == '[' {
        while k < chars.len() && at(k) != ']' {
            k += 1;
        }
        k += 1;
    }
    [at(k), at(k + 1)].iter().take_while(|c| **c != '}').collect()
}

/// Whether the `${` body starting at `i` uses `#`, `##`, `%` or `%%`.
fn pattern_operator(chars: &[char], i: usize) -> bool {
    brace_operator(chars, i).starts_with(['#', '%'])
}

/// End (exclusive) of the substitution starting at `start`: `$(...)`,
/// `$((...))`, `${...}` or a backquoted command. Quotes, escapes and nested
/// substitutions inside are skipped, so `"$(echo ")")"` stays one word.
/// `in_dq`: the substitution is inside double quotes, where single quotes
/// in `${...}` quote only in the word of `#` `##` `%` `%%` (as in dash).
pub fn subst_end(chars: &[char], start: usize, in_dq: bool) -> Option<usize> {
    let n = chars.len();
    if chars[start] == '`' {
        let mut i = start + 1;
        while i < n {
            match chars[i] {
                '\\' => i += 2,
                '`' => return Some(i + 1),
                _ => i += 1,
            }
        }
        return None;
    }
    let open = *chars.get(start + 1)?;
    let close = if open == '(' { ')' } else { '}' };
    // POSIX 2.6.2: the closing brace is found skipping quoted strings.
    let single_quotes = open == '(' || !in_dq || pattern_operator(chars, start + 2);
    // A command substitution starts a new quoting context.
    let nested_dq = in_dq && open == '{';
    let mut depth = 1;
    let mut i = start + 2;
    // Inside `$( case x in a) ...; esac )` the pattern `)` does not close the
    // substitution: remember the depth at which each `case` started.
    let mut cases: Vec<i32> = Vec::new();
    let mut word = String::new();
    while i < n {
        if open == '(' {
            if chars[i].is_ascii_alphanumeric() || chars[i] == '_' {
                word.push(chars[i]);
            } else {
                match word.as_str() {
                    "case" => cases.push(depth),
                    "esac" => {
                        cases.pop();
                    }
                    _ => {}
                }
                word.clear();
            }
        }
        match chars[i] {
            ')' if open == '(' && cases.last() == Some(&depth) => {}
            '\\' => {
                i += 2;
                continue;
            }
            '$' if chars.get(i + 1) == Some(&'\'') && single_quotes => {
                i = dollar_quote_end(chars, i)?;
                continue;
            }
            '\'' if single_quotes => {
                i += 1;
                while i < n && chars[i] != '\'' {
                    i += 1;
                }
            }
            '"' => {
                i += 1;
                while i < n && chars[i] != '"' {
                    if chars[i] == '\\' {
                        i += 2;
                    } else if (chars[i] == '$' && matches!(chars.get(i + 1), Some('(' | '{'))) || chars[i] == '`' {
                        i = subst_end(chars, i, true)?;
                    } else {
                        i += 1;
                    }
                }
            }
            '$' if matches!(chars.get(i + 1), Some('(' | '{')) => {
                i = subst_end(chars, i, nested_dq)?;
                continue;
            }
            '`' => {
                i = subst_end(chars, i, false)?;
                continue;
            }
            c if c == open => depth += 1,
            c if c == close => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// `name=...` with a valid name: an assignment word before the command name.
fn looks_like_assignment(raw: &str) -> bool {
    raw.split_once('=').is_some_and(|(name, _)| valid_name(name))
}
