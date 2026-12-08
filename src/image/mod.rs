//! Shared image checks, staging, publication, and identity verification.

pub mod bitmap;
pub(crate) mod block;
pub mod checks;
pub mod inode_pairs;
pub mod io;
pub mod partition_conversion;
pub mod partition_journal;
pub mod partition_preflight;
pub mod partition_snapshot;
pub mod partition_transaction;
