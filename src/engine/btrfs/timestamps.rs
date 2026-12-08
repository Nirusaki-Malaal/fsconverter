use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::filesystems::ext4::timestamp_edit::{apply_script, record_timestamps};
use crate::filesystems::ext4::{Ext4Reader, InodeTime, InodeTimes};
use crate::filesystems::ntfs::timestamp_manifest::TimestampManifest;

use crate::adapters::Filesystem;

use crate::image::inode_pairs::InodePairs;

fn checked_time(
    seconds: i64,
    nanos: u32,
    field: &str,
    path: &Path,
    destination: Filesystem,
) -> io::Result<InodeTime> {
    let time = InodeTime { seconds, nanos };
    if !destination.accepts_timestamp(time) {
        return Err(super::invalid(format!(
            "{field} timestamp outside the {destination} range on {path:?}"
        )));
    }
    Ok(time)
}

pub(super) fn source_times(
    input: &Metadata,
    path: &Path,
    destination: Filesystem,
) -> io::Result<InodeTimes> {
    let created = input.created().map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("could not read creation time of {path:?}: {err}"),
        )
    })?;
    let nanos = match created.duration_since(UNIX_EPOCH) {
        Ok(delta) => delta.as_nanos() as i128,
        Err(err) => -(err.duration().as_nanos() as i128),
    };
    let seconds = i64::try_from(nanos.div_euclid(1_000_000_000)).map_err(io::Error::other)?;
    Ok(InodeTimes {
        created: checked_time(
            seconds,
            nanos.rem_euclid(1_000_000_000) as u32,
            "creation",
            path,
            destination,
        )?,
        accessed: checked_time(
            input.atime(),
            input.atime_nsec() as u32,
            "access",
            path,
            destination,
        )?,
        modified: checked_time(
            input.mtime(),
            input.mtime_nsec() as u32,
            "modification",
            path,
            destination,
        )?,
        changed: checked_time(
            input.ctime(),
            input.ctime_nsec() as u32,
            "inode change",
            path,
            destination,
        )?,
    })
}

fn visit_source(
    root: &Path,
    mut visitor: impl FnMut(&Metadata, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = path.symlink_metadata()?;
        let relative = path.strip_prefix(root).map_err(io::Error::other)?;
        visitor(&metadata, relative)?;
        if metadata.is_dir() {
            for entry in path.read_dir()? {
                pending.push(entry?.path());
            }
        }
    }
    Ok(())
}

pub fn preflight(source: &Path, destination: Filesystem) -> io::Result<()> {
    let mut checked = HashSet::new();
    visit_source(source, |input, relative| {
        if carries_times(input, destination) && checked.insert(input.ino()) {
            source_times(input, relative, destination)?;
        }
        Ok(())
    })
}

fn carries_times(input: &Metadata, destination: Filesystem) -> bool {
    destination != Filesystem::Ntfs || input.is_file() || input.is_dir()
}

pub fn collect(
    source: &Path,
    target: &Path,
    destination: Filesystem,
) -> io::Result<TimestampManifest> {
    let mut times = HashMap::new();
    let mut links = InodePairs::default();
    visit_source(source, |input, relative| {
        let output = target.join(relative).symlink_metadata()?;
        if links.record(input.ino(), output.ino(), input.is_dir(), relative)?
            && carries_times(input, destination)
        {
            let inode = u32::try_from(output.ino()).map_err(io::Error::other)?;
            times.insert(inode, source_times(input, relative, destination)?);
        }
        Ok(())
    })?;
    Ok(times)
}

pub fn apply(image: &Path, times: &HashMap<u32, InodeTimes>) -> io::Result<()> {
    let mut file = File::open(image)?;
    let size = file.seek(SeekFrom::End(0))?;
    let reader = Ext4Reader::open(&file, size)?;
    let script = tempfile::NamedTempFile::new_in(
        image
            .parent()
            .ok_or_else(|| io::Error::other("missing staging directory"))?,
    )?;
    let mut commands = BufWriter::new(script.as_file());
    let mut updates = Vec::new();
    for (&inode, &desired) in times {
        let old = reader.inode_times(inode)?;
        if old != desired {
            record_timestamps(&mut commands, inode, old, desired)?;
            updates.push((inode, desired));
        }
    }
    commands.flush()?;
    drop(commands);
    if updates.is_empty() {
        return Ok(());
    }
    let output = apply_script(image, script.path())?;
    for (inode, desired) in updates {
        if reader.inode_times(inode)? != desired {
            return Err(io::Error::other(format!(
                "could not preserve timestamps on ext4 inode {inode}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
    }
    Ok(())
}
