//! Convert Btrfs to ext4 by binding its original single-stripe file blocks.

use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::adapters::{btrfs, ext4, Filesystem};
use crate::filesystems::ext4::BLOCK_SIZE;
use crate::image::bitmap::BitSet;
use crate::image::checks::read_label;

use super::{
    block_locations, conversion, invalid, mount::DeviceMount, protection, timestamps, tree_metadata,
};

pub(crate) fn stage(source: &Path, snapshot: &Path) -> io::Result<BitSet> {
    btrfs::check(source)?;
    if btrfs::has_btrfs_quotas(source)? {
        return Err(invalid(
            "Btrfs quota configuration cannot be represented on ext4",
        ));
    }
    let label = read_label(source)?;
    Filesystem::Ext4.validate_label(&label)?;
    let source_mount = DeviceMount::open(source, Filesystem::Btrfs, false)?;
    let root = source_mount.path();
    btrfs::ensure_no_subvolumes(root)?;
    protection::check_btrfs_flags(root, false, false)?;
    timestamps::preflight(root, Filesystem::Ext4)?;
    let mut target = File::options().read(true).write(true).open(snapshot)?;
    let size = target.seek(SeekFrom::End(0))?;
    let mut blocks = block_locations::read_tree_blocks(root, source, size)?;
    let scratch = tempfile::Builder::new()
        .prefix("fsconverter-ext4-metadata-")
        .tempdir()?;
    let template_path = scratch.path().join("ext4");
    ext4::extent_writer::build(root, &mut blocks, &template_path, size, &label, true, true)?;
    let template = File::open(template_path)?;
    let scan = ext4::open(&template, size)?.scan()?;
    for offset in [64 << 10, 64 << 20, 256 << 30] {
        if offset + BLOCK_SIZE > size {
            continue;
        }
        if blocks.payload.get(offset / BLOCK_SIZE) {
            return Err(invalid("Btrfs superblock overlaps file data"));
        }
        // The reserved superblock block may become ext4 metadata, which is
        // staged just below. Otherwise its old magic must be removed.
        target.write_all_at(&[0; 8], offset + 0x40)?;
    }
    ext4::extent_writer::stage_metadata(&template, &target, &scan.ext4_free_map, &blocks.payload)?;
    target.sync_all()?;
    ext4::check(snapshot)?;
    let mut converted = DeviceMount::open(snapshot, Filesystem::Ext4, true)?;
    if !root.join("lost+found").try_exists()? {
        fs::remove_dir(converted.path().join("lost+found"))?;
    }
    tree_metadata::restore(root, converted.path(), tree_metadata::restore_posix)?;
    conversion::verify_file_tree(root, converted.path())?;
    let times = timestamps::collect(root, converted.path(), Filesystem::Ext4)?;
    protection::preserve(root, converted.path())?;
    converted.close()?;
    timestamps::apply(snapshot, &times)?;
    Filesystem::Ext4.check_output_label(snapshot, &label)?;
    ext4::check(snapshot)?;
    Ok(blocks.payload)
}
