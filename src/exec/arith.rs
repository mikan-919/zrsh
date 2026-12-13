use super::*;

/// POSIX arithmetic: C integer operators by precedence, assignment
/// operators, `?:`, decimal/octal/hex constants. The text has already been
/// through parameter expansion and command substitution.
pub(super) struct Arith<'a> {
    pub(super) chars: Vec<char>,
    pub(super) pos: usize,
    pub(super) shell: &'a mut Shell,
    /// Nesting of variable values evaluated as expressions.
    pub(super) depth: u8,
    /// Parse only (short-circuited `&&`, `||`, or untaken `?:` branch).
    pub(super) no_eval: bool,
}

pub(super) type ArithResult = Result<i64, String>;

pub(super) const ARITH_BINARY: &[(&str, u8)] = &[
    ("||", 1), ("&&", 2), ("==", 6), ("!=", 6), ("<=", 7), (">=", 7), ("<<", 8), (">>", 8),
    ("**", 11),
    ("|", 3), ("^", 4), ("&", 5), ("<", 7), (">", 7), ("+", 9), ("-", 9), ("*", 10), ("/", 10), ("%", 10),
];

pub(super) const ARITH_ASSIGN: &[&str] = &["<<=", ">>=", "+=", "-=", "*=", "/=", "%=", "&=", "^=", "|=", "="];

pub(super) fn is_arith_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n')
}

