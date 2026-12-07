use std::collections::HashMap;
use std::fs::Metadata;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fs::{utimensat, AtFlags, Timespec, Timestamps, CWD};

fn copy_times(input: &Metadata, output: &Path) -> io::Result<()> {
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
    let current = output.symlink_metadata()?;
    if same_times(input, &current) {
        return Ok(());
    }

    // Native conversion may have already set these flags. The caller restores
    // source flags after metadata updates, before the private stage is published.
    if input.is_file() || input.is_dir() {
        super::protection::clear_write_protection(output)?;
    }
    utimensat(CWD, output, &times, AtFlags::SYMLINK_NOFOLLOW)?;
    if !same_times(input, &output.symlink_metadata()?) {
        return Err(io::Error::other(format!(
            "imported timestamps differ on {output:?}"
        )));
    }
    Ok(())
}

fn same_times(a: &Metadata, b: &Metadata) -> bool {
    (a.atime(), a.atime_nsec(), a.mtime(), a.mtime_nsec())
        == (b.atime(), b.atime_nsec(), b.mtime(), b.mtime_nsec())
}

#[derive(Default)]
pub struct InodePairs {
    source_to_target: HashMap<u64, u64>,
    target_to_source: HashMap<u64, u64>,
}

impl InodePairs {
    /// Return true on the first path for this inode pair.
    pub fn record(&mut self, source: &Metadata, target: u64, path: &Path) -> io::Result<bool> {
        if let Some(&previous) = self.source_to_target.get(&source.ino()) {
            if previous != target || source.is_dir() {
                return Err(io::Error::other(format!(
                    "staged hard-link mapping differs at {path:?}"
                )));
            }
            return Ok(false);
        }
        if self.target_to_source.insert(target, source.ino()).is_some() {
            return Err(io::Error::other(format!(
                "unrelated source entries share a staged inode at {path:?}"
            )));
        }
        self.source_to_target.insert(source.ino(), target);
        Ok(true)
    }
}

/// Restore metadata that rsync cannot carry exactly and check hard-link identity.
pub fn restore(
    source: &Path,
    destination: &Path,
    mut restore_entry: impl FnMut(&Path, &Path, bool) -> io::Result<()>,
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
        if !links.record(&input, target, relative)? {
            continue;
        }
        restore_entry(&path, &output, input.is_file())?;
        copy_times(&input, &output)?;
    }
    Ok(())
}
