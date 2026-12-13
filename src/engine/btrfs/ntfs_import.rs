//! Convert NTFS metadata into Btrfs while retaining the NTFS file extents.

use std::fs;
use std::io;
use std::path::Path;

use rustix::fs::{Timespec, Timestamps};

use crate::adapters::{ntfs, Filesystem};
use crate::engine::ntfs_to_ext4;
use crate::filesystems::ntfs::times as ntfs_times;
use crate::image::bitmap::BitSet;
use crate::image::checks::read_label;
use crate::metadata::InodeTime;

use super::{block_locations, conversion, mount::DeviceMount, tree_metadata};

pub(crate) fn stage(
    source: &Path,
    snapshot: &Path,
    mapping: Option<&ntfs::permissions::Mapping>,
) -> io::Result<BitSet> {
    let label = read_label(source)?;
    Filesystem::Btrfs.validate_label(&label)?;
    let (blocks, streams) = ntfs_to_ext4::stage_with_streams(source, snapshot, mapping, false)?;
    conversion::check_payload_locations(&blocks.payload)?;
    let original = ntfs::open_checked_import(source, Filesystem::Btrfs, mapping)?;
    let root = original.mount.path();
    if !root.join("lost+found").try_exists()? {
        let mut intermediate = DeviceMount::open(snapshot, Filesystem::Ext4, true)?;
        fs::remove_dir(intermediate.path().join("lost+found"))?;
        intermediate.close()?;
    }
    conversion::run_native_conversion(snapshot, &label)?;
    let mut converted = DeviceMount::open(snapshot, Filesystem::Btrfs, true)?;
    conversion::finish_native_conversion(converted.path(), &label)?;
    if mapping.is_some() {
        ntfs::permissions::restore_tree(root, converted.path())?;
    }
    tree_metadata::restore(root, converted.path(), |path, output, _| {
        let times = ntfs_times::read(path)?;
        let timespec = |time: InodeTime| Timespec {
            tv_sec: time.seconds,
            tv_nsec: time.nanos as _,
        };
        tree_metadata::set_times(
            output,
            &Timestamps {
                last_access: timespec(times.accessed),
                last_modification: timespec(times.modified),
            },
        )
    })?;
    conversion::verify_file_tree_with_store(root, converted.path(), streams.store.as_deref())?;
    // Native conversion creates a new Btrfs root inode. Restore association
    // tags explicitly, including root-directory stream ownership.
    streams.tag(converted.path())?;
    streams.verify(&std::fs::File::open(snapshot)?, converted.path())?;
    block_locations::verify_streams(converted.path(), snapshot, &streams)?;
    block_locations::verify_bound_tree(root, converted.path(), snapshot, &blocks)?;
    converted.close()?;
    Filesystem::Btrfs.check_output_label(snapshot, &label)?;
    Filesystem::Btrfs.check(snapshot)?;
    Ok(blocks.payload)
}
