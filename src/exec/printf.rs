use super::*;

/// One or two hex digits at `b[*i]` as a byte (past them after).
pub(super) fn hex_byte(b: &[u8], i: &mut usize) -> u8 {
    let mut v = 0u8;
    let end = (*i + 2).min(b.len());
    while *i < end && b[*i].is_ascii_hexdigit() {
        v = v * 16 + (b[*i] as char).to_digit(16).unwrap() as u8;
        *i += 1;
    }
    v
}

/// dash `echo` escapes (the same set as `printf %b`): `\0ddd` and `\ddd`
/// are octal bytes (mod 256), unknown escapes stay as written. Returns
/// true at `\c`, which ends all output.
pub(super) fn echo_escapes(s: &str, out: &mut Vec<u8>) -> bool {
    let b = encode(s);
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        i += 1;
        if c != b'\\' || i == b.len() {
            out.push(c);
            continue;
        }
        let e = b[i];
        i += 1;
        let byte = match e {
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            b'a' => 0x07,
            b'b' => 0x08,
            b'f' => 0x0c,
            b'v' => 0x0b,
            b'\\' => b'\\',
            b'c' => return true,
            b'0'..=b'7' => {
                // `\0` takes up to three more digits, `\1`-`\7` up to two.
                let end = (i + if e == b'0' { 3 } else { 2 }).min(b.len());
                let mut v = (e - b'0') as u32;
                while i < end && (b'0'..=b'7').contains(&b[i]) {
                    v = v * 8 + (b[i] - b'0') as u32;
                    i += 1;
                }
                v as u8
            }
            // `\xHH`: not POSIX, but dash, bash and zsh read it.
            b'x' if b.get(i).is_some_and(|c| c.is_ascii_hexdigit()) => hex_byte(&b, &mut i),
            _ => {
                out.push(b'\\');
                e
            }
        };
        out.push(byte);
    }
    false
}

