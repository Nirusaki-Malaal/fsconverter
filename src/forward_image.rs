use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

use ext4_to_ntfs::dos_attributes;
use ext4_to_ntfs::ext4::Ext4Reader;
use ext4_to_ntfs::filesystem_checks::{check_ext4, check_ntfs};
use ext4_to_ntfs::image_io::{absolute_filename, run_tool, LockedSource, StagedImage};
use ext4_to_ntfs::ntfs_mount::ReadOnlyMount;
use ext4_to_ntfs::ntfs_times;
use ext4_to_ntfs::timestamp_manifest::TimestampManifest;

use crate::converter::ConversionReport;

pub fn commit(
    path: &Path,
    timestamps: Option<&TimestampManifest>,
    convert: impl FnOnce(&File, u64) -> io::Result<ConversionReport>,
) -> io::Result<ConversionReport> {
    let source = LockedSource::open(absolute_filename(path)?, true)?;
    source.ensure_detached()?;
    check_ext4(&source.path)?;
    let image = StagedImage::new(source.path.clone(), ".ext4-to-ntfs-")?;
    run_tool(
        Command::new("cp")
            .args([
                "--reflink=auto",
                "--sparse=always",
                "--preserve=mode,ownership,xattr",
                "--",
            ])
            .arg(&source.path)
            .arg(image.path()),
    )?;
    image.verify_named_file()?;
    source.verify_unchanged()?;
    let report = convert(image.file(), source.size())?;
    check_ntfs(image.path())?;
    if !report.verification.is_empty() {
        verify_ntfs(&source, image.path(), &report.verification, timestamps)?;
    }
    image.publish(&source, true)?;
    Ok(report)
}

fn verify_ntfs(
    source: &LockedSource,
    image: &Path,
    directories: &HashMap<u32, Vec<(String, u32)>>,
    timestamps: Option<&TimestampManifest>,
) -> io::Result<()> {
    let reader = Ext4Reader::open(&source.file, source.size())?;
    let mut mount = ReadOnlyMount::open(image, None)?;
    let mut pending = vec![(mount.path().to_path_buf(), 2)];
    let mut source_to_target = HashMap::new();
    let mut target_to_source = HashMap::new();
    let mut buffers = Box::new([[0; 65536]; 2]);
    while let Some((path, inode)) = pending.pop() {
        let stat = path.symlink_metadata()?;
        let target = stat.ino();
        if let Some(previous) = source_to_target.insert(inode, target) {
            if previous != target || stat.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("NTFS link mapping differs at {}", path.display()),
                ));
            }
            continue;
        }
        if target_to_source.insert(target, inode).is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unrelated ext4 entries share an NTFS record",
            ));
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
            reader
                .verify_regular_file(inode, stat.len(), &mut File::open(&path)?, &mut buffers)
                .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", path.display())))?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected regular NTFS file at {}", path.display()),
            ));
        }
    }
    mount.close()
}
