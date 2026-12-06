use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ext4_to_ntfs::ext4::{Ext4Reader, InodeTime, InodeTimes};

const EXT4_ROOT: u32 = 2;
const EPOCH_DELTA: i64 = 11_644_473_600;
const TICKS_PER_SECOND: u64 = 10_000_000;

fn from_filetime(ticks: u64) -> io::Result<InodeTime> {
    let seconds = (ticks / TICKS_PER_SECOND) as i64 - EPOCH_DELTA;
    if !(i64::from(i32::MIN)..=0x37fff_ffff).contains(&seconds) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "NTFS timestamp is outside the ext4 timestamp range",
        ));
    }
    Ok(InodeTime {
        seconds,
        nanos: (ticks % TICKS_PER_SECOND) as u32 * 100,
    })
}

fn read_source_times(path: &Path) -> io::Result<InodeTimes> {
    let raw = xattr::get(path, "system.ntfs_times")?
        .filter(|raw| raw.len() == 32)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing NTFS timestamps"))?;
    let mut times = raw.chunks_exact(8).map(|bytes| {
        from_filetime(u64::from_ne_bytes(
            bytes.try_into().expect("eight-byte timestamp"),
        ))
    });
    let [created, modified, accessed, changed] =
        std::array::from_fn(|_| times.next().expect("four timestamps"));
    Ok(InodeTimes {
        created: created?,
        modified: modified?,
        accessed: accessed?,
        changed: changed?,
    })
}

fn write_time(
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

fn record_timestamps(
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

fn read_directory_matches(
    reader: &Ext4Reader<'_>,
    source_path: &Path,
    target_inode: u32,
    pending: &mut Vec<(PathBuf, u32)>,
) -> io::Result<()> {
    let mut target: HashMap<_, _> = reader
        .directory_entries(target_inode)?
        .into_iter()
        .collect();
    for item in source_path.read_dir()? {
        let item = item?;
        let name = item.file_name();
        let name = name.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid UTF-8 in NTFS mount name",
            )
        })?;
        let inode = target.remove(name).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("ext4 image is missing {}", item.path().display()),
            )
        })?;
        pending.push((item.path(), inode));
    }
    if target_inode == EXT4_ROOT {
        target.remove("lost+found");
    }
    if !target.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ext4 image has unexpected directory entries",
        ));
    }
    Ok(())
}

pub fn copy_and_verify(
    root: &Path,
    image: &File,
    image_path: &Path,
    verify_data: bool,
) -> io::Result<()> {
    let reader = Ext4Reader::open(image, image.metadata()?.len())?;
    let mut script =
        tempfile::NamedTempFile::new_in(image_path.parent().expect("absolute staging file"))?;
    let mut commands = BufWriter::new(script.as_file_mut());
    let mut pending = vec![(root.to_path_buf(), EXT4_ROOT)];
    let mut new_times = Vec::new();
    let mut by_source_inode = HashMap::new();
    let mut by_target_inode = HashMap::new();
    let mut buffers = Box::new([[0; 65536]; 2]);

    while let Some((source_path, inode)) = pending.pop() {
        let metadata = source_path.symlink_metadata()?;
        let source_ino = metadata.ino();
        if let Some(previous) = by_source_inode.insert(source_ino, inode) {
            if inode != previous || metadata.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("ext4 link mapping differs at {}", source_path.display()),
                ));
            }
            continue;
        }
        if by_target_inode.insert(inode, source_ino).is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unrelated NTFS entries share an ext4 inode",
            ));
        }
        let desired = read_source_times(&source_path).map_err(|err| {
            io::Error::new(err.kind(), format!("{}: {err}", source_path.display()))
        })?;
        let old = reader.inode_times(inode)?;
        if old != desired {
            record_timestamps(&mut commands, inode, old, desired)?;
            new_times.push((inode, desired));
        }
        if metadata.is_dir() {
            read_directory_matches(&reader, &source_path, inode, &mut pending)?;
        } else if metadata.is_symlink() {
            let destination = source_path.read_link()?;
            reader.verify_symlink(inode, destination.as_os_str().as_bytes())?;
        } else if verify_data && metadata.is_file() {
            reader
                .verify_regular_file(
                    inode,
                    metadata.len(),
                    &mut File::open(&source_path)?,
                    &mut buffers,
                )
                .map_err(|err| {
                    io::Error::new(err.kind(), format!("{}: {err}", source_path.display()))
                })?;
        }
    }
    commands.flush()?;
    drop(commands);
    if new_times.is_empty() {
        return Ok(());
    }

    let output = Command::new("debugfs")
        .args(["-w", "-f"])
        .arg(script.path())
        .arg(image_path)
        .stdout(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "debugfs timestamp update failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    for (inode, desired) in new_times {
        if reader.inode_times(inode)? != desired {
            return Err(io::Error::other(format!(
                "could not preserve timestamps on ext4 inode {inode}: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
    }
    Ok(())
}
