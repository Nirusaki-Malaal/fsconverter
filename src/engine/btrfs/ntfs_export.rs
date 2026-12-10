//! Bind Btrfs data into an intermediate ext4 layout, then synthesize NTFS metadata.

use std::io;
use std::path::Path;

use crate::adapters::{ntfs, Filesystem};
use crate::engine::ext4_to_ntfs;
use crate::filesystems::ntfs::{dos_attributes, mount::ReadOnlyMount, times as ntfs_times};
use crate::image::bitmap::BitSet;
use crate::image::checks::read_label;

use super::{conversion, ext4_export, invalid, mount::DeviceMount, timestamps, tree_metadata};

pub(crate) fn stage(
    source: &Path,
    snapshot: &Path,
    start_sector: u64,
    allow_permissions_loss: bool,
) -> io::Result<BitSet> {
    let label = read_label(source)?;
    let label = ntfs::export_label("", &label);
    Filesystem::Ntfs.validate_label(label)?;
    let original = DeviceMount::open(source, Filesystem::Btrfs, false)?;
    let stream_mapping = crate::metadata::streams::Mounted::read(original.path())?;
    drop(original);
    let payload = ext4_export::stage(source, snapshot)?;
    ext4_to_ntfs::stage_bound_ext4(snapshot, start_sector, label, allow_permissions_loss)?;
    let original = DeviceMount::open(source, Filesystem::Btrfs, false)?;
    let mut converted = ReadOnlyMount::open(snapshot)?;
    conversion::verify_file_tree_with_store(original.path(), converted.path(), stream_mapping.store.as_ref().and_then(|s|s.to_str()))?;
    tree_metadata::restore_without_store(original.path(), converted.path(), stream_mapping.store.as_deref(), |path, output, input| {
        let source = timestamps::source_times(input, path, Filesystem::Ntfs)?;
        let actual = ntfs_times::read(output)?;
        if [
            source.created,
            source.modified,
            source.accessed,
            source.changed,
        ]
        .map(ntfs_times::at_ntfs_precision)
            != [
                actual.created,
                actual.modified,
                actual.accessed,
                actual.changed,
            ]
        {
            return Err(invalid(format!("NTFS timestamps differ on {path:?}")));
        }
        if let Some(flags) = xattr::get(path, dos_attributes::XATTR)? {
            if dos_attributes::decode(&flags)? != dos_attributes::read_import_flags(output)? {
                return Err(invalid(format!("NTFS DOS attributes differ on {path:?}")));
            }
        }
        Ok(())
    })?;
    let identities = ntfs::streams::restored_identities(converted.path(), &stream_mapping)?;
    converted.close()?;
    ntfs::streams::verify_restored(original.path(), snapshot, &stream_mapping, &identities)?;
    Filesystem::Ntfs.check_output_label(snapshot, label)?;
    Ok(payload)
}
