//! Names of `query/` directories: `Key=Value[,Key=Value]...`.
//!
//! Keys: `PatientName`, `PatientID`, `AccessionNumber`, `StudyDescription`, `Modality`
//! (any modality in the study) and `StudyDate`. Values are DICOM patterns: `*` matches
//! any text and `?` one character. `StudyDate` is a complete date `YYYYMMDD` or a range
//! `YYYYMMDD-YYYYMMDD`. A name that breaks a rule selects nothing, before any server call.

use std::collections::BTreeMap;

use crate::domain::{DateRange, Field, StudyQuery};

use crate::vfs::time;

/// Longest value, in bytes: the limit of the LO value representation.
const MAX_VALUE: usize = 64;

/// The conditions a `query/` directory name selects.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Filter {
    pub dates: Option<DateRange>,
    pub patterns: BTreeMap<Field, String>,
}

impl Filter {
    /// Parses a directory name; `None` if it breaks a rule or repeats a key.
    pub fn parse(name: &str) -> Option<Filter> {
        let mut f = Filter::default();
        for part in name.split(',') {
            let (key, value) = part.split_once('=')?;
            if value.is_empty()
                || value.len() > MAX_VALUE
                || value.chars().any(|c| c.is_control() || c == '\\')
            {
                return None;
            }
            if key == "StudyDate" {
                if f.dates.replace(dates(value)?).is_some() {
                    return None;
                }
                continue;
            }
            let field = field(key)?;
            if f.patterns.insert(field, value.to_owned()).is_some() {
                return None;
            }
        }
        Some(f)
    }

    /// The study query of this filter, up to `limit` studies.
    pub fn query(&self, limit: usize) -> StudyQuery {
        StudyQuery {
            dates: self.dates,
            patterns: self.patterns.clone(),
            ..StudyQuery::all(limit)
        }
    }
}

fn field(key: &str) -> Option<Field> {
    Some(match key {
        "PatientName" => Field::PatientName,
        "PatientID" => Field::PatientId,
        "AccessionNumber" => Field::AccessionNumber,
        "StudyDescription" => Field::StudyDescription,
        "Modality" => Field::Modality,
        _ => return None,
    })
}

fn dates(value: &str) -> Option<DateRange> {
    let (first, last) = value.split_once('-').unwrap_or((value, value));
    let day = |s: &str| (s.len() == 8).then(|| time::full_date(s)).flatten();
    let r = DateRange {
        first: day(first)?,
        last: day(last)?,
    };
    (r.first <= r.last).then_some(r)
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    #[test]
    fn names_select_patterns_and_dates() {
        let f =
            Filter::parse("PatientID=P0*,Modality=CT,StudyDate=20240301-20240331").expect("valid");
        assert_eq!(
            f.patterns,
            BTreeMap::from([
                (Field::PatientId, "P0*".into()),
                (Field::Modality, "CT".into())
            ])
        );
        assert_eq!(
            f.dates,
            Some(DateRange {
                first: date(2024, 3, 1),
                last: date(2024, 3, 31)
            })
        );
        let day = Filter::parse("StudyDate=20240301").expect("valid");
        assert_eq!(day.dates, Some(DateRange::day(date(2024, 3, 1))));
        assert!(day.patterns.is_empty());
        let names = Filter::parse("PatientName=DOE^J?HN*,AccessionNumber=A=1,StudyDescription=x y")
            .expect("valid");
        assert_eq!(names.patterns[&Field::PatientName], "DOE^J?HN*");
        assert_eq!(names.patterns[&Field::AccessionNumber], "A=1");
        let max = format!("PatientID={}", "x".repeat(MAX_VALUE));
        assert!(Filter::parse(&max).is_some());
    }

    #[test]
    fn names_that_break_a_rule_select_nothing() {
        let long = format!("PatientID={}", "x".repeat(MAX_VALUE + 1));
        for bad in [
            "",
            "PatientID",
            "PatientID=",
            "patientid=P1",
            "ReferringPhysicianName=X",
            "StudyInstanceUID=1.2",
            "PatientID=P1,PatientID=P2",
            "StudyDate=20240301,StudyDate=20240302",
            "PatientID=P1,",
            "PatientID=a\\b",
            "PatientID=a\tb",
            "StudyDate=2024",
            "StudyDate=2024.03.01",
            "StudyDate=20240230",
            "StudyDate=20240302-20240301",
            "StudyDate=-20240301",
            "StudyDate=20240301-",
            "StudyDate=*",
            &long,
            "_TRUNCATED_use_dates_or_query",
        ] {
            assert_eq!(Filter::parse(bad), None, "{bad:?}");
        }
    }

    proptest::proptest! {
        #[test]
        fn accepted_names_hold_bounded_printable_values(
            name in "\\PC{0,30}|((PatientName|PatientID|Modality|StudyDate|Other)=[ -~\t]{0,70}[,]?){1,3}"
        ) {
            if let Some(f) = Filter::parse(&name) {
                for v in f.patterns.values() {
                    proptest::prop_assert!(!v.is_empty() && v.len() <= MAX_VALUE);
                    proptest::prop_assert!(!v.chars().any(|c| c.is_control() || c == '\\'));
                    proptest::prop_assert!(!v.contains(','));
                }
                if let Some(d) = f.dates {
                    proptest::prop_assert!(d.first <= d.last);
                }
            }
        }
    }
}
