use std::fs::File;
use std::io;
use std::path::Path;
use std::process::Command;

use crate::filesystems::ext4::{Ext4Reader, InodeTime};
use crate::image::checks::{check_ext4, read_ext4_layout, Ext4Layout};
use crate::image::io::{run_tool, LockedSource};

pub fn check(path: &Path) -> io::Result<()> {
    check_ext4(path)
}

pub fn open(file: &File, bytes: u64) -> io::Result<Ext4Reader<'_>> {
    Ext4Reader::open(file, bytes)
}

pub fn layout(source: &LockedSource) -> io::Result<Ext4Layout> {
    read_ext4_layout(&source.file)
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

/// Select how the ext4 tree will be populated and where large xattrs will live.
pub enum Population<'a> {
    FromTree(&'a Path),
    MountedCopy,
}

pub fn format(
    image: &Path,
    label: &str,
    inodes: u64,
    population: Population<'_>,
) -> io::Result<()> {
    let mut mkfs = Command::new("mkfs.ext4");
    mkfs.args(["-q", "-b", "4096", "-I", "256", "-m", "0"]);
    match population {
        Population::FromTree(tree) => {
            mkfs.args(["-E", "nodiscard,no_copy_xattrs", "-d"])
                .arg(tree);
        }
        Population::MountedCopy => {
            mkfs.args(["-O", "ea_inode", "-E", "nodiscard"]);
        }
    }
    mkfs.arg("-N").arg(inodes.to_string());
    if !label.is_empty() {
        mkfs.arg("-L").arg(label);
    }
    run_tool(mkfs.arg(image))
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
