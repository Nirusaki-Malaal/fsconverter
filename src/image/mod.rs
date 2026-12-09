//! Shared image checks, staging, publication, and identity verification.

pub mod bitmap;
pub(crate) mod block;
pub mod checks;
pub mod file_blocks;
pub mod inode_pairs;
pub mod io;
// The internal-free-space backup backend is unfinished and locked out of
// production builds. Its implementation remains available to unit tests.
#[cfg(test)]
mod metadata_replay;
#[cfg(test)]
mod metadata_store;
pub mod partition_conversion;
pub mod partition_journal;
pub mod partition_preflight;
pub mod partition_snapshot;
pub mod partition_transaction;
mod snapshot_changes;
