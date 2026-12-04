//! Domain model and backend contract for dicomfs.

pub mod attributes;
mod backend;
mod cert;
mod model;
mod query;
mod uid;
mod upload;

pub use backend::{Backend, BackendError, BackendId, Blob, Clock, Sink, SystemClock};
pub use cert::ClientCert;
pub use model::{Instance, InstanceKey, Listing, Moment, Patient, PatientKey, Series, Study};
pub use query::{DateRange, Field, PatientQuery, StudyQuery};
pub use uid::{Uid, UidError};
pub use upload::{Invalid, Item, Receipt, Source, Upload, UploadError, identify, validate};
