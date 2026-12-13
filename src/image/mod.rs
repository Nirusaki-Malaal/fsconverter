//! Shared image checks, staging, publication, and identity verification.

pub mod bitmap;
pub(crate) mod block;
pub mod checks;
pub mod file_blocks;
pub mod inode_pairs;
pub mod io;
// Internal-free-space backup backend: redo records live in blocks that are
// free in both layouts, so staging does not need a contiguous partition tail.
pub(crate) mod free_block_backend;
pub(crate) mod metadata_replay;
pub(crate) mod metadata_store;
pub mod partition_conversion;
pub mod partition_journal;
pub mod partition_preflight;
pub mod partition_snapshot;
pub mod partition_transaction;
mod snapshot_changes;

pub mod partition_prepare;

pub(crate) mod staged_metadata;
pub(crate) mod metadata_capture;
pub(crate) mod allocation;

pub(crate) mod file_extents;
