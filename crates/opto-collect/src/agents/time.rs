//! Unix time from the RFC 3339 timestamps the agents write in their logs.

/// The first whole second at or after the timestamp.
pub fn parse_rfc3339(s: &[u8]) -> Option<i64> {
    parse_rfc3339_millis(s).map(|ms| (ms + 999).div_euclid(1000))
}

/// Milliseconds, rounded up.
pub fn parse_rfc3339_millis(s: &[u8]) -> Option<i64> {
    if s.len() < 20
        || s[4] != b'-'
        || s[7] != b'-'
        || !matches!(s[10], b'T' | b't' | b' ')
        || s[13] != b':'
        || s[16] != b':'
    {
        return None;
    }
    let year = parse_digits(&s[0..4])?;
    let month = parse_digits(&s[5..7])?;
    let day = parse_digits(&s[8..10])?;
    let hour = parse_digits(&s[11..13])?;
    let min = parse_digits(&s[14..16])?;
    let sec = parse_digits(&s[17..19])?;

    if !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
        || hour > 23
        || min > 59
        || sec > 60
    {
        return None;
    }
    let sec = sec.min(59);

    let mut rest = &s[19..];
    let mut millis = 0;
    if let Some((b'.', after_dot)) = rest.split_first() {
        let frac_len = after_dot.iter().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 {
            return None;
        }
        let digits = &after_dot[..frac_len];
        millis = digits
            .iter()
            .chain([b'0'; 3].iter())
            .take(3)
            .fold(0, |n, d| n * 10 + i64::from(d - b'0'))
            + i64::from(digits.iter().skip(3).any(|&d| d != b'0'));
        rest = &after_dot[frac_len..];
    }

    let offset = match rest {
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let oh = parse_digits(&[*h1, *h2])?;
            let om = parse_digits(&[*m1, *m2])?;
            if oh > 23 || om > 59 {
                return None;
            }
            let secs = oh * 3600 + om * 60;
            if *sign == b'+' { secs } else { -secs }
        }
        _ => return None,
    };

    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;

    Some((days * 86_400 + hour * 3600 + min * 60 + sec - offset) * 1000 + millis)
}

fn parse_digits(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc3339_timestamps() {
        assert_eq!(parse_rfc3339(b"1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339(b"2026-11-29T18:00:00Z"), Some(1_795_975_200));
        assert_eq!(
            parse_rfc3339(b"2026-11-29T19:00:00+01:00"),
            Some(1_795_975_200)
        );
        assert_eq!(
            parse_rfc3339(b"2026-11-29T18:00:00.123456Z"),
            Some(1_795_975_201)
        );
        assert_eq!(parse_rfc3339(b"2024-02-29T00:00:00Z"), Some(1_709_164_800));
        assert_eq!(parse_rfc3339(b"2025-02-29T00:00:00Z"), None);
        assert_eq!(parse_rfc3339(b"not-a-timestamp"), None);
        assert_eq!(
            parse_rfc3339_millis(b"2026-11-29T18:00:00.1234Z"),
            Some(1_795_975_200_124)
        );
        assert_eq!(
            parse_rfc3339_millis(b"2026-11-29T18:00:00.5Z"),
            Some(1_795_975_200_500)
        );
        assert_eq!(
            parse_rfc3339(b"2026-11-29T18:00:00.250Z"),
            Some(1_795_975_201)
        );
        assert_eq!(
            parse_rfc3339(b"2026-11-29T18:00:00.000Z"),
            Some(1_795_975_200)
        );
        assert_eq!(parse_rfc3339(b"2026-11-29T18:00:00.Z"), None);
    }
}
