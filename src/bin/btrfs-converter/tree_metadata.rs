use std::fs::Metadata;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use ext4_to_ntfs::inode_pairs::InodePairs;
use rustix::fs::{utimensat, AtFlags, Timespec, Timestamps, CWD};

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
    mut restore_entry: impl FnMut(&Path, &Path, &Metadata) -> io::Result<()>,
) -> io::Result<()> {
    let mut pending = vec![source.to_owned()];
    let mut links = InodePairs::default();
    while let Some(path) = pending.pop() {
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
