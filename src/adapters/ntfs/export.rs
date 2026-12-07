use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::filesystems::ext4::{Ext4ScanResult, FsNodeKind, EXT4_ROOT_INO};
use crate::image::checks::ext4_quota_features;

use super::super::invalid;
use super::{loses_posix_permissions, MAX_LINK_NAMES};

#[derive(Default)]
struct ExportOmissions {
    symlinks: usize,
    special: usize,
}

impl ExportOmissions {
    fn check(&self, allow_skipped: bool, error: io::ErrorKind) -> io::Result<()> {
        if allow_skipped || (self.symlinks == 0 && self.special == 0) {
            return Ok(());
        }
        Err(io::Error::new(
            error,
            format!(
                "conversion would omit {} symlinks and {} special files. Pass --allow-skipped to permit this",
                self.symlinks, self.special
            ),
        ))
    }
}

pub fn plan_ext4_export(
    scan: &Ext4ScanResult,
    allow_skipped: bool,
    allow_lossy_metadata: bool,
) -> io::Result<()> {
    let omissions = ExportOmissions {
        symlinks: scan
            .nodes
            .values()
            .filter(|node| matches!(node.kind, FsNodeKind::Symlink))
            .count(),
        special: scan.skipped_special,
    };
    omissions.check(allow_skipped, io::ErrorKind::Unsupported)?;

    let mut losses = Vec::new();
    if let Some(features) = ext4_quota_features(scan.superblock.feature_ro_compat) {
        losses.push(format!("{features} cannot be retained"));
    }
    // Retain lost+found like any other directory. Its conventional mode
    // of 0700 is a formatter default in addition to ordinary mode 0755.
    let recovery_inode = match scan.nodes.get(&EXT4_ROOT_INO).map(|node| &node.kind) {
        Some(FsNodeKind::Dir { children }) => children
            .iter()
            .find_map(|(name, inode)| (name == "lost+found").then_some(*inode)),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid ext4 root directory",
            ))
        }
    };

    let metadata_loss = scan
        .nodes
        .iter()
        .filter(|&(&inode, node)| {
            let directory = match node.kind {
                FsNodeKind::Dir { .. } => true,
                FsNodeKind::File { .. } => false,
                FsNodeKind::Symlink => return false,
            };
            let meta = node.metadata;
            loses_posix_permissions(
                meta.mode,
                meta.uid,
                meta.gid,
                directory,
                Some(inode) == recovery_inode,
            ) || meta.xattrs
                || meta.nonportable_flags
        })
        .count();

    if metadata_loss > 0 {
        losses.push(format!(
            "{} inodes have extended attributes or non-default POSIX ownership, modes, or inode protection flags",
            metadata_loss
        ));
    }
    if scan.preallocated_files > 0 {
        losses.push(format!(
            "{} files have preallocated ranges",
            scan.preallocated_files
        ));
    }
    if scan.verity_files > 0 {
        losses.push(format!(
            "{} files have fs-verity integrity protection",
            scan.verity_files
        ));
    }

    if !losses.is_empty() {
        let message = losses.join(". ");
        if !allow_lossy_metadata {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{message}. Pass --allow-lossy-metadata to permit conversion"),
            ));
        }
        eprintln!("WARNING: {message}. NTFS output will omit those metadata");
    }
    Ok(())
}

pub fn plan_mounted_export(root: &Path, allow_skipped: bool) -> io::Result<()> {
    let mut omissions = ExportOmissions::default();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in dir.read_dir()? {
            let entry = entry?;
            if entry.file_name().to_str().is_none() {
                let path = entry.path();
                let relative = path.strip_prefix(root).map_err(io::Error::other)?;
                return Err(invalid(format!(
                    "NTFS export filename is not valid UTF-8: {relative:?}"
                )));
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_symlink() {
                omissions.symlinks += 1;
            } else if !kind.is_file() {
                omissions.special += 1;
            } else if entry.metadata()?.nlink() > MAX_LINK_NAMES {
                let path = entry.path();
                let relative = path.strip_prefix(root).map_err(io::Error::other)?;
                return Err(invalid(format!(
                    "{relative:?} exceeds the NTFS hard-link limit of {MAX_LINK_NAMES}"
                )));
            }
        }
    }
    omissions.check(allow_skipped, io::ErrorKind::InvalidInput)
}
