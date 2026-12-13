//! Verified metadata changes ready for on-partition replay.
use super::{bitmap::BitSet, metadata_replay::Change};
use std::path::PathBuf;
pub(crate) struct StagedTemplate {
    pub _scratch: tempfile::TempDir,
    pub path: PathBuf,
    pub size: u64,
    pub payload: BitSet,
    /// File blocks whose content must not be rewritten. Resident values that
    /// have to be materialized are deliberately absent from this map.
    pub protected: BitSet,
    pub source_free: BitSet,
    pub destination_free: BitSet,
    pub changes: Vec<Change>,
}
