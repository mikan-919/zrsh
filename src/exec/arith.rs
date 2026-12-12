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
}

pub(super) type ArithResult = Result<i64, String>;

pub(super) const ARITH_BINARY: &[(&str, u8)] = &[
    ("||", 1), ("&&", 2), ("==", 6), ("!=", 6), ("<=", 7), (">=", 7), ("<<", 8), (">>", 8),
    ("|", 3), ("^", 4), ("&", 5), ("<", 7), (">", 7), ("+", 9), ("-", 9), ("*", 10), ("/", 10), ("%", 10),
];

pub(super) const ARITH_ASSIGN: &[&str] = &["<<=", ">>=", "+=", "-=", "*=", "/=", "%=", "&=", "^=", "|=", "="];

impl Arith<'_> {
    pub(super) fn skip_ws(&mut self) {
        while self.chars.get(self.pos).is_some_and(|c| c.is_whitespace()) {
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

    pub(super) fn assign(&mut self) -> ArithResult {
        let start = self.pos;
        if let Some(name) = self.name() {
            self.skip_ws();
            let maybe_op = self.chars.get(self.pos).is_some_and(|c| "=+-*/%<>&^|".contains(*c));
            if let Some(op) = ARITH_ASSIGN.iter().filter(|_| maybe_op).find(|op| self.at(op) && !(**op == "=" && self.at("=="))) {
                self.pos += op.len();
                let rhs = self.assign()?;
                let v = if *op == "=" { rhs } else { apply_binary(&op[..op.len() - 1], self.var(&name)?, rhs)? };
                self.shell.set_var(&name, v.to_string());
                return Ok(v);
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
        // ponytail: both branches are evaluated, so an assignment in the
        // branch not taken still happens.
        let a = self.assign()?;
        if !self.at(":") {
            return Err("expected ':' in arithmetic".into());
        }
        self.pos += 1;
        let b = self.assign()?;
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
            };
            // `a += 1` style operators belong to assign(), not here.
            if prec < min_prec || (op.len() == 1 && self.chars.get(self.pos + 1) == Some(&'=') && op != "<" && op != ">") {
                return Ok(lhs);
            }
            self.pos += op.len();
            let rhs = self.binary(prec + 1)?;
            lhs = apply_binary(op, lhs, rhs)?;
        }
    }

    pub(super) fn unary(&mut self) -> ArithResult {
        self.skip_ws();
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
            let v = self.assign()?;
            if !self.at(")") {
                return Err("expected ')' in arithmetic".into());
            }
            self.pos += 1;
            return Ok(v);
        }
        if let Some(name) = self.name() {
            return self.var(&name);
        }
        let start = self.pos;
        while self.chars.get(self.pos).is_some_and(|c| c.is_ascii_alphanumeric()) {
            self.pos += 1;
        }
        let text: String = self.chars[start..self.pos].iter().collect();
        parse_arith_number(&text).ok_or_else(|| {
            if text.is_empty() { "arithmetic syntax error".to_string() } else { format!("{}: invalid number", text) }
        })
    }

    pub(super) fn var(&mut self, name: &str) -> ArithResult {
        let Some(v) = self.shell.var(name) else {
            // POSIX `set -u` covers names in arithmetic too (dash differs).
            return if self.shell.opts.nounset { Err(format!("{}: unbound variable", name)) } else { Ok(0) };
        };
        let t = v.trim();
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
    let mut a = Arith { chars: expr.chars().collect(), pos: 0, shell, depth };
    let v = a.assign()?;
    a.skip_ws();
    if a.pos < a.chars.len() {
        return Err(format!("arithmetic syntax error near '{}'", a.chars[a.pos..].iter().collect::<String>()));
    }
    Ok(v)
}
