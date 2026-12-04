use std::collections::BTreeMap;

use jiff::civil::Date;
use serde::{Deserialize, Serialize};

use crate::domain::{PatientKey, Study, Uid};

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
    /// Patterns the study attributes must match; see [`StudyQuery::accepts`].
    pub patterns: BTreeMap<Field, String>,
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
            patterns: BTreeMap::new(),
            limit,
        }
    }

    /// Whether `s` meets every condition, as an in-memory archive decides it.
    ///
    /// In a pattern, `*` matches any text and `?` one character; other characters match
    /// themselves. `PatientName` ignores case. An absent attribute matches no pattern.
    /// Servers decide by their own DICOM matching rules, which can differ in details such
    /// as case.
    pub fn accepts(&self, s: &Study) -> bool {
        self.uid.as_ref().is_none_or(|u| *u == s.uid)
            && self.patient.as_ref().is_none_or(|p| *p == s.patient)
            && self.dates.is_none_or(|r| r.matches(s.at.date.as_deref()))
            && self.patterns.iter().all(|(f, p)| f.accepts(p, s))
    }
}

/// A study attribute that a [`StudyQuery`] can match with a pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Field {
    PatientName,
    PatientId,
    AccessionNumber,
    StudyDescription,
    /// Any value of `ModalitiesInStudy`.
    Modality,
}

impl Field {
    pub const ALL: [Field; 5] = [
        Field::PatientName,
        Field::PatientId,
        Field::AccessionNumber,
        Field::StudyDescription,
        Field::Modality,
    ];

    /// The DICOM keyword of the attribute that the server matches.
    pub fn keyword(self) -> &'static str {
        match self {
            Field::PatientName => "PatientName",
            Field::PatientId => "PatientID",
            Field::AccessionNumber => "AccessionNumber",
            Field::StudyDescription => "StudyDescription",
            Field::Modality => "ModalitiesInStudy",
        }
    }

    fn accepts(self, pattern: &str, s: &Study) -> bool {
        let one = |v: Option<&str>| v.is_some_and(|v| wildcard(pattern, v));
        match self {
            Field::PatientName => s
                .patient_name
                .as_deref()
                .is_some_and(|v| wildcard(&pattern.to_lowercase(), &v.to_lowercase())),
            Field::PatientId => one(Some(&s.patient.id)),
            Field::AccessionNumber => one(s.accession.as_deref()),
            Field::StudyDescription => one(s.description.as_deref()),
            Field::Modality => s.modalities.iter().any(|m| wildcard(pattern, m)),
        }
    }
}

/// DICOM wildcard matching of a whole value: `*` is any text, `?` one character.
fn wildcard(pattern: &str, value: &str) -> bool {
    let (pat, val): (Vec<char>, Vec<char>) = (pattern.chars().collect(), value.chars().collect());
    let (mut i, mut j) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while j < val.len() {
        match pat.get(i) {
            Some('*') => {
                star = Some((i, j));
                i += 1;
            }
            Some(&c) if c == '?' || c == val[j] => {
                i += 1;
                j += 1;
            }
            _ => match star {
                Some((si, sj)) => {
                    star = Some((si, sj + 1));
                    i = si + 1;
                    j = sj + 1;
                }
                None => return false,
            },
        }
    }
    pat[i..].iter().all(|&c| c == '*')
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

    fn study() -> Study {
        Study {
            uid: Uid::parse("1.2").expect("UID"),
            patient: PatientKey {
                id: "P001".into(),
                issuer: None,
            },
            patient_name: Some("Doe^John".into()),
            patient_birth_date: None,
            at: crate::domain::Moment {
                date: Some("20240301".into()),
                time: None,
            },
            tz: None,
            description: Some("CHEST CT".into()),
            accession: None,
            modalities: vec!["CT".into(), "SR".into()],
            series_count: None,
            instance_count: None,
        }
    }

    fn query(patterns: &[(Field, &str)]) -> StudyQuery {
        StudyQuery {
            patterns: patterns.iter().map(|&(f, p)| (f, p.to_owned())).collect(),
            ..StudyQuery::all(10)
        }
    }

    #[test]
    fn patterns_match_whole_values_with_wildcards() {
        let s = study();
        let yes = [
            (Field::PatientId, "P001"),
            (Field::PatientId, "P*"),
            (Field::PatientId, "P??1"),
            (Field::PatientName, "doe*"),
            (Field::PatientName, "DOE^JOHN"),
            (Field::StudyDescription, "*CT"),
            (Field::Modality, "SR"),
            (Field::Modality, "C?"),
        ];
        for p in yes {
            assert!(query(&[p]).accepts(&s), "{p:?}");
        }
        let no = [
            (Field::PatientId, "P00"),
            (Field::PatientId, "p001"),
            (Field::PatientId, "P??"),
            (Field::StudyDescription, "chest*"),
            (Field::Modality, "MR"),
            (Field::AccessionNumber, "*"),
        ];
        for p in no {
            assert!(!query(&[p]).accepts(&s), "{p:?}");
        }
        assert!(query(&[(Field::PatientId, "P*"), (Field::Modality, "CT")]).accepts(&s));
        assert!(!query(&[(Field::PatientId, "P*"), (Field::Modality, "MR")]).accepts(&s));
        let dated = StudyQuery {
            dates: Some(DateRange::day(date(2024, 3, 2))),
            ..query(&[(Field::PatientId, "P*")])
        };
        assert!(!dated.accepts(&s));
    }

    fn reference(p: &[char], v: &[char]) -> bool {
        match (p.first(), v.first()) {
            (None, _) => v.is_empty(),
            (Some('*'), _) => reference(&p[1..], v) || (!v.is_empty() && reference(p, &v[1..])),
            (Some(&c), Some(&d)) => (c == '?' || c == d) && reference(&p[1..], &v[1..]),
            (Some(_), None) => false,
        }
    }

    proptest::proptest! {
        #[test]
        fn wildcard_agrees_with_a_recursive_reference(p in "[ab*?]{0,8}", v in "[ab]{0,8}") {
            let (pc, vc): (Vec<char>, Vec<char>) = (p.chars().collect(), v.chars().collect());
            proptest::prop_assert_eq!(wildcard(&p, &v), reference(&pc, &vc));
        }
    }
}
