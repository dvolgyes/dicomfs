use std::{collections::BTreeMap, sync::Arc};

use crate::domain::{Instance, InstanceKey, Series, Study, Uid, attributes};
use dicom_object::{FileDicomObject, InMemDicomObject, OpenFileOptions};

/// In-memory DICOM archive: the expected server content in tests.
///
/// Records are derived from the stored files, and study and series counts are computed
/// from the content, as a server reports them.
#[derive(Debug, Clone, Default)]
pub struct Archive {
    studies: BTreeMap<Uid, StudyNode>,
}

#[derive(Debug, Clone)]
struct StudyNode {
    study: Study,
    series: BTreeMap<Uid, SeriesNode>,
}

#[derive(Debug, Clone)]
struct SeriesNode {
    series: Series,
    instances: BTreeMap<Uid, (Instance, Arc<[u8]>)>,
}

impl Archive {
    /// Builds an archive from Part 10 files.
    pub fn from_files(files: impl IntoIterator<Item = Vec<u8>>) -> Result<Self, String> {
        let mut a = Self::default();
        for f in files {
            a.insert(f)?;
        }
        Ok(a)
    }

    /// The standard fixture.
    pub fn standard() -> Self {
        Self::from_files(crate::testkit::fixture::standard())
            .expect("the standard fixture is valid")
    }

    /// Stores a Part 10 file, replacing an instance with the same UIDs.
    pub fn insert(&mut self, file: Vec<u8>) -> Result<InstanceKey, String> {
        let o = parse(&file)?;
        let study = attributes::study(&o).map_err(|e| e.to_string())?;
        let series = attributes::series(&o).map_err(|e| e.to_string())?;
        let instance = attributes::instance(&o).map_err(|e| e.to_string())?;
        let key = instance.key.clone();
        let s = self
            .studies
            .entry(study.uid.clone())
            .or_insert_with(|| StudyNode {
                study,
                series: BTreeMap::new(),
            });
        let se = s
            .series
            .entry(series.uid.clone())
            .or_insert_with(|| SeriesNode {
                series,
                instances: BTreeMap::new(),
            });
        se.instances
            .insert(key.instance.clone(), (instance, file.into()));
        Ok(key)
    }

    /// Deletes an instance, and its series and study when they become empty. Returns whether
    /// the instance existed.
    pub fn remove(&mut self, key: &InstanceKey) -> bool {
        let Some(s) = self.studies.get_mut(&key.study) else {
            return false;
        };
        let Some(se) = s.series.get_mut(&key.series) else {
            return false;
        };
        let found = se.instances.remove(&key.instance).is_some();
        if se.instances.is_empty() {
            s.series.remove(&key.series);
        }
        if s.series.is_empty() {
            self.studies.remove(&key.study);
        }
        found
    }

    /// Study records, ordered by UID.
    pub fn studies(&self) -> Vec<Study> {
        self.studies.values().map(StudyNode::record).collect()
    }

    /// Series records of a study, ordered by UID. Empty for an unknown study.
    pub fn series(&self, study: &Uid) -> Vec<Series> {
        self.studies
            .get(study)
            .map(|s| s.series.values().map(SeriesNode::record).collect())
            .unwrap_or_default()
    }

    /// Instance records of a series, ordered by UID. Empty for an unknown series.
    pub fn instances(&self, study: &Uid, series: &Uid) -> Vec<Instance> {
        self.node(study, series)
            .map(|se| se.instances.values().map(|(i, _)| i.clone()).collect())
            .unwrap_or_default()
    }

    pub fn content(&self, key: &InstanceKey) -> Option<Arc<[u8]>> {
        let (_, c) = self
            .node(&key.study, &key.series)?
            .instances
            .get(&key.instance)?;
        Some(c.clone())
    }

    /// Keys of all instances, in study, series and instance UID order.
    pub fn keys(&self) -> Vec<InstanceKey> {
        self.studies
            .values()
            .flat_map(|s| s.series.values())
            .flat_map(|se| se.instances.values().map(|(i, _)| i.key.clone()))
            .collect()
    }

    fn node(&self, study: &Uid, series: &Uid) -> Option<&SeriesNode> {
        self.studies.get(study)?.series.get(series)
    }
}

impl StudyNode {
    fn record(&self) -> Study {
        let mut modalities: Vec<String> = self
            .series
            .values()
            .filter_map(|se| se.series.modality.clone())
            .collect();
        modalities.sort();
        modalities.dedup();
        let instances = self
            .series
            .values()
            .map(|se| se.instances.len())
            .sum::<usize>();
        Study {
            modalities,
            series_count: u32::try_from(self.series.len()).ok(),
            instance_count: u32::try_from(instances).ok(),
            ..self.study.clone()
        }
    }
}

impl SeriesNode {
    fn record(&self) -> Series {
        Series {
            instance_count: u32::try_from(self.instances.len()).ok(),
            ..self.series.clone()
        }
    }
}

fn parse(file: &[u8]) -> Result<FileDicomObject<InMemDicomObject>, String> {
    let body = file
        .get(128..)
        .filter(|b| b.starts_with(b"DICM"))
        .unwrap_or(file);
    OpenFileOptions::new()
        .from_reader(body)
        .map_err(|e| e.to_string())
}
