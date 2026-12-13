use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::filesystems::ntfs::timestamp_manifest::TimestampManifest;
use crate::filesystems::ntfs::{dos_attributes, mount::ReadOnlyMount, times as ntfs_times};
use crate::image::inode_pairs::InodePairs;

pub(super) fn verify_ntfs(
    reader: &crate::ext4::Ext4Reader<'_>,
    image: &Path,
    directories: &HashMap<u32, Vec<(String, u32)>>,
    timestamps: Option<&TimestampManifest>,
) -> io::Result<()> {
    let stream_layout = crate::metadata::streams::Layout::scan(&reader.scan()?)?;
    let mut mount = ReadOnlyMount::open(image)?;
    let mut pending = vec![(mount.path().to_path_buf(), 2)];
    let mut links = InodePairs::default();
    let mut buffers = Box::new([[0; 65536]; 2]);
    let mut stream_jobs = Vec::new();
    while let Some((path, inode)) = pending.pop() {
        let stat = path.symlink_metadata()?;
        if !links.record(u64::from(inode), stat.ino(), stat.is_dir(), &path)? {
            continue;
        }
        if stream_layout.streams.contains_key(&inode) {
            stream_jobs.push((inode, stat.ino()));
        } else {
            check_stream_names(inode, &stream_layout, &path)?;
        }
        if let Some(expected) = timestamps.and_then(|times| times.get(&inode)) {
            let actual = ntfs_times::read(&path)?;
            let wanted = [
                expected.created,
                expected.modified,
                expected.accessed,
                expected.changed,
            ]
            .map(ntfs_times::at_ntfs_precision);
            if wanted
                != [
                    actual.created,
                    actual.modified,
                    actual.accessed,
                    actual.changed,
                ]
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("staged NTFS timestamps differ at {path:?}"),
                ));
            }
        }
        let expected_flags = reader.inode_dos_attributes(inode)?;
        if expected_flags != 0 && dos_attributes::read_import_flags(&path)? != expected_flags {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("NTFS DOS attributes differ at {}", path.display()),
            ));
        }
        if let Some(children) = directories.get(&inode) {
            if !stat.is_dir() || path.read_dir()?.count() != children.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("NTFS directory entries differ at {}", path.display()),
                ));
            }
            pending.extend(
                children
                    .iter()
                    .map(|(name, inode)| (path.join(name), *inode)),
            );
        } else if stat.is_file() {
            reader.verify_regular_file_size(inode, stat.len())?;
            if crate::engine::verification::content_enabled() {
                reader
                    .verify_regular_file(inode, stat.len(), &mut File::open(&path)?, &mut buffers)
                    .map_err(|err| {
                        io::Error::new(err.kind(), format!("{}: {err}", path.display()))
                    })?;
            }
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected regular NTFS file at {}", path.display()),
            ));
        }
    }
    mount.close()?;
    for (owner, ntfs_inode) in stream_jobs {
        verify_streams(reader, image, owner, ntfs_inode, &stream_layout)?;
    }
    Ok(())
}

/// Restored named streams are always verified, even in fast mode.
fn check_stream_names(
    owner_inode: u32,
    streams: &crate::metadata::streams::Layout,
    mount_path: &Path,
) -> io::Result<()> {
    use crate::metadata::streams::invalid;
    use std::collections::HashSet;
    let expected = streams
        .streams
        .get(&owner_inode)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let expected_names: HashSet<_> = expected
        .iter()
        .map(|(name, _)| String::from_utf16(name).map_err(|_| invalid()))
        .collect::<io::Result<_>>()?;
    let actual_names: HashSet<_> = crate::adapters::ntfs::streams::names(mount_path)?
        .map(|name| {
            name.into_string()
                .map(|name| name[5..].to_owned())
                .map_err(|_| invalid())
        })
        .collect::<io::Result<_>>()?;
    if expected_names != actual_names {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn verify_streams(
    reader: &crate::ext4::Ext4Reader<'_>,
    image: &Path,
    owner_inode: u32,
    ntfs_inode: u64,
    streams: &crate::metadata::streams::Layout,
) -> io::Result<()> {
    use crate::metadata::streams::invalid;
    use std::process::{Command, Stdio};
    let expected = streams
        .streams
        .get(&owner_inode)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let actual = crate::adapters::ntfs::streams::read_named_metadata(image, ntfs_inode)?;
    let wanted: std::collections::HashSet<_> = expected
        .iter()
        .map(|(name, _)| String::from_utf16(name).map_err(|_| invalid()))
        .collect::<io::Result<_>>()?;
    if actual
        .keys()
        .cloned()
        .collect::<std::collections::HashSet<_>>()
        != wanted
    {
        return Err(invalid());
    }
    let mut buffers = Box::new([[0; 65536]; 2]);
    for (name, carrier) in expected {
        let name = String::from_utf16(name).map_err(|_| invalid())?;
        let size = reader.scan_file_size(*carrier)?;
        let diagnostic = tempfile::NamedTempFile::new()?;
        let mut child = Command::new("ntfscat")
            .args(["-i", &ntfs_inode.to_string(), "-n", &name])
            .arg(image)
            .stdout(Stdio::piped())
            .stderr(diagnostic.reopen()?)
            .spawn()?;
        let mut stdout = child.stdout.take().ok_or_else(invalid)?;
        let result = if actual[&name].bytes != size {
            Err(invalid())
        } else {
            reader.verify_regular_file(*carrier, size, &mut stdout, &mut buffers)
        };
        if result.is_err() {
            let _ = child.kill();
        }
        drop(stdout);
        let status = child.wait()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "NTFS stream {name:?} read failed: {}",
                std::fs::read_to_string(diagnostic.path())?
            )));
        }
        result.map_err(|err| io::Error::new(err.kind(), format!("NTFS stream {name:?}: {err}")))?;
    }
    Ok(())
}
