use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

use ext4_to_ntfs::ext4::{
    BLOCK_SIZE, EXT4_FEATURE_INCOMPAT_EA_INODE, EXT4_FEATURE_INCOMPAT_INLINE_DATA,
    EXT4_FEATURE_RO_COMPAT_BIGALLOC,
};
use ext4_to_ntfs::filesystem_checks::{
    check_ext4, check_ntfs_shutdown, ext4_quota_features, read_ext4_layout, read_label, Ext4Layout,
    EXT4_RO_COMPAT_QUOTA,
};
use ext4_to_ntfs::image_io::{absolute_filename, run_tool, LockedSource, StagedImage};
use ext4_to_ntfs::ntfs_mount::ReadOnlyMount;
use ext4_to_ntfs::ntfs_tree::{check_tree, TreeDestination, MAX_LINK_NAMES};
use ext4_to_ntfs::timestamp_manifest::{self, TimestampManifest};

use super::filesystem::{capture, ensure_no_subvolumes, has_btrfs_quotas, Filesystem};
use super::mount::LoopMount;
use super::{invalid, Options};

const DEFAULT_BTRFS_NODE_SIZE: usize = 16 * 1024;
// Native conversion needs room for initial chunks alongside the ext4 image.
const MIN_NATIVE_IMAGE_BYTES: u64 = 112 * 1024 * 1024;
const MIN_SEPARATE_BTRFS_GROUPS_BYTES: u64 = 45 * 1024 * 1024;

pub fn run(options: Options) -> io::Result<()> {
    let source = LockedSource::open(absolute_filename(&options.image)?, options.commit)?;
    source.ensure_detached()?;
    let origin = Filesystem::detect(&source.path)?;
    let destination = options.destination;
    if options.user_mapping.is_some() && origin != Filesystem::Ntfs {
        return Err(invalid("--user-mapping requires an NTFS source image"));
    }
    if origin == destination || (origin != Filesystem::Btrfs && destination != Filesystem::Btrfs) {
        return Err(invalid(
            "one endpoint must be Btrfs and the two filesystems must differ",
        ));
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
    let ext4_plan = if origin == Filesystem::Ext4 {
        Some(plan_ext4_to_btrfs(
            &source,
            size,
            options.allow_lossy_metadata,
        )?)
    } else {
        None
    };
    if origin == Filesystem::Btrfs && has_btrfs_quotas(&source.path)? {
        let message = "Btrfs quota configuration and limits cannot be retained";
        if !options.allow_lossy_metadata {
            return Err(invalid(format!(
                "{message}. Pass --allow-lossy-metadata to proceed"
            )));
        }
        eprintln!("WARNING: {message}");
    }
    if !options.commit {
        match origin {
            Filesystem::Ext4 => {}
            Filesystem::Ntfs => {
                let mut original = checked_ntfs_import(&source, &source.path, &options)?;
                original.close()?;
            }
            Filesystem::Btrfs => {
                let mut original = LoopMount::open(&source.path, origin, false)?;
                check_btrfs_tree(original.path(), &options)?;
                original.close()?;
            }
        }
        source.verify_unchanged()?;
        println!("{origin} to {destination} preflight passed. Use --commit to convert the offline image.");
        return Ok(());
    }

    let staged = StagedImage::new(source.path.clone(), ".btrfs-converter-")?;
    match origin {
        Filesystem::Ext4 => ext4_to_btrfs(
            &source,
            &staged,
            size,
            &label,
            ext4_plan.expect("ext4 source was planned"),
        )?,
        Filesystem::Ntfs => ntfs_to_btrfs(&source, &staged, size, &label, &options)?,
        Filesystem::Btrfs => btrfs_to_other(&source, &staged, size, &label, &options)?,
    }
    if Filesystem::detect(staged.path())? != destination {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "wrong staged filesystem type",
        ));
    }
    let expected_label = if destination == Filesystem::Ntfs && label.is_empty() {
        "NTFS"
    } else {
        &label
    };
    if read_label(staged.path())? != expected_label {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "staged volume label differs from the requested label",
        ));
    }
    destination.check(staged.path())?;
    run_tool(
        Command::new("cp")
            .args(["--attributes-only", "--preserve=mode,ownership,xattr", "--"])
            .arg(&source.path)
            .arg(staged.path()),
    )?;
    staged.publish(&source, true)?;
    println!(
        "Converted {} from {origin} to {destination}",
        source.path.display()
    );
    Ok(())
}

