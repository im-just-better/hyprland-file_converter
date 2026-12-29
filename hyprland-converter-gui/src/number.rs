//! Reading numbers from the text of 3D files, quicker than `str::parse`.
//!
//! Almost every number in an exported model is a plain decimal with few digits,
//! for which two exact floating point operations give the correctly rounded
//! result. Anything else (long mantissas, `inf`, `nan`, odd forms) goes to the
//! standard parser, so the result is always the one that `str::parse` gives.

/// The words of a line, split at ASCII white space, without empty ones.
#[derive(Clone)]
pub struct Words<'a>(pub &'a [u8]);

impl<'a> Iterator for Words<'a> {
    type Item = &'a [u8];

    #[inline]
    fn next(&mut self) -> Option<&'a [u8]> {
        let start = self.0.iter().position(|byte| !byte.is_ascii_whitespace())?;
        let rest = &self.0[start..];
        let end = rest
            .iter()
            .position(u8::is_ascii_whitespace)
            .unwrap_or(rest.len());
        self.0 = &rest[end..];
        Some(&rest[..end])
    }
}

/// The lines of `bytes`, split at `\n`, with their offsets. Like `split`, it
/// gives an empty last line when the text ends with one.
pub fn lines(bytes: &[u8]) -> impl Iterator<Item = (usize, &[u8])> {
    let mut at = 0;
    let mut done = false;
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        let start = at;
        let end = memchr::memchr(b'\n', &bytes[start..]).map_or_else(
            || {
                done = true;
                bytes.len()
            },
            |found| start + found,
        );
        at = end + 1;
        Some((start, &bytes[start..end]))
    })
}

/// Powers of ten that a `f64` holds exactly.
const POWERS: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
];

/// A decimal number as `str::parse::<f32>` reads it. `None` for what it
/// would not accept.
pub fn float(word: &[u8]) -> Option<f32> {
    fast_float(word).or_else(|| std::str::from_utf8(word).ok()?.parse().ok())
}

/// Like `float`, but a comma is taken for the decimal point, as some programs
/// write it in some languages. Only for what `float` cannot read.
pub fn float_lenient(word: &[u8]) -> Option<f32> {
    float(word).or_else(|| {
        if !word.contains(&b',') {
            return None;
        }
        let fixed: Vec<u8> = word
            .iter()
            .map(|byte| if *byte == b',' { b'.' } else { *byte })
            .collect();
        float(&fixed)
    })
}

fn fast_float(word: &[u8]) -> Option<f32> {
    let mut rest = word;
    let negative = match rest.first()? {
        b'-' => {
            rest = &rest[1..];
            true
        }
        b'+' => {
            rest = &rest[1..];
            false
        }
        _ => false,
    };
    let mut mantissa: u64 = 0;
    let mut digits = 0;
    let mut exponent: i32 = 0;
    let mut seen_point = false;
    let mut at = 0;
    while let Some(&byte) = rest.get(at) {
        match byte {
            b'0'..=b'9' => {
                // Leading zeros do not count; 19 digits fit a u64.
                if mantissa != 0 || byte != b'0' {
                    digits += 1;
                    if digits > 19 {
                        return None;
                    }
                    mantissa = mantissa * 10 + u64::from(byte - b'0');
                }
                if seen_point {
                    exponent -= 1;
                }
            }
            b'.' if !seen_point => seen_point = true,
            _ => break,
        }
        at += 1;
    }
    // At least one digit before or after the point.
    if at == 0 || (at == 1 && seen_point) {
        return None;
    }
    if let Some(&(b'e' | b'E')) = rest.get(at) {
        at += 1;
        let mut sign = 1;
        match rest.get(at) {
            Some(b'-') => {
                sign = -1;
                at += 1;
            }
            Some(b'+') => at += 1,
            _ => {}
        }
        let start = at;
        let mut value: i32 = 0;
        while let Some(byte @ b'0'..=b'9') = rest.get(at) {
            value = value * 10 + i32::from(byte - b'0');
            if value > 10_000 {
                return None;
            }
            at += 1;
        }
        if at == start {
            return None;
        }
        exponent += sign * value;
    }
    if at != rest.len() || mantissa > 1 << 53 || !(-22..=22).contains(&exponent) {
        return None;
    }
    let power = POWERS[exponent.unsigned_abs() as usize];
    let exact = mantissa as f64;
    let value = if exponent < 0 {
        exact / power
    } else {
        exact * power
    };
    if mantissa == 0 {
        return Some(if negative { -0.0 } else { 0.0 });
    }
    // `value` is the nearest `f64`. Rounding it again gives the nearest `f32`
    // unless it sits exactly halfway between two of them, and only normal
    // numbers have that many spare bits.
    if !(1.2e-38..3.0e38).contains(&value) || value.to_bits() & 0x1FFF_FFFF == 0x1000_0000 {
        return None;
    }
    let value = value as f32;
    Some(if negative { -value } else { value })
}

