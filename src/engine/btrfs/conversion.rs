use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt};
use std::path::Path;
use std::process::Command;

use crate::adapters::{btrfs, ext4, ntfs, Filesystem, Route};
use crate::engine::ext4_to_ntfs::{self, ConversionMode};
use crate::engine::progress::{report, Stage};
use crate::filesystems::ext4::{
    BLOCK_SIZE, EXT4_FEATURE_INCOMPAT_EA_INODE, EXT4_FEATURE_INCOMPAT_INLINE_DATA,
    EXT4_FEATURE_RO_COMPAT_BIGALLOC,
};
use crate::filesystems::ntfs::mount::ReadOnlyMount;
use crate::filesystems::ntfs::timestamp_manifest::TimestampManifest;
use crate::filesystems::ntfs::{dos_attributes, times as ntfs_times};
use crate::image::checks::{ext4_quota_features, read_label, Ext4Layout, EXT4_RO_COMPAT_QUOTA};
use crate::image::io::{
    absolute_filename, capture, copy_image, run_tool, LockedSource, StagedImage,
};

use super::mount::LoopMount;
use super::{invalid, Options};

const DEFAULT_BTRFS_NODE_SIZE: usize = 16 * 1024;
// Native conversion needs room for initial chunks alongside the ext4 image.
const MIN_NATIVE_IMAGE_BYTES: u64 = 112 * 1024 * 1024;
const MIN_SEPARATE_BTRFS_GROUPS_BYTES: u64 = 45 * 1024 * 1024;

pub fn run(options: Options) -> io::Result<()> {
    report(Stage::Check);
    let source = LockedSource::open(absolute_filename(&options.image)?, options.commit)?;
    source.ensure_detached()?;
    let origin = Filesystem::detect(&source.path)?;
    let destination = options.destination;
    if options.user_mapping.is_some() && origin != Filesystem::Ntfs {
        return Err(invalid("--user-mapping requires an NTFS source image"));
    }
    let route = Route::between(origin, destination).map_err(|_| invalid(BTRFS_ENDPOINT))?;
    if matches!(route, Route::Ext4ToNtfs | Route::NtfsToExt4) {
        return Err(invalid(BTRFS_ENDPOINT));
    }
    let label = match options.label.as_ref() {
        Some(value) => value.clone(),
        None => read_label(&source.path)?,
    };
    destination.validate_label(&label)?;
    let size = options.size_bytes.unwrap_or(source.size());
    if size < 32 * 1024 * 1024 || size % 4096 != 0 {
        return Err(invalid(
            "target size must be at least 32 MiB and aligned to 4096 bytes; use --size-mib",
        ));
    }
    origin.check(&source.path)?;
    let plan = prepare(route, &source, size, &options)?;
    if !options.commit {
        preview(&plan, &source, &options)?;
        source.verify_unchanged()?;
        println!("{origin} to {destination} preflight passed. Use --commit to convert the offline image.");
        return Ok(());
    }

    report(Stage::Prepare);
    let staged = StagedImage::new(source.path.clone(), ".btrfs-converter-")?;
    report(Stage::Convert);
    match plan {
        Plan::Ext4ToBtrfs(ext4) => ext4_to_btrfs(&source, &staged, size, &label, ext4)?,
        Plan::NtfsToBtrfs => ntfs_to_btrfs(&source, &staged, size, &label, &options)?,
        Plan::BtrfsExport => btrfs_to_other(&source, &staged, size, &label, &options)?,
    }
    report(Stage::Verify);
    if Filesystem::detect(staged.path())? != destination {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "wrong staged filesystem type",
        ));
    }
    destination.check_output_label(staged.path(), &label)?;
    destination.check(staged.path())?;
    run_tool(
        Command::new("cp")
            .args(["--attributes-only", "--preserve=mode,ownership,xattr", "--"])
            .arg(&source.path)
            .arg(staged.path()),
    )?;
    report(Stage::Publish);
    staged.publish(&source, true)?;
    println!(
        "Converted {} from {origin} to {destination}",
        source.path.display()
    );
    Ok(())
}

const BTRFS_ENDPOINT: &str = "one endpoint must be Btrfs and the two filesystems must differ";

enum Plan {
    Ext4ToBtrfs(Ext4Plan),
    NtfsToBtrfs,
    BtrfsExport,
}

