use jiff::civil::Date;

use crate::{PatientKey, Uid};

/// Query for the patient listing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PatientQuery {
    /// Maximum number of studies that the backend examines or patients it returns.
    pub limit: usize,
}

/// Query for a study listing. All present conditions must match.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
}
