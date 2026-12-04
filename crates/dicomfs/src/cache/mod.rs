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
//! A store through dicomfs is reported with [`CachedBackend::stored`]: it makes every listing
//! that can hold the instance stale, global listings included, and drops its content.
//!
//! Every validity runs from the completion of the backend answer, by the injected clock.
//! Concurrent requests for the same answer share one backend call. Errors are not kept.
//!
//! An optional [`Disk`] tier keeps answers across mounts: instance content for the disk
//! blob TTL, and the listings of quiet scopes with the activity record of their scope. A
//! stored listing is valid as in memory, from its original completion. It is not used when
//! this mount has seen its scope differently, such as with other counts from a parent listing.
//! Active and global listings never go to disk. Content above the memory item limit passes
//! through both tiers.

mod activity;
mod cached;
mod disk;
mod policy;
mod store;

pub use cached::CachedBackend;
pub use disk::{Disk, DiskOptions, clear};
pub use policy::Policy;
