#![forbid(unsafe_code)]

pub mod adapters;
pub mod engine;
pub mod filesystems;
pub mod image;
mod metadata;

// Keep existing library imports valid after moving the implementations.
pub use engine::ext4_to_ntfs as ntfs_conversion;
pub use filesystems::ext4;
pub use filesystems::ntfs::{
    dos_attributes, mount as ntfs_mount, times as ntfs_times, timestamp_manifest,
};
pub use image::{bitmap, checks as filesystem_checks, inode_pairs, io as image_io};
