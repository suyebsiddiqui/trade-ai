//! Python's fixed-point formatting and round(): correctly rounded, round-half-even on the exact binary value.
//! Rust's `{:.N}` is exact too but rounds an exact tie (0.125 -> "0.13") away from zero, Python gives "0.12".

/// format(x, f".{p}f") for a finite x (NaN / inf are the caller's business).
pub fn fixed(x: f64, p: usize) -> String {
    if !x.is_finite() {
        return if x.is_nan() { "nan".into() } else if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if p > 400 {
        return format!("{:.*}", p, x);
    }
    // the f64's exact decimal expansion (at most 1074 fractional digits)
    let full = format!("{:.1100}", x.abs());
    let dot = full.find('.').unwrap();
    let (ip, fp) = (&full[..dot], &full[dot + 1..]);
    let mut digits: Vec<u8> = format!("{}{}", ip, &fp[..p]).into_bytes();
    let rest = fp[p..].as_bytes();
    let tail_zero = rest[1..].iter().all(|&b| b == b'0');
    let last_odd = (digits[digits.len() - 1] - b'0') % 2 == 1;
    if rest[0] > b'5' || (rest[0] == b'5' && (!tail_zero || last_odd)) {
        let mut i = digits.len();
        loop {
            if i == 0 {
                digits.insert(0, b'1');
                break;
            }
            i -= 1;
            if digits[i] == b'9' {
                digits[i] = b'0';
            } else {
                digits[i] += 1;
                break;
            }
        }
    }
    let s = String::from_utf8(digits).unwrap();
    let (a, b) = s.split_at(s.len() - p);
    let body = if p == 0 { a.to_string() } else { format!("{a}.{b}") };
    let neg = x < 0.0 || (x == 0.0 && x.is_sign_negative());
    if neg { format!("-{body}") } else { body }
}

/// repr()'s digits for a finite, non-zero x: (significant digits, decimal exponent of the first one).
/// Rust's `{:e}` gives the shortest round-trip digits like Python, but when two candidates of that length are
/// equally near (an exact tie) Python keeps the even one: redo the last digit half-even on the exact value.
pub fn repr_digits(x: f64) -> (String, i32) {
    let e = format!("{:e}", x.abs());
    let (mant, exp) = e.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let n = digits.len();
    let full = format!("{:.1100e}", x.abs()); // exact
    let (fm, fe) = full.split_once('e').unwrap();
    let fexp: i32 = fe.parse().unwrap();
    let all: Vec<u8> = fm.bytes().filter(|b| *b != b'.').collect();
    let rest = &all[n..];
    if fexp != exp || rest[0] != b'5' || !rest[1..].iter().all(|&b| b == b'0') {
        return (digits, exp); // not a tie
    }
    // an exact tie between all[..n] and all[..n] + 1 ulp of the last digit: take the even one if it round-trips
    let mut d: Vec<u8> = all[..n].to_vec();
    if (d[n - 1] - b'0') % 2 == 1 {
        let mut i = n;
        loop {
            if i == 0 {
                d.insert(0, b'1');
                break;
            }
            i -= 1;
            if d[i] == b'9' {
                d[i] = b'0';
            } else {
                d[i] += 1;
                break;
            }
        }
    }
    let (d, ex) = if d.len() > n { (d[..n].to_vec(), exp + 1) } else { (d, exp) };
    let cand = String::from_utf8(d).unwrap();
    let back: f64 = format!("{}.{}e{}", &cand[..1], &cand[1..], ex).parse().unwrap();
    if back == x.abs() { (cand, ex) } else { (digits, exp) }
}

/// Python round(x, n) for n >= 0 (a float in, a float out).
pub fn round(x: f64, n: usize) -> f64 {
    if !x.is_finite() || x == 0.0 || n > 400 {
        return x;
    }
    fixed(x, n).parse().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn like_python() {
        assert_eq!(fixed(0.125, 2), "0.12");
        assert_eq!(fixed(0.375, 2), "0.38");
        assert_eq!(fixed(2.675, 2), "2.67");
        assert_eq!(fixed(-0.125, 2), "-0.12");
        assert_eq!(fixed(2.5, 0), "2");
        assert_eq!(fixed(3.5, 0), "4");
        assert_eq!(fixed(99.995, 2), "100.00");
        assert_eq!(fixed(-0.001, 2), "-0.00");
        assert_eq!(fixed(1234.5678, 4), "1234.5678");
        assert_eq!(round(9.995, 2), 9.99);
        assert_eq!(round(99.5, 0), 100.0);
        assert_eq!(round(0.125, 2), 0.12);
        assert_eq!(repr_digits(131.72000122070312).0, "13172000122070312");
        assert_eq!(repr_digits(692.8540649414062).0, "6928540649414062");
        assert_eq!(repr_digits(0.1).0, "1");
    }
}
