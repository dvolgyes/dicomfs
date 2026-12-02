use jiff::civil::Date;
use serde::{Deserialize, Serialize};

use crate::{PatientKey, Uid};

/// Query for the patient listing.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PatientQuery {
    /// Maximum number of studies that the backend examines or patients it returns.
    pub limit: usize,
}

/// Query for a study listing. All present conditions must match.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StudyQuery {
    pub uid: Option<Uid>,
    pub patient: Option<PatientKey>,
    pub dates: Option<DateRange>,
    /// Maximum number of studies returned.
    pub limit: usize,
}

impl StudyQuery {
    /// All studies, up to `limit`.
    pub fn all(limit: usize) -> Self {
        Self {
            uid: None,
            patient: None,
            dates: None,
            limit,
        }
    }
}

/// Inclusive range of study dates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DateRange {
    pub first: Date,
    pub last: Date,
}

impl DateRange {
    pub fn day(d: Date) -> Self {
        Self { first: d, last: d }
    }

    pub fn contains(&self, d: Date) -> bool {
        self.first <= d && d <= self.last
    }

    /// Whether a DA value is a complete date (`YYYYMMDD`) inside the range. Partial and
    /// invalid values match no range.
    pub fn matches(&self, da: Option<&str>) -> bool {
        da.and_then(full_date).is_some_and(|d| self.contains(d))
    }
}

fn full_date(s: &str) -> Option<Date> {
    if s.len() != 8 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Date::new(
        s[..4].parse().ok()?,
        s[4..6].parse().ok()?,
        s[6..].parse().ok()?,
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    #[test]
    fn only_complete_dates_match() {
        let r = DateRange {
            first: date(2024, 1, 1),
            last: date(2024, 12, 31),
        };
        assert!(r.matches(Some("20240229")));
        assert!(!r.matches(Some("20250101")));
        assert!(!r.matches(Some("2024")));
        assert!(!r.matches(Some("2024.03.01")));
        assert!(!r.matches(Some("20240230")));
        assert!(!r.matches(None));
    }
}
