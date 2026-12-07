use std::io;

use ext4_to_ntfs::adapters::{ext4, ntfs, Filesystem};
use ext4_to_ntfs::filesystem_checks::read_label;
use ext4_to_ntfs::image_io::{absolute_filename, LockedSource, StagedImage};

use super::{input_error, metadata, Options, MIB};

pub fn convert(options: Options) -> io::Result<()> {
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
    let inode_count = (entries + 128).max(size / (16 * 1024));
    ext4::format(
        image.path(),
        &label,
        inode_count,
        ext4::Population::FromTree(source_mount.path()),
    )?;
    metadata::copy_and_verify(
        source_mount.path(),
        image.file(),
        image.path(),
        options.verify_data,
    )?;
    source_mount.close()?;

    ext4::check(image.path())?;
    Filesystem::Ext4.check_output_label(image.path(), &label)?;
    image.publish(&source, false)?;
    println!("Created {} ({size_mib} MiB)", destination.display());
    Ok(())
}
