//! Discord snowflakes: 64-bit IDs whose top 42 bits are milliseconds since the
//! Discord epoch, so IDs sort by time and a time can stand in for an ID.

use std::time::{SystemTime, UNIX_EPOCH};

/// 2015-01-01T00:00:00Z in Unix milliseconds.
const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;

/// The snowflake for the current instant.
pub(crate) fn now() -> u64 {
    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    from_unix_ms(i64::try_from(unix_ms).unwrap_or(i64::MAX))
}

#[derive(Debug, thiserror::Error)]
#[error("{0:?} is not a date (YYYY-MM-DD or RFC 3339 UTC) or message ID")]
pub(crate) struct InvalidTime(String);

/// Parses a message ID, or a UTC date (`YYYY-MM-DD` or RFC 3339 like
/// `2026-11-06T13:15:33Z`) into the snowflake of that instant.
pub(crate) fn parse(input: &str) -> Result<u64, InvalidTime> {
    let invalid = || InvalidTime(input.to_owned());
    if input.len() > 15 && input.bytes().all(|b| b.is_ascii_digit()) {
        return input.parse().ok().ok_or_else(invalid);
    }
    let field = |range: std::ops::Range<usize>| {
        input
            .get(range)
            .and_then(|digits| digits.parse::<i64>().ok())
            .ok_or_else(invalid)
    };
    let (year, month, day) = (field(0..4)?, field(5..7)?, field(8..10)?);
    let (hour, minute, second) = if input.len() >= 16 {
        (field(11..13)?, field(14..16)?, field(17..19).unwrap_or(0))
    } else {
        (0, 0, 0)
    };
    let seconds = days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second;
    Ok(from_unix_ms(seconds * 1_000))
}

fn from_unix_ms(unix_ms: i64) -> u64 {
    u64::try_from(unix_ms - DISCORD_EPOCH_MS).unwrap_or(0) << 22
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`).
const fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_from_march = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dates_and_ids() {
        // Message 1568252501185003622 was sent at 2026-11-06T13:15:33.005Z.
        let at = parse("2026-11-06T13:15:33Z").unwrap();
        assert_eq!((at >> 22) + 5, 1_568_252_501_185_003_622_u64 >> 22);
        assert_eq!(parse("2015-01-01").unwrap(), 0);
        assert_eq!(
            parse("1568252501185003622").unwrap(),
            1_568_252_501_185_003_622
        );
        parse("yesterday").unwrap_err();
    }
}
