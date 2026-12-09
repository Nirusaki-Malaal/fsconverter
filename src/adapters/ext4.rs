use std::fs::File;
use std::io;
use std::path::Path;

use crate::filesystems::ext4::{Ext4Reader, InodeTime};
use crate::image::checks::check_ext4;

pub fn check(path: &Path) -> io::Result<()> {
    check_ext4(path)
}

pub fn open(file: &File, bytes: u64) -> io::Result<Ext4Reader<'_>> {
    Ext4Reader::open(file, bytes)
}

pub(super) const MAX_NAME_BYTES: usize = 255;

pub(super) fn accepts_label(label: &str) -> bool {
    label.len() <= 16
}

pub(super) fn accepts_timestamp(time: InodeTime) -> bool {
    time.fits_ext4()
}

pub(super) fn check_import_entry(path: &Path, kind: std::fs::FileType) -> io::Result<()> {
    if path == Path::new("lost+found") && !kind.is_dir() {
        return Err(super::invalid(
            "the source has a non-directory named lost+found at its root",
        ));
    }
    Ok(())
}

/// Read each ext4 inode once and report POSIX metadata independent of the destination.
pub(crate) fn posix_entries(
    scan: &crate::filesystems::ext4::Ext4ScanResult,
) -> io::Result<impl Iterator<Item = crate::metadata::PosixEntry> + '_> {
    use crate::filesystems::ext4::{FsNodeKind, EXT4_ROOT_INO};
    use crate::metadata::PosixEntry;

    let Some(FsNodeKind::Dir { children }) = scan.nodes.get(&EXT4_ROOT_INO).map(|node| &node.kind)
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid ext4 root directory",
        ));
    };
    let recovery_inode = children
        .iter()
        .find_map(|(name, inode)| (name == "lost+found").then_some(*inode));
    Ok(scan.nodes.iter().filter_map(move |(&inode, node)| {
        let directory = match node.kind {
            FsNodeKind::Dir { .. } => true,
            FsNodeKind::File { .. } => false,
            FsNodeKind::Symlink => return None,
        };
        Some(PosixEntry {
            metadata: node.metadata,
            directory,
            recovery_directory: Some(inode) == recovery_inode,
        })
    }))
}
pub(crate) mod extent_writer;
