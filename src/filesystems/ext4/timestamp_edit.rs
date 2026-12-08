use std::io::{self, Write};
use std::os::unix::fs::FileTypeExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use super::{InodeTime, InodeTimes};

pub fn write_time(
    command: &mut impl Write,
    inode: u32,
    field: &str,
    time: InodeTime,
) -> io::Result<()> {
    // debugfs accepts unsigned seconds with @. Write the low word and then
    // replace its automatically generated epoch with the source epoch and nanos.
    let low = time.seconds as i32;
    let epoch = (time.seconds - i64::from(low)) >> 32;
    let extra = time.nanos << 2 | epoch as u32;
    writeln!(command, "set_inode_field <{inode}> {field} @{}", low as u32)?;
    writeln!(command, "set_inode_field <{inode}> {field}_extra {extra}")
}

pub fn apply_script(image_path: &Path, script: &Path) -> io::Result<Output> {
    let output = Command::new("debugfs")
        .args(["-w", "-f"])
        .arg(script)
        .arg(image_path)
        .stdout(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "debugfs inode update failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(output)
}

pub(crate) fn inode_edit_script(image: &Path) -> io::Result<tempfile::NamedTempFile> {
    let directory = if image.metadata()?.file_type().is_block_device() {
        // Device node directories can be on a small devtmpfs. Partition edits
        // need scratch space only until the snapshot is verified.
        Path::new("/dev/shm")
    } else {
        image
            .parent()
            .ok_or_else(|| io::Error::other("missing staging directory"))?
    };
    tempfile::NamedTempFile::new_in(directory)
}

pub fn record_timestamps(
    script: &mut impl Write,
    inode: u32,
    old: InodeTimes,
    new: InodeTimes,
) -> io::Result<()> {
    for (field, existing, desired) in [
        ("crtime", old.created, new.created),
        ("mtime", old.modified, new.modified),
        ("atime", old.accessed, new.accessed),
        ("ctime", old.changed, new.changed),
    ] {
        if existing != desired {
            write_time(script, inode, field, desired)?;
        }
    }
    Ok(())
}