fn prepare(route: Route, source: &LockedSource, size: u64, options: &Options) -> io::Result<Plan> {
    match route {
        Route::Ext4ToBtrfs => Ok(Plan::Ext4ToBtrfs(plan_ext4_to_btrfs(
            source,
            size,
            options.allow_lossy_metadata,
        )?)),
        Route::NtfsToBtrfs => Ok(Plan::NtfsToBtrfs),
        Route::BtrfsToExt4 | Route::BtrfsToNtfs => {
            if btrfs::has_btrfs_quotas(&source.path)? {
                super::protection::confirm_loss(
                    "Btrfs quota configuration and limits cannot be retained",
                    options.allow_lossy_metadata,
                )?;
            }
            Ok(Plan::BtrfsExport)
        }
        Route::Ext4ToNtfs | Route::NtfsToExt4 => Err(invalid(BTRFS_ENDPOINT)),
    }
}

fn preview(plan: &Plan, source: &LockedSource, options: &Options) -> io::Result<()> {
    match plan {
        Plan::Ext4ToBtrfs(_) => Ok(()),
        Plan::NtfsToBtrfs => checked_ntfs_import(source, &source.path, options)?.close(),
        Plan::BtrfsExport => {
            let mut original = LoopMount::open(&source.path, Filesystem::Btrfs, false)?;
            check_btrfs_tree(original.path(), options)?;
            original.close()
        }
    }
}

struct Ext4Plan {
    layout: Ext4Layout,
    nodesize: usize,
    native: bool,
}

fn plan_ext4_to_btrfs(source: &LockedSource, size: u64, allow_loss: bool) -> io::Result<Ext4Plan> {
    let layout = ext4::layout(source)?;
    let copy_reason = if layout.block_size < BLOCK_SIZE {
        Some("ext4 block size below 4096 bytes requires a staged file copy")
    } else if layout.incompat & EXT4_FEATURE_INCOMPAT_INLINE_DATA != 0 {
        Some("ext4 inline_data requires a staged file copy")
    } else if layout.ro_compat & EXT4_FEATURE_RO_COMPAT_BIGALLOC != 0 {
        Some("ext4 bigalloc requires a staged file copy")
    } else if size < MIN_NATIVE_IMAGE_BYTES {
        Some("Btrfs targets below 112 MiB use a staged file copy. Use --size-mib 112 or larger for native conversion")
    } else {
        None
    };
    let mut plan = Ext4Plan {
        nodesize: DEFAULT_BTRFS_NODE_SIZE.max(layout.block_size as usize),
        native: copy_reason.is_none(),
        layout,
    };
    if plan.native && size < source.size() {
        return Err(invalid(
            "native ext4-to-Btrfs conversion cannot shrink the source geometry",
        ));
    }
    if let Some(features) = ext4_quota_features(plan.layout.ro_compat) {
        super::protection::confirm_loss(
            &format!("{features} cannot be retained on Btrfs"),
            allow_loss,
        )?;
    }

    let mut original = LoopMount::open(&source.path, Filesystem::Ext4, false)?;
    super::protection::check_ext4_flags(original.path(), allow_loss)?;
    if let Some(reason) = copy_reason {
        super::protection::confirm_loss(
            &format!("{reason}. The copy assigns new creation and inode change times"),
            allow_loss,
        )?;
        super::reservations::check_alignment(original.path(), BLOCK_SIZE)?;
        let minimum = if size < 1024 * 1024 * 1024 {
            BLOCK_SIZE as usize
        } else {
            DEFAULT_BTRFS_NODE_SIZE
        };
        plan.nodesize = super::xattr_geometry::required_nodesize(original.path(), minimum)?;
        if plan.nodesize > BLOCK_SIZE as usize && size < MIN_SEPARATE_BTRFS_GROUPS_BYTES {
            return Err(invalid(
                "extended attributes require larger Btrfs nodes and separate block groups. Supply --size-mib 45 or larger",
            ));
        }
    } else {
        check_native_recovery_name(original.path())?;
        if plan.layout.incompat & EXT4_FEATURE_INCOMPAT_EA_INODE != 0 {
            plan.nodesize =
                super::xattr_geometry::required_nodesize(original.path(), plan.nodesize)?;
        }
    }
    original.close()?;
    Ok(plan)
}

