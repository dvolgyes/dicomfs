//! Caching backend decorator for dicomfs.
//!
//! [`CachedBackend`] wraps a backend and keeps its answers in memory, bounded by size. All
//! cache policy lives here; backends and the virtual tree know nothing about it.
//!
//! - Global listings (all patients, all studies, a date range) stay valid for the global TTL.
//! - Scoped listings (one patient's studies, one study, its series, one series' instances)
//!   stay valid for the active TTL, or for the quiet TTL once their scope has seen no
//!   activity for the quiet window.
//! - Instance content stays until memory pressure evicts it.
//!
//! Activity in a scope is its first listing, or a change: a different listing, or different
//! counts that a parent listing reports for it. A change also counts for the enclosing study
//! and patient, and makes their stored listings stale at once.
//!
//! Every validity runs from the completion of the backend answer, by the injected clock.
//! Concurrent requests for the same answer share one backend call. Errors are not kept.

mod activity;
mod cached;
mod policy;
mod store;

pub use cached::CachedBackend;
pub use policy::Policy;
