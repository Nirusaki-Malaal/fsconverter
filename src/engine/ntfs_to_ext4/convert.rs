use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::path::Path;

use crate::adapters::{ext4, ntfs, Filesystem};

use super::{input_error, metadata};

fn populate(
    source: &crate::filesystems::ntfs::mount::ReadOnlyMount,
    entries: u64,
    mut image: &File,
    path: &Path,
    label: &str,
) -> io::Result<()> {
    let inode_count = (entries + 128).max(image.seek(SeekFrom::End(0))? / (16 * 1024));
    ext4::format(
        path,
        label,
        inode_count,
        ext4::Population::FromTree(source.path()),
    )?;
    metadata::copy_and_verify(source.path(), image, path)
}

pub(crate) fn stage_partition(source: &Path, snapshot: &Path) -> io::Result<()> {
    let ntfs::PartitionImport {
        import: ntfs::Import { mut mount, entries },
        label,
        ..
    } = ntfs::prepare_partition_import(source, snapshot, Filesystem::Ext4)?;
    let staged = File::open(snapshot)?;
    populate(&mount, entries, &staged, snapshot, &label)?;
    mount.close()?;
    if Filesystem::detect(snapshot)? != Filesystem::Ext4 {
        return Err(input_error(
            "snapshot does not contain an unambiguous ext4 filesystem",
        ));
    }
    Filesystem::Ext4.check_output_label(snapshot, &label)?;
    Filesystem::Ext4.check(snapshot)
}