fn check_native_recovery_name(root: &Path) -> io::Result<()> {
    match root.join("ext2_saved").symlink_metadata() {
        Ok(_) => Err(invalid(
            "the source root already contains ext2_saved, reserved by btrfs-convert",
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn ext4_to_btrfs(
    source: &LockedSource,
    staged: &StagedImage,
    size: u64,
    label: &str,
    plan: Ext4Plan,
) -> io::Result<()> {
    let mut original = LoopMount::open(&source.path, Filesystem::Ext4, false)?;
    if !plan.native {
        staged.file().set_len(size)?;
        btrfs::format(staged.path(), size, label, Some(plan.nodesize))?;
        let mut converted = LoopMount::open(staged.path(), Filesystem::Btrfs, true)?;
        sync_tree(original.path(), converted.path(), TreeAttributes::Posix)?;
        super::reservations::transfer(original.path(), Some(converted.path()))?;
        super::tree_metadata::restore(
            original.path(),
            converted.path(),
            super::tree_metadata::restore_posix_times,
        )?;
        verify_tree(original.path(), converted.path(), TreeAttributes::Posix)?;
        super::protection::preserve(original.path(), converted.path())?;
        converted.close()?;
        return original.close();
    }
    native_ext4_to_btrfs(source, &mut original, staged, size, label, plan)
}

fn native_ext4_to_btrfs(
    source: &LockedSource,
    original: &mut LoopMount,
    staged: &StagedImage,
    size: u64,
    label: &str,
    plan: Ext4Plan,
) -> io::Result<()> {
    let Ext4Plan {
        layout, nodesize, ..
    } = plan;
    copy_image(&source.path, staged.path(), false)?;
    staged.verify_named_file()?;
    if size > source.size() {
        staged.file().set_len(size)?;
        run_tool(Command::new("resize2fs").arg(staged.path()))?;
    }
    let restore_xattrs = layout.incompat & EXT4_FEATURE_INCOMPAT_EA_INODE != 0;
    if layout.ro_compat & EXT4_RO_COMPAT_QUOTA != 0 {
        // Native conversion can leave ext4's hidden quota inodes unlinked on Btrfs.
        // The source preflight already required consent to discard this configuration.
        run_tool(
            Command::new("tune2fs")
                .args(["-O", "^quota"])
                .arg(staged.path()),
        )?;
    }
    if restore_xattrs {
        remove_staged_ext4_xattrs(staged.path())?;
    }
    if restore_xattrs || layout.ro_compat & EXT4_RO_COMPAT_QUOTA != 0 {
        ext4::check(staged.path())?;
    }
    run_native_conversion(staged.path(), label, nodesize, restore_xattrs)?;
    let mut converted = LoopMount::open(staged.path(), Filesystem::Btrfs, true)?;
    verify_native_conversion(original.path(), converted.path(), label, restore_xattrs)?;
    converted.close()?;
    original.close()
}

fn run_native_conversion(
    target: &Path,
    label: &str,
    nodesize: usize,
    restore_xattrs: bool,
) -> io::Result<()> {
    let mut convert = Command::new("btrfs-convert");
    convert.arg("--no-progress");
    if nodesize > DEFAULT_BTRFS_NODE_SIZE {
        convert.arg("--nodesize").arg(nodesize.to_string());
    }
    if restore_xattrs {
        // btrfs-convert cannot read all external ext4 xattr values itself.
        convert.arg("--no-xattr");
    }
    if !label.is_empty() {
        convert.arg("--label").arg(label);
    }
    run_tool(convert.arg(target))
}

fn verify_native_conversion(
    original: &Path,
    converted: &Path,
    label: &str,
    restore_xattrs: bool,
) -> io::Result<()> {
    super::protection::clear_write_protection(converted)?;
    // The old filesystem is still available at the source pathname until publish.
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
    if restore_xattrs {
        restore_posix_attributes(original, converted)?;
    }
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
    let mut original = LoopMount::open_device(source, Filesystem::Ext4, false)?;
    super::protection::check_ext4_flags(original.path(), false)?;
    check_native_recovery_name(original.path())?;
    run_native_conversion(snapshot, &label, DEFAULT_BTRFS_NODE_SIZE, false)?;
    let mut converted = LoopMount::open_device(snapshot, Filesystem::Btrfs, true)?;
    verify_native_conversion(original.path(), converted.path(), &label, false)?;
    converted.close()?;
    original.close()?;
    Filesystem::Btrfs.check_output_label(snapshot, &label)?;
    Filesystem::Btrfs.check(snapshot)
}

fn remove_staged_ext4_xattrs(image: &Path) -> io::Result<()> {
    let mut staged = LoopMount::open(image, Filesystem::Ext4, true)?;
    super::protection::clear_write_protections(staged.path())?;

    // Removing the xattrs lets ext4 release its hidden value inodes. Skipping
    // xattr import alone leaves those inodes unlinked in the converted Btrfs.
    let mut pending = vec![staged.path().to_path_buf()];
    while let Some(path) = pending.pop() {
        if path.symlink_metadata()?.is_dir() {
            for entry in path.read_dir()? {
                pending.push(entry?.path());
            }
        }
        for attr in xattr::list(&path)? {
            xattr::remove(&path, &attr)?;
        }
    }
    staged.close()
}

fn checked_ntfs_import(
    source: &LockedSource,
    probe_path: &Path,
    options: &Options,
) -> io::Result<ReadOnlyMount> {
    let original = ntfs::open_import(
        source,
        probe_path,
        options.user_mapping.as_deref(),
        Filesystem::Btrfs,
    )?;
    if !options.allow_lossy_metadata {
        return Err(invalid(
            "Btrfs import assigns new creation timestamps. Pass --allow-lossy-metadata to proceed",
        ));
    }
    Ok(original.mount)
}

fn ntfs_to_btrfs(
    source: &LockedSource,
    staged: &StagedImage,
    size: u64,
    label: &str,
    options: &Options,
) -> io::Result<()> {
    let mut original = checked_ntfs_import(source, staged.path(), options)?;
    eprintln!("WARNING: Btrfs will assign new creation timestamps to imported NTFS entries");
    staged.file().set_len(size)?;
    btrfs::format(staged.path(), size, label, None)?;
    let mut converted = LoopMount::open(staged.path(), Filesystem::Btrfs, true)?;
    copy_ntfs_tree(original.path(), converted.path())?;
    converted.close()?;
    original.close()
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
    let mut converted = LoopMount::open_device(snapshot, Filesystem::Btrfs, true)?;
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
    let mut original = LoopMount::open_device(source, Filesystem::Btrfs, false)?;
    check_export_tree(original.path(), destination, false, false)?;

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
        let mut converted = ReadOnlyMount::open(snapshot, None)?;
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

fn check_btrfs_tree(source: &Path, options: &Options) -> io::Result<()> {
    check_export_tree(
        source,
        options.destination,
        options.allow_skipped,
        options.allow_lossy_metadata,
    )
}

fn check_export_tree(
    source: &Path,
    destination: Filesystem,
    allow_skipped: bool,
    allow_lossy_metadata: bool,
) -> io::Result<()> {
    btrfs::ensure_no_subvolumes(source)?;
    let to_ntfs = destination == Filesystem::Ntfs;
    if to_ntfs {
        check_ntfs_entries(source, allow_skipped)?;
    }
    super::protection::check_btrfs_flags(source, to_ntfs, allow_lossy_metadata)?;
    if to_ntfs && !allow_lossy_metadata {
        super::reservations::transfer(source, None)?;
    }
    super::timestamps::preflight(source, destination)?;
    Ok(())
}

fn check_ntfs_entries(root: &Path, allow_skipped: bool) -> io::Result<()> {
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
    plan.check_omissions(allow_skipped, io::ErrorKind::InvalidInput)
}

fn btrfs_to_other(
    source: &LockedSource,
    staged: &StagedImage,
    size: u64,
    label: &str,
    options: &Options,
) -> io::Result<()> {
    let mut original = LoopMount::open(&source.path, Filesystem::Btrfs, false)?;
    check_btrfs_tree(original.path(), options)?;
    if options.destination == Filesystem::Ext4 {
        staged.file().set_len(size)?;
        let times = populate_ext4(
            original.path(),
            staged.path(),
            size,
            label,
            Filesystem::Ext4,
        )?;
        super::timestamps::apply(staged.path(), &times)?;
        return original.close();
    }

    let work = staged
        .path()
        .parent()
        .expect("staged file has parent")
        .join("intermediate.img");
    File::options()
        .write(true)
        .create_new(true)
        .open(&work)?
        .set_len(size)?;
    let times = populate_ext4(original.path(), &work, size, "", Filesystem::Ntfs)?;
    original.close()?;
    crate::engine::progress::without_reporting(|| {
        ext4_to_ntfs::convert(
            &work,
            label,
            Path::new(ext4_to_ntfs::DEFAULT_TEMP_DIR),
            ConversionMode::Commit {
                allow_skipped: options.allow_skipped,
                allow_lossy_metadata: options.allow_lossy_metadata,
                verify_data: true,
            },
            Some(&times),
        )
    })?;
    copy_image(&work, staged.path(), false)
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
    let mut converted = if image.metadata()?.file_type().is_block_device() {
        LoopMount::open_device(image, Filesystem::Ext4, true)?
    } else {
        LoopMount::open(image, Filesystem::Ext4, true)?
    };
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

fn restore_posix_attributes(source: &Path, destination: &Path) -> io::Result<()> {
    run_tool(
        rsync_command(TreeAttributes::Posix)
            .args(["--existing", "--size-only", "--"])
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
