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
    let mut mount = ReadOnlyMount::open(image)?;
    let mut pending = vec![(mount.path().to_path_buf(), 2)];
    let mut links = InodePairs::default();
    let mut buffers = Box::new([[0; 65536]; 2]);
    while let Some((path, inode)) = pending.pop() {
        let stat = path.symlink_metadata()?;
        if !links.record(u64::from(inode), stat.ino(), stat.is_dir(), &path)? {
            continue;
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
