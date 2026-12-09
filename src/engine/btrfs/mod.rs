mod block_locations;
mod conversion;
mod ext4_export;
pub(crate) mod mount;
mod ntfs_export;
mod ntfs_import;
mod protection;
mod reservations;
mod timestamps;
mod tree_metadata;

pub(crate) use conversion::check_payload_locations;
pub use conversion::stage_ext4_partition;
pub(crate) use ext4_export::stage as stage_to_ext4;
pub(crate) use ntfs_export::stage as stage_to_ntfs;
pub(crate) use ntfs_import::stage as stage_from_ntfs;
pub use protection::check_btrfs_flags;

use std::io;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
