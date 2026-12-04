//! Semantic timestamps from DICOM DA, TM and DT values.
//!
//! Servers send partial values (`2024`, `202403`, `1015`), legacy forms (`2024.03.01`,
//! `10:15:00`) and dates before 1970. Missing parts take their first value. Invalid values
//! give `None`, so the caller can fall back to a parent time.
//!
//! Time zone precedence: the offset inside a DT value, then `TimezoneOffsetFromUTC`, then
//! the default zone. An ambiguous or skipped local time resolves to the earlier instant.

use crate::domain::Moment;
use jiff::{
    Timestamp,
    civil::{Date, DateTime, Time},
    tz::{Offset, TimeZone},
};

/// Resolves a DA and TM pair. `offset` is the `TimezoneOffsetFromUTC` value.
///
/// An invalid time gives the start of the day; an invalid date gives `None`.
pub fn moment(m: &Moment, offset: Option<&str>, tz: &TimeZone) -> Option<Timestamp> {
    let d = date(m.date.as_deref()?)?;
    let t = m.time.as_deref().and_then(time).unwrap_or(Time::midnight());
    resolve(d.to_datetime(t), offset.and_then(self::offset), tz)
}

/// Resolves a DT value (`YYYY[MM[DD[HH[MM[SS[.F]]]]]][&ZZXX]`).
pub fn datetime(raw: &str, offset: Option<&str>, tz: &TimeZone) -> Option<Timestamp> {
    let raw = raw.trim();
    let (body, own) = match raw.get(4..).and_then(|r| r.find(['+', '-'])) {
        Some(i) => (&raw[..i + 4], Some(self::offset(&raw[i + 4..])?)),
        None => (raw, None),
    };
    let d = date(body.get(..body.len().min(8))?)?;
    let t = match body.get(8..) {
        Some(rest) if !rest.is_empty() => time(rest)?,
        _ => Time::midnight(),
    };
    resolve(
        d.to_datetime(t),
        own.or_else(|| offset.and_then(self::offset)),
        tz,
    )
}

/// Start of a calendar day in the default zone.
pub fn day(d: Date, tz: &TimeZone) -> Option<Timestamp> {
    resolve(d.to_datetime(Time::midnight()), None, tz)
}

/// A complete DA value (`YYYYMMDD` or `YYYY.MM.DD`); partial dates give `None`.
pub fn full_date(raw: &str) -> Option<Date> {
    let d = digits(raw)?;
    if d.len() == 8 { date(&d) } else { None }
}

fn resolve(dt: DateTime, offset: Option<Offset>, tz: &TimeZone) -> Option<Timestamp> {
    match offset {
        Some(o) => o.to_timestamp(dt).ok(),
        None => tz.to_ambiguous_timestamp(dt).earlier().ok(),
    }
}

fn digits(raw: &str) -> Option<String> {
    let s = raw.trim();
    let b = s.as_bytes();
    let s = if b.len() == 10 && b[4] == b'.' && b[7] == b'.' {
        s.replace('.', "")
    } else {
        s.to_owned()
    };
    s.bytes().all(|c| c.is_ascii_digit()).then_some(s)
}

fn date(raw: &str) -> Option<Date> {
    let s = digits(raw)?;
    let n = |a: usize, b: usize| s.get(a..b)?.parse::<i8>().ok();
    let year = s.get(..4)?.parse::<i16>().ok()?;
    let (month, day) = match s.len() {
        4 => (1, 1),
        6 => (n(4, 6)?, 1),
        8 => (n(4, 6)?, n(6, 8)?),
        _ => return None,
    };
    Date::new(year, month, day).ok()
}