/// A whole number in decimal, with an optional sign.
pub fn integer(word: &[u8]) -> Option<i64> {
    let (negative, digits) = match word.split_first()? {
        (b'-', rest) => (true, rest),
        (b'+', rest) => (false, rest),
        _ => (false, word),
    };
    if digits.is_empty() || digits.len() > 18 {
        return None;
    }
    let mut value: i64 = 0;
    for byte in digits {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + i64::from(byte - b'0');
    }
    Some(if negative { -value } else { value })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(text: &str) {
        let slow = text.parse::<f32>().ok();
        let fast = float(text.as_bytes());
        match (slow, fast) {
            (Some(a), Some(b)) => assert_eq!(a.to_bits(), b.to_bits(), "{text}"),
            (None, None) => {}
            other => panic!("{text}: {other:?}"),
        }
    }

    #[test]
    fn agrees_with_the_standard_parser() {
        for text in [
            "0",
            "-0",
            "+0",
            "-0.0",
            "1",
            "1.",
            ".5",
            "-.5",
            "+.5e1",
            "1e5",
            "1E5",
            "1e+5",
            "1e-5",
            "1e",
            "e5",
            ".",
            "-",
            "",
            "+",
            "--1",
            "1.2.3",
            "1,5",
            "0.1",
            "0.3",
            "16777217",
            "16777216.5",
            "123456789",
            "0.123456789",
            "340282350000000000000000000000000000000",
            "3.4028236e38",
            "1e39",
            "1e-45",
            "1e-46",
            "1.17549435e-38",
            "inf",
            "-inf",
            "NaN",
            "nan",
            "infinity",
            "0x10",
            "1_0",
            "12345678901234567890",
            "0.00000000000000000001",
            "1e400",
            "00012.5000",
            "9007199254740993",
            "9007199254740992e-5",
            "1e22",
            "1e23",
            "123456.789012",
            "-0.000001",
            "3.14159274101257324",
        ] {
            same(text);
        }
    }

    #[test]
    fn agrees_on_many_numbers_including_halfway_cases() {
        let mut seed = 12345_u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..300_000 {
            let digits = 1 + next() % 17;
            let mantissa = next() % 10_u64.pow(digits as u32);
            let point = next() % (digits + 1);
            let mut text = mantissa.to_string();
            if point > 0 && (point as usize) < text.len() {
                text.insert(text.len() - point as usize, '.');
            }
            if next() % 4 == 0 {
                text = format!("{text}e{}", (next() % 30) as i32 - 15);
            }
            if next() % 2 == 0 {
                text.insert(0, '-');
            }
            same(&text);
        }
        // Numbers that are halfway between two f32 values, and next to them.
        for bits in (0x3F80_0000_u32..0x3F80_0000 + 3000).chain(0x0080_0000..0x0080_0000 + 3000) {
            let low = f64::from(f32::from_bits(bits));
            let high = f64::from(f32::from_bits(bits + 1));
            let middle = (low + high) / 2.0;
            for value in [middle, f64::from_bits(middle.to_bits() + 1)] {
                same(&format!("{value}"));
                same(&format!("{value:e}"));
            }
        }
    }

    #[test]
    fn commas_only_when_needed() {
        assert_eq!(float_lenient(b"1,5"), Some(1.5));
        assert_eq!(float_lenient(b"-0,25e1"), Some(-2.5));
        assert_eq!(float_lenient(b"1,5,5"), None);
        assert_eq!(float_lenient(b"x"), None);
    }

    #[test]
    fn words_and_lines() {
        let words: Vec<&[u8]> = Words(b"  a\tbc \r\n d  ").collect();
        assert_eq!(words, [&b"a"[..], b"bc", b"d"]);
        assert_eq!(Words(b" \t ").count(), 0);
        let found: Vec<_> = lines(b"ab\n\ncd\n").collect();
        assert_eq!(found, [(0, &b"ab"[..]), (3, b""), (4, b"cd"), (7, b"")]);
        assert_eq!(lines(b"x").collect::<Vec<_>>(), [(0, &b"x"[..])]);
        assert_eq!(lines(b"").count(), 1);
    }

    #[test]
    fn integers() {
        assert_eq!(integer(b"12"), Some(12));
        assert_eq!(integer(b"-12"), Some(-12));
        assert_eq!(integer(b"+3"), Some(3));
        for bad in ["", "-", "1.0", "x", "1e3", "9999999999999999999"] {
            assert_eq!(integer(bad.as_bytes()), None, "{bad}");
        }
    }
}
