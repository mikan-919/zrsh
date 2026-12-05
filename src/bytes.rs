//! Byte-clean shell strings.
//!
//! Shell values are Rust `String`s, but POSIX shells work on bytes. Bytes
//! that are not part of valid UTF-8 are kept as one character each in the
//! supplementary private use area: byte `b` (0x80..=0xFF) becomes
//! U+10FF00 + `b` (U+10FF80..=U+10FFFF), much like Python's
//! "surrogateescape". `decode` maps bytes entering the shell (source, argv,
//! environment, command substitution, `read`, file names) to such strings and
//! `encode` maps them back where bytes leave (output, exec, paths), so any
//! byte string makes the round trip unchanged. Valid UTF-8 that encodes
//! U+10FF80..=U+10FFFF itself is escaped byte by byte, so it round-trips too.
//!
//! Everything in between keeps working on `&str`: a valid UTF-8 character is
//! one `char`, an invalid byte is one `char`, so `${#x}`, `?` and `${x#?}`
//! count characters where the text is UTF-8 and bytes where it is not.
//!
//! Like dash and bash, shell strings never hold NUL: `decode` drops it.

use std::borrow::Cow;

const BASE: u32 = 0x10FF00;

/// The escape character for a byte that is not valid UTF-8 (>= 0x80).
#[inline]
pub fn byte_char(b: u8) -> char {
    debug_assert!(b >= 0x80);
    char::from_u32(BASE + b as u32).unwrap()
}

/// The raw byte `c` stands for, if it is an escape character.
#[inline]
pub fn char_byte(c: char) -> Option<u8> {
    let n = c as u32;
    (n >= BASE + 0x80).then(|| (n - BASE) as u8)
}

/// Bytes into a shell string: invalid UTF-8 bytes become escape characters,
/// NUL bytes are dropped.
pub fn decode(bytes: &[u8]) -> String {
    // UTF-8 of an escape character starts with F4; valid text rarely has it.
    if !bytes.contains(&0) && !bytes.contains(&0xF4) {
        if let Ok(s) = std::str::from_utf8(bytes) {
            return s.to_owned();
        }
    }
    decode_slow(bytes)
}

/// `decode` for an owned buffer, reusing it when nothing needs changing.
pub fn decode_vec(bytes: Vec<u8>) -> String {
    if !bytes.contains(&0) && !bytes.contains(&0xF4) {
        match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(e) => decode_slow(e.as_bytes()),
        }
    } else {
        decode_slow(&bytes)
    }
}

fn decode_slow(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\0' => {}
                c if char_byte(c).is_some() => {
                    c.encode_utf8(&mut [0; 4]).bytes().for_each(|b| out.push(byte_char(b)));
                }
                c => out.push(c),
            }
        }
        chunk.invalid().iter().filter(|&&b| b != 0).for_each(|&b| out.push(byte_char(b)));
    }
    out
}

/// A shell string as the bytes it stands for.
#[inline]
pub fn encode(s: &str) -> Cow<'_, [u8]> {
    if !s.as_bytes().contains(&0xF4) {
        return Cow::Borrowed(s.as_bytes());
    }
    let mut out = Vec::with_capacity(s.len());
    encode_into(s, &mut out);
    Cow::Owned(out)
}

/// Append the bytes `s` stands for to `out`.
#[inline]
pub fn encode_into(s: &str, out: &mut Vec<u8>) {
    if !s.as_bytes().contains(&0xF4) {
        out.extend_from_slice(s.as_bytes());
        return;
    }
    s.chars().for_each(|c| push_char(out, c));
}

/// Append the bytes `c` stands for to `out`.
#[inline]
pub fn push_char(out: &mut Vec<u8>, c: char) {
    match char_byte(c) {
        Some(b) => out.push(b),
        None => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
    }
}

/// Merge escaped bytes that together form valid UTF-8 (after joining
/// strings, e.g. `$(printf '\303')$(printf '\251')` is `é`).
#[inline]
pub fn normalize(s: String) -> String {
    if s.as_bytes().contains(&0xF4) { decode_slow(&encode(&s)) } else { s }
}

/// A shell string as an OS string (paths, exec arguments, environment).
pub fn os(s: &str) -> Cow<'_, std::ffi::OsStr> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    match encode(s) {
        Cow::Borrowed(b) => Cow::Borrowed(std::ffi::OsStr::from_bytes(b)),
        Cow::Owned(v) => Cow::Owned(std::ffi::OsString::from_vec(v)),
    }
}

/// An OS string (argv, environment, file name) as a shell string.
pub fn from_os(s: &std::ffi::OsStr) -> String {
    use std::os::unix::ffi::OsStrExt;
    decode(s.as_bytes())
}

/// `from_os` for an owned OS string, reusing its buffer.
pub fn from_os_string(s: std::ffi::OsString) -> String {
    use std::os::unix::ffi::OsStringExt;
    // OS strings hold no NUL, so ASCII needs no further check (startup
    // imports the whole environment through here).
    let v = s.into_vec();
    if v.is_ascii() {
        // SAFETY: ASCII is valid UTF-8.
        unsafe { String::from_utf8_unchecked(v) }
    } else {
        decode_vec(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let cases: &[&[u8]] = &[
            b"plain",
            "\u{e9}t\u{e9}".as_bytes(),
            b"\xff\xfe a \x80",
            b"\xc3",
            b"\xf4\x8f\xbf\xbf\xf4\x8f\xbe\x80", // U+10FFFF, U+10FF80 as UTF-8
            b"\xf4\x90\x80\x80",                 // beyond U+10FFFF
        ];
        for &b in cases {
            assert_eq!(&*encode(&decode(b)), b, "{:?}", b);
        }
        assert_eq!(decode(b"\xffx").chars().count(), 2);
        assert_eq!(decode(b"a\0b"), "ab");
        assert_eq!(normalize(decode(b"\xc3") + &decode(b"\xa9")), "\u{e9}");
    }
}
