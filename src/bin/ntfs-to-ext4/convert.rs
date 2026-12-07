use std::io;
use std::process::Command;

use ext4_to_ntfs::filesystem_checks::{check_ext4, check_ntfs, check_ntfs_shutdown, read_label};
use ext4_to_ntfs::image_io::{absolute_filename, run_tool, LockedSource, StagedImage};

use ext4_to_ntfs::ntfs_mount::ReadOnlyMount;

use ext4_to_ntfs::ntfs_tree::{check_tree, TreeDestination};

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
    check_ntfs(&source.path)?;
    let label = match options.label {
        Some(label) => label,
        None => read_label(&source.path)?,
    };
    if label.len() > 16 || label.chars().any(char::is_control) {
        return Err(input_error(
            "volume label cannot be represented as an ext4 label. Supply --label",
        ));
    }
    let image = StagedImage::new(destination.clone(), ".ntfs-to-ext4-")?;
    check_ntfs_shutdown(&source, image.path())?;
    let mut source_mount = ReadOnlyMount::open(&source.path, options.user_mapping.as_deref())?;
    let entries = check_tree(source_mount.path(), TreeDestination::Ext4)?;
    if options.user_mapping.is_some() {
        eprintln!("Using mapped Linux ownership and modes. Windows ACLs will not be copied.");
    } else {
        eprintln!("Using default Linux ownership and modes. Windows ACLs will not be copied.");
    }
    image.file().set_len(size)?;
    let inode_count = (entries + 128).max(size / (16 * 1024));
    let mut mkfs = Command::new("mkfs.ext4");
    mkfs.args([
        "-q",
        "-b",
        "4096",
        "-I",
        "256",
        "-m",
        "0",
        "-E",
        "nodiscard,no_copy_xattrs",
        "-N",
    ])
    .arg(inode_count.to_string())
    .arg("-d")
    .arg(source_mount.path());
    if !label.is_empty() {
        mkfs.arg("-L").arg(&label);
    }
    run_tool(mkfs.arg(image.path()))?;
    metadata::copy_and_verify(
        source_mount.path(),
        image.file(),
        image.path(),
        options.verify_data,
    )?;
    source_mount.close()?;

    check_ext4(image.path())?;
    if read_label(image.path())? != label {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "staged ext4 volume label differs from the requested label",
        ));
    }
    image.publish(&source, false)?;
    println!("Created {} ({size_mib} MiB)", destination.display());
    Ok(())
}
