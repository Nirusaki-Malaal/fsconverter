use std::fs::Metadata;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use crate::image::inode_pairs::InodePairs;
use rustix::fs::{chownat, utimensat, AtFlags, Gid, Timespec, Timestamps, Uid, CWD};

pub fn restore_posix_times(_: &Path, output: &Path, input: &Metadata) -> io::Result<()> {
    let times = Timestamps {
        last_access: Timespec {
            tv_sec: input.atime(),
            tv_nsec: input.atime_nsec() as _,
        },
        last_modification: Timespec {
            tv_sec: input.mtime(),
            tv_nsec: input.mtime_nsec() as _,
        },
    };
    set_times(output, &times)
}

pub fn set_times(output: &Path, times: &Timestamps) -> io::Result<()> {
    let current = output.symlink_metadata()?;
    if has_times(&current, times) {
        return Ok(());
    }
    // Native conversion may have set these flags. The ext4 conversion restores
    // them after metadata updates and before publication.
    if current.is_file() || current.is_dir() {
        super::protection::clear_write_protection(output)?;
    }
    utimensat(CWD, output, times, AtFlags::SYMLINK_NOFOLLOW)?;
    if !has_times(&output.symlink_metadata()?, times) {
        return Err(io::Error::other(format!(
            "imported timestamps differ on {output:?}"
        )));
    }
    Ok(())
}

fn has_times(metadata: &Metadata, times: &Timestamps) -> bool {
    metadata.atime() == times.last_access.tv_sec
        && metadata.atime_nsec() == times.last_access.tv_nsec as i64
        && metadata.mtime() == times.last_modification.tv_sec
        && metadata.mtime_nsec() == times.last_modification.tv_nsec as i64
}

/// Restore metadata that rsync cannot carry exactly and check hard-link identity.
pub fn restore(
    source: &Path,
    destination: &Path,
    restore_entry: impl FnMut(&Path, &Path, &Metadata) -> io::Result<()>,
) -> io::Result<()> {
    restore_without_store(source, destination, None, restore_entry)
}

pub(super) fn restore_without_store(
    source: &Path, destination: &Path, store: Option<&Path>,
    mut restore_entry: impl FnMut(&Path, &Path, &Metadata) -> io::Result<()>,
) -> io::Result<()> {
    let mut pending = vec![source.to_owned()];
    let mut links = InodePairs::default();
    while let Some(path) = pending.pop() {
        if store.is_some_and(|store| path.strip_prefix(source).ok() == Some(store)) { continue; }
        let input = path.symlink_metadata()?;
        if input.is_dir() {
            for entry in path.read_dir()? {
                pending.push(entry?.path());
            }
        }
        let relative = path.strip_prefix(source).map_err(io::Error::other)?;
        let output = destination.join(relative);
        let target = output.symlink_metadata()?.ino();
        if !links.record(input.ino(), target, input.is_dir(), relative)? {
            continue;
        }
        restore_entry(&path, &output, &input)?;
    }
    Ok(())
}

pub(super) fn restore_posix(source: &Path, target: &Path, metadata: &Metadata) -> io::Result<()> {
    if metadata.is_file() || metadata.is_dir() {
        super::protection::clear_write_protection(target)?;
    }
    let current = target.symlink_metadata()?;
    if (metadata.uid(), metadata.gid()) != (current.uid(), current.gid()) {
        chownat(
            CWD,
            target,
            Some(Uid::from_raw(metadata.uid())),
            Some(Gid::from_raw(metadata.gid())),
            AtFlags::SYMLINK_NOFOLLOW,
        )?;
    }
    if !metadata.is_symlink() && target.symlink_metadata()?.mode() != metadata.mode() {
        std::fs::set_permissions(
            target,
            std::fs::Permissions::from_mode(metadata.mode() & 0o7777),
        )?;
    }
    for name in xattr::list(source)? {
        let value =
            xattr::get(source, &name)?.ok_or_else(|| super::invalid("source xattr disappeared"))?;
        if xattr::get(target, &name)?.as_deref() != Some(&value) {
            xattr::set(target, &name, &value)?;
        }
        if xattr::get(target, &name)?.as_deref() != Some(&value) {
            return Err(super::invalid(format!(
                "destination did not preserve xattr {name:?} on {source:?}"
            )));
        }
    }
    let restored = target.symlink_metadata()?;
    if (metadata.uid(), metadata.gid(), metadata.mode())
        != (restored.uid(), restored.gid(), restored.mode())
    {
        return Err(super::invalid(format!(
            "destination did not preserve owner or mode on {source:?}"
        )));
    }
    Ok(())
}