fn copy_image(from: &Path, to: &Path) -> io::Result<()> {
    run_tool(
        Command::new("cp")
            .args(["--reflink=auto", "--sparse=always", "--"])
            .arg(from)
            .arg(to),
    )
}

struct Ext4Plan {
    layout: Ext4Layout,
    nodesize: usize,
    native: bool,
}

fn plan_ext4_to_btrfs(source: &LockedSource, size: u64, allow_loss: bool) -> io::Result<Ext4Plan> {
    let layout = read_ext4_layout(&source.file)?;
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
        confirm_btrfs_loss(
            &format!("{features} cannot be retained on Btrfs"),
            allow_loss,
        )?;
    }

    let mut original = LoopMount::open(&source.path, Filesystem::Ext4, false)?;
    super::protection::check_ext4_flags(original.path(), allow_loss)?;
    if let Some(reason) = copy_reason {
        confirm_btrfs_loss(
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

fn confirm_btrfs_loss(message: &str, allowed: bool) -> io::Result<()> {
    if !allowed {
        return Err(invalid(format!(
            "{message}. Pass --allow-lossy-metadata to proceed"
        )));
    }
    eprintln!("WARNING: {message}");
    Ok(())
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
        format_btrfs(staged.path(), size, label, Some(plan.nodesize))?;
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
    copy_image(&source.path, staged.path())?;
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
        check_ext4(staged.path())?;
    }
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
    run_tool(convert.arg(staged.path()))?;

    let mut converted = LoopMount::open(staged.path(), Filesystem::Btrfs, true)?;
    super::protection::clear_write_protection(converted.path())?;
    // The old filesystem is still available at the source pathname until publish.
    // Remove the tool-created rollback subvolume so the result can convert back
    // using its current files, including edits made after conversion.
    run_tool(
        Command::new("btrfs")
            .args(["subvolume", "delete"])
            .arg(converted.path().join("ext2_saved")),
    )?;
    run_tool(
        Command::new("btrfs")
            .args(["filesystem", "label"])
            .arg(converted.path())
            .arg(label),
    )?;
    if restore_xattrs {
        restore_posix_attributes(original.path(), converted.path())?;
    }
    super::reservations::transfer(original.path(), Some(converted.path()))?;
    super::tree_metadata::restore(
        original.path(),
        converted.path(),
        super::tree_metadata::restore_posix_times,
    )?;
    verify_tree(original.path(), converted.path(), TreeAttributes::Posix)?;
    super::protection::preserve(original.path(), converted.path())?;
    converted.close()?;
    original.close()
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
    check_ntfs_shutdown(source, probe_path)?;
    let original = ReadOnlyMount::open(&source.path, options.user_mapping.as_deref())?;
    check_tree(original.path(), TreeDestination::Btrfs)?;
    if !options.allow_lossy_metadata {
        return Err(invalid(
            "Btrfs import assigns new creation timestamps. Pass --allow-lossy-metadata to proceed",
        ));
    }
    Ok(original)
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
    format_btrfs(staged.path(), size, label, None)?;
    let mut converted = LoopMount::open(staged.path(), Filesystem::Btrfs, true)?;
    copy_tree(
        original.path(),
        converted.path(),
        TreeAttributes::NtfsImport,
    )?;
    super::ntfs_import::restore_metadata(original.path(), converted.path())?;
    converted.close()?;
    original.close()
}

fn format_btrfs(image: &Path, size: u64, label: &str, nodesize: Option<usize>) -> io::Result<()> {
    let mut mkfs = Command::new("mkfs.btrfs");
    mkfs.args(["--quiet", "--nodiscard", "--data", "single"]);
    if let Some(nodesize) = nodesize {
        mkfs.args(["--nodesize", &nodesize.to_string(), "--sectorsize", "4096"]);
    }
    let small = size < 1024 * 1024 * 1024;
    if small && nodesize.is_none_or(|node| node == BLOCK_SIZE as usize) {
        mkfs.args(["--mixed", "--metadata", "single"]);
    } else {
        mkfs.args(["--metadata", if small { "single" } else { "dup" }]);
    }
    if !label.is_empty() {
        mkfs.arg("--label").arg(label);
    }
    run_tool(mkfs.arg(image))
}

fn check_btrfs_tree(source: &Path, options: &Options) -> io::Result<()> {
    ensure_no_subvolumes(source)?;
    let to_ntfs = options.destination == Filesystem::Ntfs;
    if to_ntfs {
        check_ntfs_export_entries(source, options.allow_skipped)?;
    }
    super::protection::check_btrfs_flags(source, to_ntfs, options.allow_lossy_metadata)?;
    if to_ntfs && !options.allow_lossy_metadata {
        super::reservations::transfer(source, None)?;
    }
    super::timestamps::preflight(source, options.destination)?;
    Ok(())
}

fn check_ntfs_export_entries(root: &Path, allow_skipped: bool) -> io::Result<()> {
    let mut skipped_links = 0;
    let mut skipped_special = 0;
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in dir.read_dir()? {
            let entry = entry?;
            if entry.file_name().to_str().is_none() {
                let path = entry.path();
                let relative = path.strip_prefix(root).map_err(io::Error::other)?;
                return Err(invalid(format!(
                    "NTFS export filename is not valid UTF-8: {relative:?}"
                )));
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_symlink() {
                skipped_links += 1;
            } else if !kind.is_file() {
                skipped_special += 1;
            } else if entry.metadata()?.nlink() > MAX_LINK_NAMES {
                let path = entry.path();
                let relative = path.strip_prefix(root).map_err(io::Error::other)?;
                return Err(invalid(format!(
                    "{relative:?} exceeds the NTFS hard-link limit of {MAX_LINK_NAMES}"
                )));
            }
        }
    }
    if !allow_skipped && (skipped_links > 0 || skipped_special > 0) {
        return Err(invalid(format!(
            "conversion would omit {skipped_links} symlinks and {skipped_special} special files. Pass --allow-skipped to permit this"
        )));
    }
    Ok(())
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
    let manifest = tempfile::NamedTempFile::new_in(work.parent().expect("staged image directory"))?;
    timestamp_manifest::write(std::io::BufWriter::new(manifest.as_file()), &times)?;
    original.close()?;
    let converter = env::current_exe()?.with_file_name("ext4-to-ntfs");
    let mut cmd = Command::new(converter);
    cmd.arg(&work)
        .args(["--commit", "--verify-data", "--source-timestamps"])
        .arg(manifest.path());
    if !label.is_empty() {
        cmd.arg("--label").arg(label);
    }
    if options.allow_skipped {
        cmd.arg("--allow-skipped");
    }
    if options.allow_lossy_metadata {
        cmd.arg("--allow-lossy-metadata");
    }
    run_tool(&mut cmd)?;
    copy_image(&work, staged.path())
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
    let mut cmd = Command::new("mkfs.ext4");
    cmd.args([
        "-q",
        "-b",
        "4096",
        "-I",
        "256",
        "-m",
        "0",
        "-O",
        "ea_inode",
        "-E",
        "nodiscard",
        "-N",
    ])
    .arg(inodes.to_string());
    if !label.is_empty() {
        cmd.arg("-L").arg(label);
    }
    run_tool(cmd.arg(image))?;
    let mut converted = LoopMount::open(image, Filesystem::Ext4, true)?;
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
