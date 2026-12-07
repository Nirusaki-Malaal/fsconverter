use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::fs::{self, File, FileTimes};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

use ext4_to_ntfs::ext4::{BLOCK_SIZE, EXT4_FEATURE_INCOMPAT_EA_INODE};
use ext4_to_ntfs::filesystem_checks::{
    check_ext4, check_ntfs_shutdown, ext4_quota_features, read_ext4_feature_flags, read_label,
    EXT4_RO_COMPAT_QUOTA,
};
use ext4_to_ntfs::image_io::{absolute_filename, run_tool, LockedSource, StagedImage};
use ext4_to_ntfs::ntfs_mount::ReadOnlyMount;
use ext4_to_ntfs::ntfs_tree::{check_tree, TreeDestination};

use super::filesystem::{capture, ensure_no_subvolumes, has_btrfs_quotas, Filesystem};
use super::mount::LoopMount;
use super::{invalid, Options};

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
    if origin == Filesystem::Ext4 && size < source.size() {
        return Err(invalid(
            "native ext4-to-Btrfs conversion cannot shrink the source geometry",
        ));
    }

    origin.check(&source.path)?;
    if origin == Filesystem::Ext4 {
        if let Some(features) = ext4_quota_features(read_ext4_feature_flags(&source.file)?.1) {
            let message = format!("{features} cannot be retained on Btrfs");
            if !options.allow_lossy_metadata {
                return Err(invalid(format!(
                    "{message}. Pass --allow-lossy-metadata to proceed"
                )));
            }
            eprintln!("WARNING: {message}");
        }
    }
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
            Filesystem::Ext4 => {
                let mut original = LoopMount::open(&source.path, origin, false)?;
                check_ext4_tree(original.path(), options.allow_lossy_metadata)?;
                original.close()?;
            }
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
        Filesystem::Ext4 => {
            native_ext4_to_btrfs(&source, &staged, size, &label, options.allow_lossy_metadata)?
        }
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

fn check_ext4_tree(root: &Path, allow_loss: bool) -> io::Result<()> {
    match root.join("ext2_saved").symlink_metadata() {
        Ok(_) => {
            return Err(invalid(
                "the source root already contains ext2_saved, reserved by btrfs-convert",
            ))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    super::protection::check_ext4_flags(root, allow_loss)
}

fn native_ext4_to_btrfs(
    source: &LockedSource,
    staged: &StagedImage,
    size: u64,
    label: &str,
    allow_loss: bool,
) -> io::Result<()> {
    let mut original = LoopMount::open(&source.path, Filesystem::Ext4, false)?;
    check_ext4_tree(original.path(), allow_loss)?;
    copy_image(&source.path, staged.path())?;
    staged.verify_named_file()?;
    if size > source.size() {
        staged.file().set_len(size)?;
        run_tool(Command::new("resize2fs").arg(staged.path()))?;
    }
    let (incompat, ro_compat) = read_ext4_feature_flags(&source.file)?;
    let restore_xattrs = incompat & EXT4_FEATURE_INCOMPAT_EA_INODE != 0;
    if ro_compat & EXT4_RO_COMPAT_QUOTA != 0 {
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
    if restore_xattrs || ro_compat & EXT4_RO_COMPAT_QUOTA != 0 {
        check_ext4(staged.path())?;
    }
    let mut convert = Command::new("btrfs-convert");
    convert.arg("--no-progress");
    if restore_xattrs {
        // btrfs-convert cannot read all external ext4 xattr values itself.
        convert.arg("--no-xattr");
    }
    if !label.is_empty() {
        convert.arg("--label").arg(label);
    }
    run_tool(convert.arg(staged.path()))?;

    let mut converted = LoopMount::open(staged.path(), Filesystem::Btrfs, true)?;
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
    let original_root = original.path().metadata()?;
    File::open(converted.path())?.set_times(
        FileTimes::new()
            .set_accessed(original_root.accessed()?)
            .set_modified(original_root.modified()?),
    )?;
    super::protection::preserve(original.path(), converted.path())?;
    verify_tree(original.path(), converted.path(), TreeAttributes::Posix)?;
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
    let mut mkfs = Command::new("mkfs.btrfs");
    mkfs.args(["--quiet", "--nodiscard", "--data", "single"]);
    if size < 1024 * 1024 * 1024 {
        mkfs.args(["--mixed", "--metadata", "single"]);
    } else {
        mkfs.args(["--metadata", "dup"]);
    }
    if !label.is_empty() {
        mkfs.arg("--label").arg(label);
    }
    run_tool(mkfs.arg(staged.path()))?;
    let mut converted = LoopMount::open(staged.path(), Filesystem::Btrfs, true)?;
    copy_tree(original.path(), converted.path(), TreeAttributes::None)?;
    super::ntfs_import::restore_metadata(original.path(), converted.path())?;
    converted.close()?;
    original.close()
}

fn check_btrfs_tree(source: &Path, options: &Options) -> io::Result<()> {
    ensure_no_subvolumes(source)?;
    let to_ntfs = options.destination == Filesystem::Ntfs;
    super::protection::check_btrfs_flags(source, to_ntfs, options.allow_lossy_metadata)?;
    if to_ntfs && !options.allow_lossy_metadata {
        super::reservations::transfer(source, None)?;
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
        populate_ext4(original.path(), staged.path(), size, label, true)?;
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
    populate_ext4(original.path(), &work, size, "", false)?;
    original.close()?;
    let converter = env::current_exe()?.with_file_name("ext4-to-ntfs");
    let mut cmd = Command::new(converter);
    cmd.arg(&work).args(["--commit", "--verify-data"]);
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
    preserve_reservations: bool,
) -> io::Result<()> {
    let inodes = (count_ext4_inodes(source)? + 128).max(size / 16384);
    let mut cmd = Command::new("mkfs.ext4");
    cmd.args([
        "-q",
        "-b",
        "4096",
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
    if preserve_reservations {
        super::reservations::transfer(source, Some(converted.path()))?;
    }
    super::protection::preserve(source, converted.path())?;
    verify_tree(source, converted.path(), TreeAttributes::BtrfsExport)?;
    let times = super::timestamps::collect(source, converted.path())?;
    converted.close()?;
    super::timestamps::apply(image, &times)
}

fn trailing_slash(path: &Path) -> OsString {
    let mut str = path.as_os_str().to_os_string();
    str.push("/");
    str
}

#[derive(Clone, Copy)]
enum TreeAttributes {
    None,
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
        TreeAttributes::None => {}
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
