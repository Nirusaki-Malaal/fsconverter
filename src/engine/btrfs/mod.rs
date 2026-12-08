mod conversion;
mod mount;
mod ntfs_import;
mod protection;
mod reservations;
mod timestamps;
mod tree_metadata;

pub use conversion::stage_ext4_partition;
pub(crate) use conversion::{stage_btrfs_to_ext4, stage_btrfs_to_ntfs, stage_ntfs_to_btrfs};

use std::io;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
