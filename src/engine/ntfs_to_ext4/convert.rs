use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::path::Path;

use rustix::fs::{fchown, Uid};

use crate::adapters::{ext4, ntfs, Filesystem};
use crate::engine::progress::{report, Stage};
use crate::image::checks::read_label;
use crate::image::io::{absolute_filename, LockedSource, StagedImage};

use super::{input_error, metadata, Options, MIB};

pub fn convert(options: Options) -> io::Result<()> {
    run(options, true, None)
}

pub fn preflight(options: Options) -> io::Result<()> {
    run(options, false, None)
}

/// Assign the new image to the desktop user before an elevated conversion publishes it.
pub fn convert_as_owner(options: Options, owner: u32) -> io::Result<()> {
    if owner == u32::MAX {
        return Err(input_error("invalid output owner"));
    }
    run(options, true, Some(Uid::from_raw(owner)))
}

fn run(options: Options, commit: bool, owner: Option<Uid>) -> io::Result<()> {
    report(Stage::Check);
    let source = LockedSource::open(options.source.canonicalize()?, false)?;
    source.ensure_detached()?;
    let destination = absolute_filename(&options.destination)?;
    match destination.symlink_metadata() {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "destination already exists",
            ))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    let size_mib = options.size_mib.unwrap_or_else(|| {
        let source_mib = source.size().div_ceil(MIB);
        source_mib + source_mib.div_ceil(8) + 64
    });
    let size = size_mib
        .checked_mul(MIB)
        .ok_or_else(|| input_error("destination image size exceeds the supported range"))?;
    ntfs::check(&source.path)?;
    let label = match options.label {
        Some(label) => label,
        None => read_label(&source.path)?,
    };
    Filesystem::Ext4.validate_label(&label).map_err(|_| {
        input_error("volume label cannot be represented as an ext4 label. Supply --label")
    })?;
    if !commit {
        let mut import = ntfs::open_import(
            &source,
            &destination,
            options.user_mapping.as_deref(),
            Filesystem::Ext4,
        )?;
        import.mount.close()?;
        return source.verify_unchanged();
    }
    report(Stage::Prepare);
    let image = StagedImage::new(destination.clone(), ".ntfs-to-ext4-")?;
    let ntfs::Import {
        mount: mut source_mount,
        entries,
    } = ntfs::open_import(
        &source,
        image.path(),
        options.user_mapping.as_deref(),
        Filesystem::Ext4,
    )?;
    if options.user_mapping.is_some() {
        eprintln!("Using mapped Linux ownership and modes. Windows ACLs will not be copied.");
    } else {
        eprintln!("Using default Linux ownership and modes. Windows ACLs will not be copied.");
    }
    image.file().set_len(size)?;
    report(Stage::Convert);
    populate(
        &source_mount,
        entries,
        image.file(),
        image.path(),
        &label,
        options.verify_data,
    )?;
    source_mount.close()?;

    report(Stage::Verify);
    ext4::check(image.path())?;
    Filesystem::Ext4.check_output_label(image.path(), &label)?;
    if let Some(owner) = owner {
        fchown(image.file(), Some(owner), None)?;
    }
    report(Stage::Publish);
    image.publish(&source, false)?;
    println!("Created {} ({size_mib} MiB)", destination.display());
    Ok(())
}

fn populate(
    source: &crate::filesystems::ntfs::mount::ReadOnlyMount,
    entries: u64,
    mut image: &File,
    path: &Path,
    label: &str,
    verify_data: bool,
) -> io::Result<()> {
    let inode_count = (entries + 128).max(image.seek(SeekFrom::End(0))? / (16 * 1024));
    ext4::format(
        path,
        label,
        inode_count,
        ext4::Population::FromTree(source.path()),
    )?;
    metadata::copy_and_verify(source.path(), image, path, verify_data)
}

pub(crate) fn stage_partition(source: &Path, snapshot: &Path) -> io::Result<()> {
    let ntfs::PartitionImport {
        import: ntfs::Import { mut mount, entries },
        label,
        ..
    } = ntfs::prepare_partition_import(source, snapshot, Filesystem::Ext4)?;
    let staged = File::open(snapshot)?;
    populate(&mount, entries, &staged, snapshot, &label, true)?;
    mount.close()?;
    if Filesystem::detect(snapshot)? != Filesystem::Ext4 {
        return Err(input_error(
            "snapshot does not contain an unambiguous ext4 filesystem",
        ));
    }
    Filesystem::Ext4.check_output_label(snapshot, &label)?;
    Filesystem::Ext4.check(snapshot)
}
