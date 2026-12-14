//! Python format specs used in the plan's notes, reproduced exactly: `.1%`, `+.0%`, `,.0f`, `.0%`, list repr.
pub fn fixed(x: f64, p: usize) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    format!("{:.*}", p, x)
}

/// format(x, ".{p}%") (sign = "+" for "+.{p}%")
pub fn pct(x: f64, p: usize, plus: bool) -> String {
    let v = if x.is_finite() { x * 100.0 } else { x };
    let s = fixed(v, p);
    if plus && !s.starts_with('-') { format!("+{s}%") } else { format!("{s}%") }
}

/// format(x, ",.0f")
pub fn comma0(x: f64) -> String {
    let s = fixed(x, 0);
    if !x.is_finite() {
        return s;
    }
    let (sign, digits) = if let Some(d) = s.strip_prefix('-') { ("-", d) } else { ("", s.as_str()) };
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    format!("{sign}{out}")
}

/// repr(list of str)
pub fn list_repr(v: &[String]) -> String {
    format!("[{}]", v.iter().map(|s| format!("'{s}'")).collect::<Vec<_>>().join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn like_python() {
        assert_eq!(pct(-0.0312, 1, false), "-3.1%");
        assert_eq!(pct(0.62, 0, true), "+62%");
        assert_eq!(pct(f64::NAN, 1, false), "nan%");
        assert_eq!(comma0(1234567.5), "1,234,568");
        assert_eq!(comma0(999.4), "999");
        assert_eq!(comma0(-1234.0), "-1,234");
        assert_eq!(list_repr(&["A".into(), "B".into()]), "['A', 'B']");
    }
}