pub(super) fn expand_escapes(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            match chars[i + 1] {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'a' => out.push('\x07'),
                'b' => out.push('\x08'),
                'f' => out.push('\x0c'),
                'v' => out.push('\x0b'),
                '\\' => out.push('\\'),
                '0' => {
                    let mut val = 0u32;
                    let mut j = i + 2;
                    while j < chars.len() && j < i + 5 && chars[j].is_digit(8) {
                        val = val * 8 + chars[j].to_digit(8).unwrap();
                        j += 1;
                    }
                    if let Some(ch) = char::from_u32(val) {
                        out.push(ch);
                    }
                    i = j;
                    continue;
                }
                c => {
                    out.push('\\');
                    out.push(c);
                }
            }
            i += 2;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// POSIX printf: `%[flags][width][.precision]conv` with flags `-+ #0`,
/// `*` widths, conversions d i o u x X c s b e E f F g G, and format reuse
/// while arguments remain. Output is bytes: `\ooo` is one byte, and widths,
/// precisions and `%c` count bytes, as in C.
pub(super) fn printf_format(fmt: &str, args: &[String]) -> (Vec<u8>, Option<String>) {
    // First error (invalid number or conversion); printing goes on except
    // after an invalid conversion or `\c` in %b.
    let mut error: Option<String> = None;
    let mut stop = false;
    let chars: Vec<char> = fmt.chars().collect();
    let mut out = Vec::new();
    // `%2$s` and `*2$` take an argument by number (POSIX.1-2024), counted
    // from `base`, the first argument of this pass over the format; others
    // take the next one in order. `end` is past the last one this pass used.
    let mut base = 0;
    let numbered = |i: &mut usize| -> Option<usize> {
        let digits = chars[*i..].iter().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 || chars.get(*i + digits) != Some(&'$') {
            return None;
        }
        let n = chars[*i..*i + digits].iter().collect::<String>().parse::<usize>().ok().filter(|&n| n >= 1)?;
        *i += digits + 1;
        Some(n)
    };
    loop {
        let (mut next, mut end) = (base, base);
        let mut i = 0;
        while i < chars.len() {
            if chars[i] == '\\' && i + 1 < chars.len() {
                // `\ooo` takes up to three octal digits here (not `\0ooo`).
                if chars[i + 1].is_digit(8) {
                    let mut val = 0u32;
                    let mut j = i + 1;
                    while j < chars.len() && j < i + 4 && chars[j].is_digit(8) {
                        val = val * 8 + chars[j].to_digit(8).unwrap();
                        j += 1;
                    }
                    out.push(val as u8);
                    i = j;
                } else if chars[i + 1] == 'x' && chars.get(i + 2).is_some_and(|c| c.is_ascii_hexdigit()) {
                    // `\xHH`, as in echo and %b.
                    let digits: Vec<u8> = chars[i + 2..(i + 4).min(chars.len())].iter().map(|&c| if c.is_ascii() { c as u8 } else { 0 }).collect();
                    let mut k = 0;
                    out.push(hex_byte(&digits, &mut k));
                    i += 2 + k;
                } else {
                    out.extend_from_slice(expand_escapes(&chars[i..i + 2].iter().collect::<String>()).as_bytes());
                    i += 2;
                }
                continue;
            }
            if chars[i] != '%' {
                crate::bytes::push_char(&mut out, chars[i]);
                i += 1;
                continue;
            }
            i += 1;
            if chars.get(i) == Some(&'%') {
                out.push(b'%');
                i += 1;
                continue;
            }
            let arg_no = numbered(&mut i);
            let mut flags = String::new();
            while i < chars.len() && "-+ #0".contains(chars[i]) {
                flags.push(chars[i]);
                i += 1;
            }
            let number = |i: &mut usize, next: &mut usize, end: &mut usize| -> Option<i64> {
                if chars.get(*i) == Some(&'*') {
                    *i += 1;
                    let n = numbered(i);
                    let arg = printf_arg(args, base, n, next, end);
                    return Some(arg.map_or(0, |a| printf_int(a).0.clamp(i64::MIN as i128, i64::MAX as i128) as i64));
                }
                let start = *i;
                while *i < chars.len() && chars[*i].is_ascii_digit() {
                    *i += 1;
                }
                (*i > start).then(|| chars[start..*i].iter().collect::<String>().parse().unwrap_or(0))
            };
            let mut width = number(&mut i, &mut next, &mut end);
            if width.is_some_and(|w| w < 0) {
                flags.push('-');
                width = width.map(|w| -w);
            }
            let precision = if chars.get(i) == Some(&'.') {
                i += 1;
                Some(number(&mut i, &mut next, &mut end).unwrap_or(0).max(0) as usize)
            } else {
                None
            };
            let Some(&conv) = chars.get(i) else { break };
            i += 1;
            let arg = printf_arg(args, base, arg_no, &mut next, &mut end).map(String::as_str).unwrap_or("");
            let cut = |b: &[u8]| b[..b.len().min(precision.unwrap_or(usize::MAX))].to_vec();
            let body: Vec<u8> = match conv {
                's' => cut(&encode(arg)),
                'q' => cut(&encode(&trace_quote(arg))),
                // %b takes the echo escapes (\0ddd and \ddd); `\c` ends all output.
                'b' => {
                    let mut text = Vec::new();
                    stop = echo_escapes(arg, &mut text);
                    cut(&text)
                }
                'c' => encode(arg).first().map(|&b| vec![b]).unwrap_or_default(),
                'd' | 'i' | 'u' | 'o' | 'x' | 'X' => {
                    let (v, ok) = printf_int(arg);
                    let signed = matches!(conv, 'd' | 'i');
                    // Out of range: clamp and fail, as dash (strtoimax/strtoumax) does.
                    let (lo, hi) = if signed { (i64::MIN as i128, i64::MAX as i128) } else { (-(u64::MAX as i128), u64::MAX as i128) };
                    if !ok {
                        error.get_or_insert(format!("{}: invalid number", arg));
                    } else if v < lo || v > hi {
                        error.get_or_insert(format!("{}: Numerical result out of range", arg));
                    }
                    if signed {
                        printf_signed(v.clamp(lo, hi) as i64, &flags, precision)
                    } else {
                    let n = if v < lo || v > hi { u64::MAX } else { v as u64 };
                    let digits = match conv {
                        'u' => n.to_string(),
                        'o' => format!("{:o}", n),
                        'x' => format!("{:x}", n),
                        _ => format!("{:X}", n),
                    };
                    let digits = zero_extend(digits, precision);
                    match (flags.contains('#'), conv) {
                        (true, 'o') if !digits.starts_with('0') => format!("0{}", digits),
                        (true, 'x') if n != 0 => format!("0x{}", digits),
                        (true, 'X') if n != 0 => format!("0X{}", digits),
                        _ => digits,
                    }
                    }
                    .into_bytes()
                }
                'e' | 'E' | 'f' | 'F' | 'g' | 'G' => {
                    let (v, ok) = printf_float_arg(arg);
                    if !ok {
                        error.get_or_insert(format!("{}: invalid number", arg));
                    }
                    if v.is_nan() {
                        (if conv.is_ascii_uppercase() { "NAN" } else { "nan" }).as_bytes().to_vec()
                    } else if v.is_infinite() {
                        let sign = if v.is_sign_negative() { "-" } else if flags.contains('+') { "+" } else if flags.contains(' ') { " " } else { "" };
                        let word = if conv.is_ascii_uppercase() { "INF" } else { "inf" };
                        format!("{}{}", sign, word).into_bytes()
                    } else {
                        let s = printf_float(v.abs(), conv, precision.unwrap_or(6), flags.contains('#'));
                        let sign = if v.is_sign_negative() && (v != 0.0 || arg.trim_start().starts_with('-')) {
                            "-"
                        } else if flags.contains('+') {
                            "+"
                        } else if flags.contains(' ') {
                            " "
                        } else {
                            ""
                        };
                        format!("{}{}", sign, s).into_bytes()
                    }
                }
                other => {
                    error = Some(format!("%{}: invalid conversion", other));
                    return (out, error);
                }
            };
            out.extend_from_slice(&printf_pad(body, width.unwrap_or(0) as usize, &flags, conv, precision));
            if stop {
                return (out, error);
            }
        }
        // Reuse the format while arguments remain (only if it consumed some).
        if end == base || end >= args.len() {
            break;
        }
        base = end;
    }
    (out, error)
}


/// printf argument `n` (1-based, counted from `base`) or, without a number,
/// the next in order; `end` grows to just past the argument taken.
pub(super) fn printf_arg<'a>(args: &'a [String], base: usize, n: Option<usize>, next: &mut usize, end: &mut usize) -> Option<&'a String> {
    let k = match n {
        Some(n) => base + n - 1,
        None => {
            *next += 1;
            *next - 1
        }
    };
    *end = (*end).max(k + 1);
    args.get(k)
}

