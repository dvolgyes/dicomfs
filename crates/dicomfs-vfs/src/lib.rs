//! Virtual directory tree of dicomfs, independent of FUSE.
//!
//! The tree maps [`Node`]s to entries, attributes and content over a
//! [`Backend`](dicomfs_core::Backend). It does not cache; caching is a backend decorator.

pub mod filter;
pub mod naming;
mod node;
pub mod time;
mod tree;
pub mod upload;
pub mod yaml;

pub use node::{Anchor, Attr, Content, Entry, Kind, Node};
pub use tree::{Options, TRUNCATED, Tree};