impl Arith<'_> {
    pub(super) fn skip_ws(&mut self) {
        while self.chars.get(self.pos).is_some_and(|&c| is_arith_ws(c)) {
            self.pos += 1;
        }
    }

    pub(super) fn at(&mut self, s: &str) -> bool {
        self.skip_ws();
        s.chars().enumerate().all(|(k, c)| self.chars.get(self.pos + k) == Some(&c))
    }

    pub(super) fn name(&mut self) -> Option<String> {
        self.skip_ws();
        if !self.chars.get(self.pos).is_some_and(|&c| is_name_start(c)) {
            return None;
        }
        let start = self.pos;
        while self.chars.get(self.pos).is_some_and(|&c| is_name_char(c)) {
            self.pos += 1;
        }
        Some(self.chars[start..self.pos].iter().collect())
    }

    pub(super) fn set_var(&mut self, name: &str, v: i64) -> ArithResult {
        if self.no_eval {
            return Ok(v);
        }
        if self.shell.readonly.contains(name) {
            return Err(format!("{}: is read only", name));
        }
        self.shell.set_var(name, v.to_string());
        Ok(v)
    }

    pub(super) fn comma(&mut self) -> ArithResult {
        let mut v = self.assign()?;
        while self.at(",") {
            self.pos += 1;
            v = self.assign()?;
        }
        Ok(v)
    }

    pub(super) fn assign(&mut self) -> ArithResult {
        let start = self.pos;
        if let Some(name) = self.name() {
            self.skip_ws();
            let maybe_op = self.chars.get(self.pos).is_some_and(|c| "=+-*/%<>&^|".contains(*c));
            if let Some(op) = ARITH_ASSIGN.iter().filter(|_| maybe_op).find(|op| self.at(op) && !(**op == "=" && self.at("=="))) {
                self.pos += op.len();
                let rhs = self.assign()?;
                if self.no_eval {
                    return Ok(0);
                }
                let v = if *op == "=" { rhs } else { apply_binary(&op[..op.len() - 1], self.var(&name)?, rhs)? };
                return self.set_var(&name, v);
            }
        }
        self.pos = start;
        self.ternary()
    }

    pub(super) fn ternary(&mut self) -> ArithResult {
        let cond = self.binary(1)?;
        if !self.at("?") {
            return Ok(cond);
        }
        self.pos += 1;
        let saved = self.no_eval;
        self.no_eval = saved || cond == 0;
        let a = self.comma()?;
        if !self.at(":") {
            return Err("expected ':' in arithmetic".into());
        }
        self.pos += 1;
        self.no_eval = saved || cond != 0;
        let b = self.assign()?;
        self.no_eval = saved;
        Ok(if cond != 0 { a } else { b })
    }

    pub(super) fn binary(&mut self, min_prec: u8) -> ArithResult {
        let mut lhs = self.unary()?;
        loop {
            self.skip_ws();
            if !self.chars.get(self.pos).is_some_and(|c| "|&=!<>^+-*/%".contains(*c)) {
                return Ok(lhs);
            }
            let Some(&(op, prec)) = ARITH_BINARY.iter().find(|(op, _)| self.at(op)) else {
                return Ok(lhs);
            } ;
            // `a += 1` style operators belong to assign(), not here.
            if prec < min_prec || (op.len() == 1 && self.chars.get(self.pos + 1) == Some(&'=') && op != "<" && op != ">") {
                return Ok(lhs);
            }
            self.pos += op.len();
            let next_prec = if op == "**" { prec } else { prec + 1 };
            let skip_rhs = (op == "&&" && lhs == 0) || (op == "||" && lhs != 0);
            let saved = self.no_eval;
            self.no_eval |= skip_rhs;
            let rhs = self.binary(next_prec)?;
            self.no_eval = saved;
            if !self.no_eval {
                lhs = if skip_rhs { (lhs != 0) as i64 } else { apply_binary(op, lhs, rhs)? };
            }
        }
    }

    pub(super) fn unary(&mut self) -> ArithResult {
        self.skip_ws();
        if self.at("++") || self.at("--") {
            let delta = if self.at("++") { 1i64 } else { -1i64 };
            let saved = self.pos;
            self.pos += 2;
            if let Some(name) = self.name() {
                let v = self.var(&name)?.wrapping_add(delta);
                return self.set_var(&name, v);
            }
            self.pos = saved;
        }
        match self.chars.get(self.pos) {
            Some('-') => { self.pos += 1; Ok(self.unary()?.wrapping_neg()) }
            Some('+') => { self.pos += 1; self.unary() }
            Some('!') => { self.pos += 1; Ok((self.unary()? == 0) as i64) }
            Some('~') => { self.pos += 1; Ok(!self.unary()?) }
            _ => self.primary(),
        }
    }

    pub(super) fn primary(&mut self) -> ArithResult {
        if self.at("(") {
            self.pos += 1;
            let v = self.comma()?;
            if !self.at(")") {
                return Err("expected ')' in arithmetic".into());
            }
            self.pos += 1;
            return Ok(v);
        }
        if let Some(name) = self.name() {
            if self.at("++") || self.at("--") {
                let delta = if self.at("++") { 1i64 } else { -1i64 };
                self.pos += 2;
                let old = self.var(&name)?;
                self.set_var(&name, old.wrapping_add(delta))?;
                return Ok(old);
            }
            return self.var(&name);
        }
        let start = self.pos;
        while self.chars.get(self.pos).is_some_and(|&c| c.is_ascii_alphanumeric() || c == '#' || c == '_' || c == '@') {
            self.pos += 1;
        }
        let text: String = self.chars[start..self.pos].iter().collect();
        parse_arith_number(&text).ok_or_else(|| {
            if text.is_empty() { "arithmetic syntax error".to_string() } else { format!("{}: invalid number", text) }
        })
    }

    pub(super) fn var(&mut self, name: &str) -> ArithResult {
        if self.no_eval {
            return Ok(0);
        }
        let Some(v) = self.shell.var(name) else {
            // POSIX `set -u` covers names in arithmetic too (dash differs).
            return if self.shell.opts.nounset { Err(format!("{}: unbound variable", name)) } else { Ok(0) };
        };
        let t = v.trim_matches(is_arith_ws);
        if t.is_empty() {
            return Ok(0);
        }
        if let Some(n) = parse_arith_number(t) {
            return Ok(n);
        }
        // Like bash and ksh, a value that is not a number is evaluated as an
        // expression (`x=y y=3`: `$((x))` is 3). A value naming an unset
        // variable stays an error, as in dash.
        let bad = || format!("{}: invalid number '{}'", name, v);
        if self.depth >= 32 || (valid_name(t) && self.shell.var(t).is_none()) {
            return Err(bad());
        }
        eval_arith_nested(t, self.shell, self.depth + 1).map_err(|_| bad())
    }
}