/// Numeric printf operand: (value of the longest numeric prefix, whether
/// the whole operand was a number). Leading blanks are allowed; `'c` gives
/// the character code (0 with no character). The magnitude saturates just
/// above u64::MAX so callers can detect overflow.
pub(super) fn printf_int(arg: &str) -> (i128, bool) {
    if arg.is_empty() {
        return (0, true);
    }
    if let Some(r) = arg.strip_prefix(['\'', '"']) {
        let val = r.chars().next().map_or(0, |c| match char_byte(c) {
            Some(b) => b as i128,
            None => c as i128,
        });
        return (val, true);
    }
    let a = arg.trim_start();
    if a.is_empty() {
        return (0, false);
    }
    let (neg, rest) = match a.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, a.strip_prefix('+').unwrap_or(a)),
    };
    let (radix, body) = if let Some(h) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
        (16, h)
    } else if rest.len() > 1 && rest.starts_with('0') {
        (8, &rest[1..])
    } else {
        (10, rest)
    };
    let n = body.chars().take_while(|c| c.is_digit(radix)).count();
    let v = if n == 0 { 0 } else { u64::from_str_radix(&body[..n], radix).map_or(u64::MAX as i128 + 1, i128::from) };
    let ok = n == body.len() && (n > 0 || radix == 8);
    (if neg { -v } else { v }, ok)
}

