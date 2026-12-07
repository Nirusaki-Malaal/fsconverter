use ext4_to_ntfs::adapters::Filesystem;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};

use ext4_to_ntfs::ext4::timestamp_edit::{apply_script, record_timestamps};
use ext4_to_ntfs::ext4::{Ext4Reader, InodeTimes};
use ext4_to_ntfs::{dos_attributes, ntfs_times};

const EXT4_ROOT: u32 = 2;
fn read_source_times(path: &Path) -> io::Result<InodeTimes> {
    let times = ntfs_times::read(path)?;
    if [times.created, times.accessed, times.modified, times.changed]
        .into_iter()
        .all(|time| Filesystem::Ext4.accepts_timestamp(time))
    {
        return Ok(times);
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "NTFS timestamp is outside the ext4 timestamp range",
    ))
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

fn record_dos_attributes(
    script: &mut impl Write,
    source: &Path,
    inode: u32,
    reader: &Ext4Reader<'_>,
    regular: bool,
) -> io::Result<Option<(u32, u16)>> {
    let flags = dos_attributes::read_import_flags(source)?;
    if flags == 0 {
        return Ok(None);
    }
    let mut mode = reader.inode_mode(inode)?;
    if regular && flags & dos_attributes::READ_ONLY != 0 {
        mode &= !0o222;
        writeln!(script, "set_inode_field <{inode}> mode 0{mode:o}")?;
    }
    writeln!(
        script,
        "ea_set <{inode}> {} {}",
        dos_attributes::XATTR,
        dos_attributes::encode(flags)
    )?;
    Ok(Some((flags, mode)))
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
    let mut new_attributes = Vec::new();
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
        if let Some((flags, mode)) = record_dos_attributes(
            &mut commands,
            &source_path,
            inode,
            &reader,
            metadata.is_file(),
        )? {
            new_attributes.push((inode, flags, mode));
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
        } else if verify_data {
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
        } else {
            reader
                .verify_regular_file_size(inode, metadata.len())
                .map_err(|err| {
                    io::Error::new(err.kind(), format!("{}: {err}", source_path.display()))
                })?;
        }
    }
    commands.flush()?;
    drop(commands);
    if new_times.is_empty() && new_attributes.is_empty() {
        return Ok(());
    }

    let output = apply_script(image_path, script.path())?;
    for (inode, desired) in new_times {
        if reader.inode_times(inode)? != desired {
            return Err(io::Error::other(format!(
                "could not preserve timestamps on ext4 inode {inode}: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
    }
    for (inode, flags, mode) in new_attributes {
        if reader.inode_dos_attributes(inode)? != flags || reader.inode_mode(inode)? != mode {
            return Err(io::Error::other(format!(
                "could not preserve DOS attributes on ext4 inode {inode}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
    }
    Ok(())
}