fn time(raw: &str) -> Option<Time> {
    let s = raw.trim();
    let (whole, frac) = s.split_once('.').unwrap_or((s, ""));
    let whole = whole.replace(':', "");
    let numeric = |x: &str| x.bytes().all(|c| c.is_ascii_digit());
    if !numeric(&whole) || !numeric(frac) || frac.len() > 6 {
        return None;
    }
    let n = |a: usize, b: usize| whole.get(a..b)?.parse::<i8>().ok();
    let (h, m, sec) = match whole.len() {
        2 => (n(0, 2)?, 0, 0),
        4 => (n(0, 2)?, n(2, 4)?, 0),
        6 => (n(0, 2)?, n(2, 4)?, n(4, 6)?),
        _ => return None,
    };
    let nanos = if frac.is_empty() {
        0
    } else {
        format!("{frac:0<9}").parse().ok()?
    };
    Time::new(h, m, sec, nanos).ok()
}

fn offset(raw: &str) -> Option<Offset> {
    let s = raw.trim();
    let sign = match s.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let hm = s.get(1..)?;
    if hm.len() != 4 || !hm.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (h, m): (i32, i32) = (hm[..2].parse().ok()?, hm[2..].parse().ok()?);
    if h > 14 || m >= 60 {
        return None;
    }
    Offset::from_seconds(sign * (h * 3600 + m * 60)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(date: &str, time: Option<&str>) -> Moment {
        Moment {
            date: Some(date.into()),
            time: time.map(Into::into),
        }
    }

    fn ts(s: &str) -> Timestamp {
        s.parse().expect("valid timestamp")
    }

    #[test]
    fn partial_and_legacy_values() {
        let utc = TimeZone::UTC;
        assert_eq!(
            moment(&at("2024", None), None, &utc),
            Some(ts("2024-01-01T00:00:00Z"))
        );
        assert_eq!(
            moment(&at("202403", Some("10")), None, &utc),
            Some(ts("2024-03-01T10:00:00Z"))
        );
        let legacy = moment(&at("2024.03.01", Some("10:15:30")), None, &utc);
        assert_eq!(legacy, Some(ts("2024-03-01T10:15:30Z")));
        let frac = moment(&at("20240301", Some("101500.123")), None, &utc);
        assert_eq!(frac, Some(ts("2024-03-01T10:15:00.123Z")));
        let old = moment(&at("19650720", Some("0800")), None, &utc);
        assert_eq!(old, Some(ts("1965-07-20T08:00:00Z")));
    }

    #[test]
    fn invalid_values() {
        let utc = TimeZone::UTC;
        assert_eq!(moment(&at("20241399", None), None, &utc), None);
        assert_eq!(moment(&at("2024-03-01", None), None, &utc), None);
        assert_eq!(
            moment(&at("2024", Some("2561")), None, &utc),
            Some(ts("2024-01-01T00:00:00Z"))
        );
        assert_eq!(datetime("2023é", None, &utc), None);
        assert_eq!(datetime("20230102+2500", None, &utc), None);
        assert_eq!(full_date("2023"), None);
        assert_eq!(full_date("2023.06.10"), Some(Date::constant(2023, 6, 10)));
    }

    #[test]
    fn zone_precedence() {
        let plus5 = TimeZone::fixed(Offset::constant(5));
        let own = datetime("20230102030405.123+0100", Some("-0500"), &plus5);
        assert_eq!(own, Some(ts("2023-01-02T02:04:05.123Z")));
        assert_eq!(
            datetime("20230102", Some("-0500"), &plus5),
            Some(ts("2023-01-02T05:00:00Z"))
        );
        let attr = moment(&at("20240301", Some("1015")), Some("+0100"), &plus5);
        assert_eq!(attr, Some(ts("2024-03-01T09:15:00Z")));
        let default = moment(&at("20240301", Some("1015")), Some("bad"), &plus5);
        assert_eq!(default, Some(ts("2024-03-01T05:15:00Z")));
    }

    #[test]
    fn ambiguous_local_time_takes_the_earlier_instant() {
        let cet = TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").expect("valid POSIX zone");
        let fold = moment(&at("20241027", Some("0230")), None, &cet);
        assert_eq!(fold, Some(ts("2024-10-27T00:30:00Z")));
        assert!(moment(&at("20240331", Some("0230")), None, &cet).is_some());
    }
}
