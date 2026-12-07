use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use ext4_to_ntfs::adapters::ntfs::loses_posix_permissions;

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

pub fn check_ext4_flags(source: &Path, allow_loss: bool) -> io::Result<()> {
    let mut journaling = None;
    let mut verity = None;
    visit_flags(source, |path, _, flags| {
        if flags.contains(CASEFOLD) {
            return Err(super::invalid(format!(
                "casefolded ext4 directory cannot retain case-insensitive lookup on Btrfs: {:?}",
                path
            )));
        }
        if flags.contains(VERITY) && verity.is_none() {
            verity = Some(path.to_owned());
        }
        if flags.contains(IFlags::JOURNALING) && journaling.is_none() {
            journaling = Some(path.to_owned());
        }
        Ok(())
    })?;
    if let Some(path) = journaling {
        let message =
            format!("ext4 journal-data flag (+j) on {path:?} cannot be preserved on Btrfs");
        confirm_loss(&message, allow_loss)?;
    }
    if let Some(path) = verity {
        confirm_loss(
            &format!("fs-verity integrity protection on {path:?} cannot be retained"),
            allow_loss,
        )?;
    }
    Ok(())
}

pub(super) fn confirm_loss(message: &str, allow_loss: bool) -> io::Result<()> {
    if !allow_loss {
        return Err(super::invalid(format!(
            "{message}. Pass --allow-lossy-metadata to proceed"
        )));
    }
    eprintln!("WARNING: {message}");
    Ok(())
}

pub fn check_btrfs_flags(source: &Path, to_ntfs: bool, allow_loss: bool) -> io::Result<()> {
    let mut reported_verity = false;
    let mut reported_compression = false;
    let mut seen = HashSet::new();
    let mut lost = 0;
    visit_flags(source, |path, metadata, flags| {
        if flags.contains(VERITY) && !reported_verity {
            confirm_loss(
                &format!("fs-verity integrity protection on {path:?} cannot be retained"),
                allow_loss,
            )?;
            reported_verity = true;
        }
        if !reported_compression
            && (flags.contains(IFlags::COMPRESSED)
                || xattr::get(source.join(path), "btrfs.compression")?.is_some())
        {
            confirm_loss(
                &format!("Btrfs compression policy on {path:?} cannot be retained"),
                allow_loss,
            )?;
            reported_compression = true;
        }
        if !allow_loss && flags.contains(IFlags::NOCOW) {
            return Err(super::invalid(format!(
                "Btrfs no-copy-on-write flag (+C) on {:?} cannot be preserved. Pass --allow-lossy-metadata to proceed",
                path
            )));
        }
        if !allow_loss && to_ntfs && flags.contains(IFlags::DIRSYNC) {
            return Err(super::invalid(format!(
                "Btrfs directory synchronous-update flag (+D) on {path:?} cannot be preserved on NTFS. Pass --allow-lossy-metadata to proceed"
            )));
        }
        if to_ntfs && !allow_loss && seen.insert(metadata.ino()) {
            let mode = (metadata.mode() & 0o7777) as u16;
            let recovery = path == Path::new("lost+found");
            if flags.intersects(PRESERVED)
                || loses_posix_permissions(
                    mode,
                    metadata.uid(),
                    metadata.gid(),
                    metadata.is_dir(),
                    recovery,
                )
                || has_exported_xattrs(&source.join(path))?
            {
                lost += 1;
            }
        }
        Ok(())
    })?;
    if lost > 0 {
        return Err(super::invalid(format!(
            "{lost} inodes have extended attributes or non-default POSIX ownership, modes, or inode protection flags. Pass --allow-lossy-metadata to permit conversion"
        )));
    }
    Ok(())
}

fn has_exported_xattrs(path: &Path) -> io::Result<bool> {
    Ok(xattr::list(path)?.any(|name| {
        let bytes = name.as_encoded_bytes();
        bytes != b"btrfs.compression"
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

pub fn clear_write_protections(root: &Path) -> io::Result<()> {
    visit_flags(root, |relative, _, flags| {
        if flags.intersects(WRITE_PROTECTION) {
            let output = open(root.join(relative), OPEN_FLAGS, Mode::empty())?;
            ioctl_setflags(&output, flags - WRITE_PROTECTION)?;
        }
        Ok(())
    })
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
