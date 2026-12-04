//! Reference DICOM servers in Docker for the dicomfs integration tests: Orthanc, a TLS
//! proxy, and a pynetdicom SCP.
//!
//! Helpers panic on broken invariants, because a panic is how a test reports failure.

#![allow(clippy::missing_panics_doc)]

pub mod orthanc;
pub mod proxy;
pub mod pynetdicom;
