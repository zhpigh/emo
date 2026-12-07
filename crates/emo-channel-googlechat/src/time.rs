/// Convert RFC3339 into a Unix nanosecond cursor. Millisecond truncation is
/// safe for envelope metadata, but not for a strict Google createTime filter.
pub fn parse_rfc3339_nanos(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    if bytes.len() < 20
        || bytes.len() > 35
        || bytes.get(4).copied()? != b'-'
        || bytes.get(7).copied()? != b'-'
        || bytes.get(10).copied()? != b'T'
        || bytes.get(13).copied()? != b':'
        || bytes.get(16).copied()? != b':'
    {
        return None;
    }
    let year = number(bytes, 0, 4)? as i64;
    let month = number(bytes, 5, 7)? as i64;
    let day = number(bytes, 8, 10)? as i64;
    let hour = number(bytes, 11, 13)? as i64;
    let minute = number(bytes, 14, 16)? as i64;
    let second = number(bytes, 17, 19)? as i64;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut rest = &bytes[19..];
    let mut nanos = 0_i64;
    if rest.first() == Some(&b'.') {
        rest = &rest[1..];
        let mut count = 0;
        while rest.first().is_some_and(u8::is_ascii_digit) {
            if count == 9 {
                return None;
            }
            nanos = nanos * 10 + i64::from(rest[0] - b'0');
            count += 1;
            rest = &rest[1..];
        }
        if count == 0 {
            return None;
        }
        for _ in count..9 {
            nanos *= 10;
        }
    }
    let offset_seconds = match rest {
        [b'Z'] | [b'z'] => 0,
        [sign, h1, h2, b':', m1, m2] if [h1, h2, m1, m2].into_iter().all(u8::is_ascii_digit) => {
            let hours = i64::from((h1 - b'0') * 10 + (h2 - b'0'));
            let minutes = i64::from((m1 - b'0') * 10 + (m2 - b'0'));
            if hours > 23 || minutes > 59 {
                return None;
            }
            let offset = hours * 3600 + minutes * 60;
            if *sign == b'+' {
                offset
            } else if *sign == b'-' {
                -offset
            } else {
                return None;
            }
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    let days_in_month = match month {
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 31,
    };
    if day > days_in_month {
        return None;
    }
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?
        .checked_sub(offset_seconds)?;
    seconds.checked_mul(1_000_000_000)?.checked_add(nanos)
}

pub fn parse_rfc3339_millis(value: &str) -> Option<i64> {
    parse_rfc3339_nanos(value).map(|nanos| nanos.div_euclid(1_000_000))
}

/// Format a Unix nanosecond cursor as UTC RFC3339.
pub fn format_rfc3339_nanos(epoch_nanos: i64) -> String {
    let seconds = epoch_nanos.div_euclid(1_000_000_000);
    let days = seconds.div_euclid(86_400);
    let within_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = within_day / 3_600;
    let minute = (within_day % 3_600) / 60;
    let second = within_day % 60;
    let nanos = epoch_nanos.rem_euclid(1_000_000_000);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{nanos:09}Z")
}

fn number(bytes: &[u8], start: usize, end: usize) -> Option<u32> {
    let mut value = 0_u32;
    for byte in bytes.get(start..end)? {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u32::from(byte - b'0');
    }
    Some(value)
}

// Howard Hinnant's civil calendar algorithms, in the public domain.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let adjusted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * adjusted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    (year + i64::from(month <= 2), month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_official_rfc3339_examples() {
        assert_eq!(parse_rfc3339_millis("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_millis("2000-01-01T00:00:00Z"),
            Some(946_684_800_000)
        );
        assert_eq!(
            parse_rfc3339_millis("2024-02-29T12:34:56.789Z"),
            Some(1_709_210_096_789)
        );
        assert_eq!(
            parse_rfc3339_millis("2024-02-29T12:34:56.789+02:00"),
            Some(1_709_202_896_789)
        );
        assert_eq!(
            format_rfc3339_nanos(1_709_210_096_789_123_456),
            "2024-02-29T12:34:56.789123456Z"
        );
    }

    #[test]
    fn rejects_malformed_timestamps() {
        for invalid in [
            "",
            "2024-13-01T00:00:00Z",
            "2024-01-01 00:00:00Z",
            "2024-01-01T00:00:00",
            "2024-01-01T00:00:00.Z",
        ] {
            assert_eq!(parse_rfc3339_millis(invalid), None, "{invalid:?}");
        }
    }
}
