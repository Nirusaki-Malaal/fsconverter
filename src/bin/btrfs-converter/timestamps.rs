use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::UNIX_EPOCH;

use ext4_to_ntfs::ext4::timestamp_edit::{apply_script, record_timestamps};
use ext4_to_ntfs::ext4::{Ext4Reader, InodeTime, InodeTimes};

fn inode_time(seconds: i64, nanos: i64, path: &Path) -> io::Result<InodeTime> {
    if !(i64::from(i32::MIN)..=0x37fff_ffff).contains(&seconds)
        || !(0..1_000_000_000).contains(&nanos)
    {
        return Err(super::invalid(format!(
            "timestamp outside the ext4 range on {path:?}"
        )));
    }
    Ok(InodeTime {
        seconds,
        nanos: nanos as u32,
    })
}

pub fn collect(source: &Path, target: &Path) -> io::Result<HashMap<u32, InodeTimes>> {
    let mut pending = vec![source.to_path_buf()];
    let mut times = HashMap::new();
    while let Some(path) = pending.pop() {
        let input = path.symlink_metadata()?;
        if input.is_dir() {
            for entry in path.read_dir()? {
                pending.push(entry?.path());
            }
        }

        let relative = path.strip_prefix(source).map_err(io::Error::other)?;
        let output = target.join(relative).symlink_metadata()?;
        let inode = u32::try_from(output.ino()).map_err(io::Error::other)?;
        let created = input.created().map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("could not read creation time of {relative:?}: {err}"),
            )
        })?;
        let nanos = match created.duration_since(UNIX_EPOCH) {
            Ok(delta) => delta.as_nanos() as i128,
            Err(err) => -(err.duration().as_nanos() as i128),
        };
        let seconds = nanos.div_euclid(1_000_000_000);
        if !(i128::from(i32::MIN)..=0x37fff_ffff).contains(&seconds) {
            return Err(super::invalid(format!(
                "creation timestamp outside the ext4 range on {relative:?}"
            )));
        }
        let desired = InodeTimes {
            created: InodeTime {
                seconds: seconds as i64,
                nanos: nanos.rem_euclid(1_000_000_000) as u32,
            },
            accessed: inode_time(input.atime(), input.atime_nsec(), relative)?,
            modified: inode_time(input.mtime(), input.mtime_nsec(), relative)?,
            changed: inode_time(input.ctime(), input.ctime_nsec(), relative)?,
        };
        if times
            .insert(inode, desired)
            .is_some_and(|previous| previous != desired)
        {
            return Err(io::Error::other(format!(
                "inconsistent timestamps for staged inode {inode}"
            )));
        }
    }
    Ok(times)
}

pub fn apply(image: &Path, times: &HashMap<u32, InodeTimes>) -> io::Result<()> {
    let file = File::open(image)?;
    let reader = Ext4Reader::open(&file, file.metadata()?.len())?;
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
