use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt};
use std::path::Path;
use std::process::Command;

use crate::adapters::{btrfs, ext4, ntfs, Filesystem};
use crate::engine::ext4_to_ntfs;
use crate::filesystems::ext4::BLOCK_SIZE;
use crate::filesystems::ntfs::mount::ReadOnlyMount;
use crate::filesystems::ntfs::timestamp_manifest::TimestampManifest;
use crate::filesystems::ntfs::{dos_attributes, times as ntfs_times};
use crate::image::checks::read_label;
use crate::image::io::{capture, run_tool};

use super::invalid;
use super::mount::DeviceMount;

fn check_native_recovery_name(root: &Path) -> io::Result<()> {
    match root.join("ext2_saved").symlink_metadata() {
        Ok(_) => Err(invalid(
            "the source root already contains ext2_saved, reserved by btrfs-convert",
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn run_native_conversion(target: &Path, label: &str) -> io::Result<()> {
    let mut convert = Command::new("btrfs-convert");
    convert.arg("--no-progress");
    if !label.is_empty() {
        convert.arg("--label").arg(label);
    }
    run_tool(convert.arg(target))
}

fn verify_native_conversion(original: &Path, converted: &Path, label: &str) -> io::Result<()> {
    super::protection::clear_write_protection(converted)?;
    // The original filesystem remains available until the verified snapshot is merged.
    // Remove the tool-created rollback subvolume so the result can convert back
    // using its current files, including edits made after conversion.
    run_tool(
        Command::new("btrfs")
            .args(["subvolume", "delete"])
            .arg(converted.join("ext2_saved")),
    )?;
    run_tool(
        Command::new("btrfs")
            .args(["filesystem", "label"])
            .arg(converted)
            .arg(label),
    )?;
    super::reservations::transfer(original, Some(converted))?;
    super::tree_metadata::restore(
        original,
        converted,
        super::tree_metadata::restore_posix_times,
    )?;
    verify_tree(original, converted, TreeAttributes::Posix)?;
    super::protection::preserve(original, converted)
}

/// Convert and verify a bounded, writable snapshot. The source block device
/// must remain unchanged and the caller owns both mappings for the full call.
pub fn stage_ext4_partition(source: &Path, snapshot: &Path) -> io::Result<()> {
    let readonly = capture(Command::new("blockdev").arg("--getro").arg(source))?;
    if readonly.stdout != b"1\n" {
        return Err(invalid(
            "direct conversion requires a read-only source mapping",
        ));
    }
    let label = read_label(source)?;
    Filesystem::Btrfs.validate_label(&label)?;
    ext4::check(source)?;
    let mut original = DeviceMount::open(source, Filesystem::Ext4, false)?;
    super::protection::check_ext4_flags(original.path())?;
    check_native_recovery_name(original.path())?;
    run_native_conversion(snapshot, &label)?;
    let mut converted = DeviceMount::open(snapshot, Filesystem::Btrfs, true)?;
    verify_native_conversion(original.path(), converted.path(), &label)?;
    converted.close()?;
    original.close()?;
    Filesystem::Btrfs.check_output_label(snapshot, &label)?;
    Filesystem::Btrfs.check(snapshot)
}

fn copy_ntfs_tree(source: &Path, destination: &Path) -> io::Result<()> {
    copy_tree(source, destination, TreeAttributes::NtfsImport)?;
    super::ntfs_import::restore_metadata(source, destination)
}

pub(crate) fn stage_ntfs_to_btrfs(source: &Path, snapshot: &Path) -> io::Result<()> {
    let ntfs::PartitionImport {
        import,
        size,
        label,
    } = ntfs::prepare_partition_import(source, snapshot, Filesystem::Btrfs)?;
    let mut original = import.mount;
    btrfs::format(snapshot, size, &label, None)?;
    let mut converted = DeviceMount::open(snapshot, Filesystem::Btrfs, true)?;
    copy_ntfs_tree(original.path(), converted.path())?;
    converted.close()?;
    original.close()?;
    if Filesystem::detect(snapshot)? != Filesystem::Btrfs {
        return Err(invalid(
            "snapshot does not contain an unambiguous Btrfs filesystem",
        ));
    }
    Filesystem::Btrfs.check_output_label(snapshot, &label)?;
    Filesystem::Btrfs.check(snapshot)
}

pub(crate) fn stage_btrfs_to_ext4(source: &Path, snapshot: &Path) -> io::Result<()> {
    stage_btrfs_export(source, snapshot, Filesystem::Ext4, 0)
}

pub(crate) fn stage_btrfs_to_ntfs(
    source: &Path,
    snapshot: &Path,
    start_sector: u64,
) -> io::Result<()> {
    stage_btrfs_export(source, snapshot, Filesystem::Ntfs, start_sector)
}

fn stage_btrfs_export(
    source: &Path,
    snapshot: &Path,
    destination: Filesystem,
    start_sector: u64,
) -> io::Result<()> {
    let origin = source.metadata()?;
    let target = snapshot.metadata()?;
    if !origin.file_type().is_block_device()
        || !target.file_type().is_block_device()
        || origin.rdev() == target.rdev()
        || capture(Command::new("blockdev").arg("--getro").arg(source))?.stdout != b"1\n"
    {
        return Err(invalid(
            "expected a read-only source and a separate snapshot device",
        ));
    }
    let size = File::open(source)?.seek(SeekFrom::End(0))?;
    if size != File::open(snapshot)?.seek(SeekFrom::End(0))? {
        return Err(invalid("source and snapshot sizes differ"));
    }
    Filesystem::Btrfs.check(source)?;
    if btrfs::has_btrfs_quotas(source)? {
        return Err(invalid(
            "Btrfs quota configuration cannot be retained by direct conversion",
        ));
    }
    let label = read_label(source)?;
    let label = match destination {
        Filesystem::Ntfs => ntfs::export_label("", &label),
        _ => &label,
    };
    destination.validate_label(label)?;
    let mut original = DeviceMount::open(source, Filesystem::Btrfs, false)?;
    check_export_tree(original.path(), destination)?;

    // Remove the old signatures from the snapshot only. Otherwise the
    // formatter could refuse it or leave the output ambiguous to probing.
    let staged = File::options().read(true).write(true).open(snapshot)?;
    for superblock in [64 << 10, 64 << 20, 256 << 30] {
        let magic_offset = superblock + 0x40;
        if magic_offset + 8 <= size {
            let mut magic = [0; 8];
            staged.read_exact_at(&mut magic, magic_offset)?;
            if &magic == b"_BHRfS_M" {
                staged.write_all_at(&[0; 8], magic_offset)?;
            }
        }
    }
    staged.sync_all()?;
    let intermediate_label = if destination == Filesystem::Ext4 {
        label
    } else {
        ""
    };
    let times = populate_ext4(
        original.path(),
        snapshot,
        size,
        intermediate_label,
        destination,
    )?;
    if destination == Filesystem::Ntfs {
        ext4_to_ntfs::stage_btrfs_export(snapshot, size, start_sector, label, &times)?;
        let mut converted = ReadOnlyMount::open(snapshot)?;
        verify_ntfs_export(original.path(), converted.path())?;
        converted.close()?;
    } else {
        super::timestamps::apply(snapshot, &times)?;
    }
    original.close()?;
    if Filesystem::detect(snapshot)? != destination {
        return Err(invalid(format!(
            "snapshot does not contain an unambiguous {destination} filesystem"
        )));
    }
    destination.check_output_label(snapshot, label)?;
    destination.check(snapshot)
}

fn verify_ntfs_export(source: &Path, destination: &Path) -> io::Result<()> {
    let result = capture(
        Command::new("rsync")
            .args(["-rHnc", "--delete", "--itemize-changes", "--"])
            .arg(trailing_slash(source))
            .arg(trailing_slash(destination)),
    )?;
    if !result.stdout.is_empty() {
        return Err(invalid(
            "staged NTFS directory tree or file contents differ",
        ));
    }
    super::tree_metadata::restore(source, destination, |path, output, input| {
        let wanted = super::timestamps::source_times(input, path, Filesystem::Ntfs)?;
        let actual = ntfs_times::read(output)?;
        if [
            wanted.created,
            wanted.accessed,
            wanted.modified,
            wanted.changed,
        ]
        .map(ntfs_times::at_ntfs_precision)
            != [
                actual.created,
                actual.accessed,
                actual.modified,
                actual.changed,
            ]
        {
            return Err(invalid(format!(
                "staged NTFS timestamps differ on {path:?}"
            )));
        }
        if let Some(flags) = xattr::get(path, dos_attributes::XATTR)? {
            if dos_attributes::decode(&flags)? != dos_attributes::read_import_flags(output)? {
                return Err(invalid(format!(
                    "staged NTFS DOS attributes differ on {path:?}"
                )));
            }
        }
        Ok(())
    })
}

fn check_export_tree(source: &Path, destination: Filesystem) -> io::Result<()> {
    btrfs::ensure_no_subvolumes(source)?;
    let to_ntfs = destination == Filesystem::Ntfs;
    if to_ntfs {
        check_ntfs_entries(source)?;
    }
    super::protection::check_btrfs_flags(source, to_ntfs)?;
    if to_ntfs {
        super::reservations::transfer(source, None)?;
    }
    super::timestamps::preflight(source, destination)?;
    Ok(())
}

fn check_ntfs_entries(root: &Path) -> io::Result<()> {
    let mut plan = ntfs::ExportPlan::default();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in dir.read_dir()? {
            let entry = entry?;
            let path = entry.path();
            let relative = path.strip_prefix(root).map_err(io::Error::other)?;
            ntfs::check_filename(&entry.file_name(), relative)?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_symlink() {
                plan.omitted.symlinks += 1;
            } else if kind.is_file() {
                if !ntfs::accepts_link_count(entry.metadata()?.nlink()) {
                    return Err(invalid(format!(
                        "{relative:?} exceeds the NTFS hard-link limit of {}",
                        ntfs::MAX_LINK_NAMES
                    )));
                }
            } else {
                plan.omitted.special += 1;
            }
        }
    }
    plan.check_omissions(io::ErrorKind::InvalidInput)
}

fn count_ext4_inodes(root: &Path) -> io::Result<u64> {
    let mut pending = vec![root.to_path_buf()];
    let mut seen = HashSet::new();
    let mut count = 0u64;
    while let Some(path) = pending.pop() {
        let metadata = path.symlink_metadata()?;
        if !seen.insert(metadata.ino()) {
            continue;
        }
        count += 1;
        if metadata.is_dir() {
            for entry in path.read_dir()? {
                pending.push(entry?.path());
            }
        }
        count += external_xattr_inode_budget(&path)?;
    }
    Ok(count)
}

fn external_xattr_inode_budget(path: &Path) -> io::Result<u64> {
    let mut estimated_bytes = 0;
    let mut nonempty_values = 0;
    for name in xattr::list(path)? {
        if name == "btrfs.compression" {
            continue;
        }
        let length = xattr::get(path, &name)?.map_or(0, |value| value.len());
        estimated_bytes += 24 + name.as_encoded_bytes().len() + length;
        nonempty_values += u64::from(length != 0);
    }
    // A crowded attribute block can spill individual values into separate
    // inodes. Reserve room for all values if they approach the block limit.
    Ok(if estimated_bytes >= BLOCK_SIZE as usize / 2 {
        nonempty_values
    } else {
        0
    })
}

fn populate_ext4(
    source: &Path,
    image: &Path,
    size: u64,
    label: &str,
    destination: Filesystem,
) -> io::Result<TimestampManifest> {
    let inodes = (count_ext4_inodes(source)? + 128).max(size / 16384);
    ext4::format(image, label, inodes, ext4::Population::MountedCopy)?;
    let mut converted = DeviceMount::open(image, Filesystem::Ext4, true)?;
    fs::remove_dir(converted.path().join("lost+found"))?;
    sync_tree(source, converted.path(), TreeAttributes::BtrfsExport)?;
    if destination == Filesystem::Ext4 {
        super::reservations::transfer(source, Some(converted.path()))?;
    }
    super::protection::preserve(source, converted.path())?;
    verify_tree(source, converted.path(), TreeAttributes::BtrfsExport)?;
    let times = super::timestamps::collect(source, converted.path(), destination)?;
    converted.close()?;
    Ok(times)
}

fn trailing_slash(path: &Path) -> OsString {
    let mut str = path.as_os_str().to_os_string();
    str.push("/");
    str
}

#[derive(Clone, Copy)]
enum TreeAttributes {
    NtfsImport,
    Posix,
    BtrfsExport,
}

fn rsync_command(attributes: TreeAttributes) -> Command {
    let mut cmd = Command::new("rsync");
    cmd.args([
        "-aHS",
        "--numeric-ids",
        "--atimes",
        "--open-noatime",
        "--modify-window=-1",
    ]);
    match attributes {
        TreeAttributes::NtfsImport => {
            // The importer sets times from the raw NTFS fields.
            cmd.args(["--no-times", "--no-atimes"]);
        }
        TreeAttributes::Posix => {
            cmd.args(["-A", "-X"]);
        }
        TreeAttributes::BtrfsExport => {
            // Custom xattr rules replace rsync's default namespace filter.
            cmd.args([
                "-A",
                "-X",
                "--filter=-x system.*",
                "--filter=-x btrfs.compression",
                // Export timestamps are restored offline or written directly to NTFS.
                "--no-times",
                "--no-atimes",
            ]);
        }
    }
    cmd
}

fn copy_tree(source: &Path, destination: &Path, attributes: TreeAttributes) -> io::Result<()> {
    sync_tree(source, destination, attributes)?;
    verify_tree(source, destination, attributes)
}

fn sync_tree(source: &Path, destination: &Path, attributes: TreeAttributes) -> io::Result<()> {
    run_tool(
        rsync_command(attributes)
            .arg("--")
            .arg(trailing_slash(source))
            .arg(trailing_slash(destination)),
    )
}

fn verify_tree(source: &Path, destination: &Path, attributes: TreeAttributes) -> io::Result<()> {
    let result = capture(
        rsync_command(attributes)
            .args([
                "--dry-run",
                "--checksum",
                "--delete",
                "--itemize-changes",
                "--",
            ])
            .arg(trailing_slash(source))
            .arg(trailing_slash(destination)),
    )?;
    if !result.stdout.is_empty() {
        let differences = String::from_utf8_lossy(&result.stdout);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "staged filesystem differs from source: {}",
                differences.lines().take(8).collect::<Vec<_>>().join(", ")
            ),
        ));
    }
    Ok(())
}