/// An ISO C integer constant: decimal, octal (`0`) or hex (`0x`), with an
/// optional sign for variable values. Out-of-range values saturate, as with
/// dash's `strtoimax`.
pub(super) fn parse_arith_number(text: &str) -> Option<i64> {
    let (neg, t) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if let Some((base_str, digits)) = t.split_once('#') {
        if base_str.is_empty()
            || base_str.starts_with('0')
            || digits.is_empty()
            || !base_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let base: u64 = base_str.parse().ok()?;
        if !(2..=64).contains(&base) {
            return None;
        }
        let mut mag: u64 = 0;
        for c in digits.chars() {
            let d: u64 = match c {
                '0'..='9' => (c as u8 - b'0') as u64,
                'a'..='z' => (c as u8 - b'a' + 10) as u64,
                'A'..='Z' => {
                    if base <= 36 { (c as u8 - b'A' + 10) as u64 } else { (c as u8 - b'A' + 36) as u64 }
                }
                '@' => 62,
                '_' => 63,
                _ => return None,
            };
            if d >= base {
                return None;
            }
            mag = mag.saturating_mul(base).saturating_add(d);
        }
        return Some(match (neg, i64::try_from(mag)) {
            (false, Ok(n)) => n,
            (false, Err(_)) => i64::MAX,
            (true, Ok(n)) => -n,
            (true, Err(_)) => i64::MIN,
        });
    }
    let (digits, radix) = if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        (h, 16)
    } else if t.len() > 1 && t.starts_with('0') {
        (&t[1..], 8)
    } else {
        (t, 10)
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    let mag = u64::from_str_radix(digits, radix).unwrap_or(u64::MAX);
    Some(match (neg, i64::try_from(mag)) {
        (false, Ok(n)) => n,
        (false, Err(_)) => i64::MAX,
        (true, Ok(n)) => -n,
        (true, Err(_)) => i64::MIN,
    })
}

pub(super) fn apply_binary(op: &str, a: i64, b: i64) -> ArithResult {
    Ok(match op {
        "||" => (a != 0 || b != 0) as i64,
        "&&" => (a != 0 && b != 0) as i64,
        "|" => a | b,
        "^" => a ^ b,
        "&" => a & b,
        "==" => (a == b) as i64,
        "!=" => (a != b) as i64,
        "<" => (a < b) as i64,
        "<=" => (a <= b) as i64,
        ">" => (a > b) as i64,
        ">=" => (a >= b) as i64,
        "<<" => a.wrapping_shl(b as u32),
        ">>" => a.wrapping_shr(b as u32),
        "+" => a.wrapping_add(b),
        "-" => a.wrapping_sub(b),
        "*" => a.wrapping_mul(b),
        "**" => {
            if b < 0 {
                return Err("exponent less than 0".into());
            }
            let mut result: i64 = 1;
            let mut base = a;
            let mut exp = b as u64;
            while exp > 0 {
                if exp & 1 == 1 {
                    result = result.wrapping_mul(base);
                }
                exp >>= 1;
                if exp > 0 {
                    base = base.wrapping_mul(base);
                }
            }
            result
        }
        "/" | "%" if b == 0 => return Err("division by zero".into()),
        "/" | "%" if a == i64::MIN && b == -1 => return Err("division overflow".into()),
        "/" => a.wrapping_div(b),
        "%" => a.wrapping_rem(b),
        _ => unreachable!("unknown arithmetic operator {}", op),
    })
}

pub(super) fn eval_arith(expr: &str, shell: &mut Shell) -> ArithResult {
    eval_arith_nested(expr, shell, 0)
}

pub(super) fn eval_arith_nested(expr: &str, shell: &mut Shell, depth: u8) -> ArithResult {
    let mut a = Arith { chars: expr.chars().collect(), pos: 0, shell, depth, no_eval: false };
    let v = a.comma()?;
    a.skip_ws();
    if a.pos < a.chars.len() {
        return Err(format!("arithmetic syntax error near '{}'", a.chars[a.pos..].iter().collect::<String>()));
    }
    Ok(v)
}
