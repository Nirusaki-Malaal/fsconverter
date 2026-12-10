use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::adapters::ntfs::ExportPlan;
use crate::filesystems::ntfs::dos_attributes;
use crate::metadata::{PosixEntry, PosixMetadata};

use rustix::fs::{ioctl_getflags, ioctl_setflags, open, IFlags, Mode, OFlags};

const PRESERVED: IFlags = IFlags::IMMUTABLE
    .union(IFlags::APPEND)
    .union(IFlags::NOATIME)
    .union(IFlags::NODUMP)
    .union(IFlags::SYNC)
    .union(IFlags::DIRSYNC);

const OPEN_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const VERITY: IFlags = IFlags::from_bits_retain(0x0010_0000);
const CASEFOLD: IFlags = IFlags::from_bits_retain(0x4000_0000);

fn visit_flags(
    source: &Path,
    mut visit: impl FnMut(&Path, &Metadata, IFlags) -> io::Result<()>,
) -> io::Result<()> {
    let mut pending = vec![source.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = path.symlink_metadata()?;
        let kind = metadata.file_type();
        if kind.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        } else if !kind.is_file() {
            continue;
        }
        let input = open(&path, OPEN_FLAGS, Mode::empty())?;
        let relative = path.strip_prefix(source).map_err(io::Error::other)?;
        visit(relative, &metadata, ioctl_getflags(&input)?)?;
    }
    Ok(())
}

pub fn check_ext4_flags(source: &Path) -> io::Result<()> {
    visit_flags(source, |path, _, flags| {
        if flags.contains(CASEFOLD) {
            return Err(super::invalid(format!(
                "casefolded ext4 directory cannot retain case-insensitive lookup on Btrfs: {path:?}"
            )));
        }
        if flags.contains(IFlags::JOURNALING) {
            return Err(super::invalid(format!(
                "ext4 journal-data flag (+j) on {path:?} cannot be preserved on Btrfs"
            )));
        }
        if flags.contains(VERITY) {
            return Err(super::invalid(format!(
                "fs-verity integrity protection on {path:?} cannot be retained"
            )));
        }
        Ok(())
    })
}

pub fn check_btrfs_flags(
    source: &Path,
    to_ntfs: bool,
    allow_permissions_loss: bool,
) -> io::Result<()> {
    let mut seen = HashSet::new();
    let mut plan = ExportPlan::default();
    visit_flags(source, |path, metadata, flags| {
        if flags.contains(VERITY) {
            return Err(super::invalid(format!(
                "fs-verity integrity protection on {path:?} cannot be retained"
            )));
        }
        if flags.contains(IFlags::COMPRESSED)
            || xattr::get(source.join(path), "btrfs.compression")?.is_some()
        {
            return Err(super::invalid(format!(
                "Btrfs compression policy on {path:?} cannot be retained"
            )));
        }
        if flags.contains(IFlags::NOCOW) {
            return Err(super::invalid(format!(
                "Btrfs no-copy-on-write flag (+C) on {path:?} cannot be preserved"
            )));
        }
        if to_ntfs && flags.contains(IFlags::DIRSYNC) {
            return Err(super::invalid(format!(
                "Btrfs directory synchronous-update flag (+D) on {path:?} cannot be preserved on NTFS"
            )));
        }
        if to_ntfs && seen.insert(metadata.ino()) {
            plan.record_posix(PosixEntry {
                metadata: PosixMetadata {
                    mode: (metadata.mode() & 0o7777) as u16,
                    uid: metadata.uid(),
                    gid: metadata.gid(),
                    xattrs: has_exported_xattrs(&source.join(path))?,
                    nonportable_flags: flags.intersects(PRESERVED),
                },
                directory: metadata.is_dir(),
                recovery_directory: path == Path::new("lost+found"),
            });
        }
        Ok(())
    })?;
    plan.check_metadata(allow_permissions_loss, io::ErrorKind::InvalidInput)
}

fn has_exported_xattrs(path: &Path) -> io::Result<bool> {
    Ok(xattr::list(path)?.any(|name| {
        let bytes = name.as_encoded_bytes();
        bytes != b"btrfs.compression"
            && bytes != dos_attributes::XATTR.as_bytes()
            && bytes != crate::metadata::streams::XATTR.as_bytes()
            && (!bytes.starts_with(b"system.")
                || matches!(
                    bytes,
                    b"system.posix_acl_access" | b"system.posix_acl_default"
                ))
    }))
}

const WRITE_PROTECTION: IFlags = IFlags::IMMUTABLE.union(IFlags::APPEND);

pub fn clear_write_protection(root: &Path) -> io::Result<()> {
    let fd = open(root, OPEN_FLAGS, Mode::empty())?;
    let flags = ioctl_getflags(&fd)?;
    if flags.intersects(WRITE_PROTECTION) {
        ioctl_setflags(&fd, flags - WRITE_PROTECTION)?;
    }
    Ok(())
}

pub fn preserve(source: &Path, destination: &Path) -> io::Result<()> {
    visit_flags(source, |relative, _, flags| {
        let desired = flags & PRESERVED;
        if desired.is_empty() {
            return Ok(());
        }
        let output = open(destination.join(relative), OPEN_FLAGS, Mode::empty())?;
        let current = ioctl_getflags(&output)?;
        if current & PRESERVED != desired {
            ioctl_setflags(&output, (current - PRESERVED) | desired).map_err(|err| {
                io::Error::other(format!(
                    "could not copy inode flags on {}: {err}",
                    relative.display()
                ))
            })?;
            if ioctl_getflags(&output)? & PRESERVED != desired {
                return Err(io::Error::other(format!(
                    "inode flags differ on staged file {}",
                    relative.display()
                )));
            }
        }
        Ok(())
    })
}