pub(super) fn printf_float_arg(arg: &str) -> (f64, bool) {
    if arg.is_empty() {
        return (0.0, true);
    }
    if let Some(r) = arg.strip_prefix(['\'', '"']) {
        let val = r.chars().next().map_or(0.0, |c| match char_byte(c) {
            Some(b) => b as f64,
            None => c as u32 as f64,
        });
        return (val, true);
    }
    let a = arg.trim_start();
    if a.is_empty() {
        return (0.0, false);
    }
    if let Ok(v) = a.parse::<f64>() {
        return (v, true);
    }
    // Parse longest leading decimal floating-point prefix (`strtod`-style).
    let bytes = a.as_bytes();
    let mut i = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        i += 1;
    }
    let d0 = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let mut has_digits = i > d0;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let d1 = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        has_digits |= i > d1;
    }
    let mut prefix_end = if has_digits { i } else { 0 };
    if has_digits && i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        let mut j = i + 1;
        if j < bytes.len() && matches!(bytes[j], b'+' | b'-') {
            j += 1;
        }
        let exp_start = j;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j > exp_start {
            prefix_end = j;
        }
    }
    let val = if prefix_end > 0 { a[..prefix_end].parse::<f64>().unwrap_or(0.0) } else { 0.0 };
    (val, false)
}

pub(super) fn zero_extend(digits: String, precision: Option<usize>) -> String {
    match precision {
        Some(p) if digits.len() < p => format!("{}{}", "0".repeat(p - digits.len()), digits),
        _ => digits,
    }
}

pub(super) fn printf_signed(n: i64, flags: &str, precision: Option<usize>) -> String {
    let digits = zero_extend(n.unsigned_abs().to_string(), precision);
    let sign = if n < 0 { "-" } else if flags.contains('+') { "+" } else if flags.contains(' ') { " " } else { "" };
    format!("{}{}", sign, digits)
}

/// C-style float text for a non-negative value.
pub(super) fn printf_float(v: f64, conv: char, precision: usize, alt: bool) -> String {
    let exp_form = |p: usize| {
        let s = format!("{:.*e}", p, v);
        let (mant, exp) = s.split_once('e').unwrap();
        let exp: i32 = exp.parse().unwrap();
        format!("{}e{}{:02}", mant, if exp < 0 { '-' } else { '+' }, exp.abs())
    };
    let s = match conv.to_ascii_lowercase() {
        'f' if alt && precision == 0 => format!("{:.0}.", v),
        'f' => format!("{:.*}", precision, v),
        'e' => exp_form(precision),
        _ => {
            let p = precision.max(1);
            let sci = format!("{:.*e}", p - 1, v);
            let (mant, exp_str) = sci.split_once('e').unwrap();
            let exp: i32 = exp_str.parse().unwrap();
            let s = if exp < -4 || exp >= p as i32 {
                format!("{}e{}{:02}", mant, if exp < 0 { '-' } else { '+' }, exp.abs())
            } else {
                format!("{:.*}", (p as i32 - 1 - exp).max(0) as usize, v)
            };
            // %g drops trailing zeros (and a trailing point) from the fraction.
            let (num, exp_part) = match s.split_once('e') {
                Some((n, e)) => (n.to_string(), format!("e{}", e)),
                None => (s.clone(), String::new()),
            };
            // `#` keeps them.
            let num = if num.contains('.') && !alt { num.trim_end_matches('0').trim_end_matches('.').to_string() } else { num };
            format!("{}{}", num, exp_part)
        }
    };
    if conv.is_ascii_uppercase() { s.to_uppercase() } else { s }
}

pub(super) fn printf_pad(mut body: Vec<u8>, width: usize, flags: &str, conv: char, precision: Option<usize>) -> Vec<u8> {
    if body.len() >= width {
        return body;
    }
    let fill = width - body.len();
    if flags.contains('-') {
        body.resize(width, b' ');
        return body;
    }
    let numeric = "diouxXeEfFgG".contains(conv);
    // `0` pads after the sign; ignored for integers with a precision.
    let zero = flags.contains('0') && numeric && !(precision.is_some() && "diouxX".contains(conv));
    let at = if zero {
        body.iter().take_while(|c| b"+- ".contains(c)).count()
            + if body.starts_with(b"0x") || body.starts_with(b"0X") { 2 } else { 0 }
    } else {
        0
    };
    body.splice(at..at, std::iter::repeat_n(if zero { b'0' } else { b' ' }, fill));
    body
}

// ---------- glob modifiers (spec §4) ----------
