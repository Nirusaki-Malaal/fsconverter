//! Logical file ranges bound to physical 4 KiB disk blocks.

use std::collections::HashMap;

use super::bitmap::BitSet;

#[derive(Debug, PartialEq, Eq)]
pub struct DataRun {
    pub logical_cluster: u64,
    pub disk_cluster: Option<u64>,
    pub clusters: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct FileBlocks {
    pub bytes: u64,
    pub runs: Vec<DataRun>,
}

pub struct SourceBlocks {
    pub payload: BitSet,
    pub files: HashMap<u64, FileBlocks>,
}
