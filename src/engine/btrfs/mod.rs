mod conversion;
mod mount;
mod ntfs_import;
mod protection;
mod reservations;
mod timestamps;
mod tree_metadata;
mod xattr_geometry;

pub use conversion::{run, stage_ext4_partition};
pub(crate) use conversion::{stage_btrfs_to_ext4, stage_btrfs_to_ntfs, stage_ntfs_to_btrfs};

use std::io;
use std::path::PathBuf;

use crate::adapters::Filesystem;

pub struct Options {
    pub image: PathBuf,
    pub destination: Filesystem,
    pub size_bytes: Option<u64>,
    pub label: Option<String>,
    pub user_mapping: Option<PathBuf>,
    pub commit: bool,
    pub allow_skipped: bool,
    pub allow_lossy_metadata: bool,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
