//! Source metadata consumed by destination compatibility rules.

/// POSIX metadata on a file or directory. Readers identify the attributes
/// and inode flags that need translation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PosixMetadata {
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub xattrs: bool,
    pub nonportable_flags: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PosixEntry {
    pub metadata: PosixMetadata,
    pub directory: bool,
    pub recovery_directory: bool,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct OmittedEntries {
    pub symlinks: usize,
    pub special: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InodeTime {
    pub seconds: i64,
    pub nanos: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InodeTimes {
    pub accessed: InodeTime,
    pub modified: InodeTime,
    pub changed: InodeTime,
    pub created: InodeTime,
}

pub(crate) mod streams;
