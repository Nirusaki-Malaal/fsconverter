#![forbid(unsafe_code)]

use std::env;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use std::process;

use ext4_to_ntfs::engine::ext4_to_ntfs::{convert, ConversionMode, DEFAULT_TEMP_DIR};
use ext4_to_ntfs::filesystems::ntfs::timestamp_manifest;

fn usage() {
    eprintln!(
        "ext4-to-ntfs: ext4 to NTFS 3.1 image converter\n\
         \n\
         USAGE:\n\
           ext4-to-ntfs <ext4_image_or_device> [--label NAME] [--temp-dir DIR] [--commit]\n\
         \n\
         OPTIONS:\n\
           --label NAME     NTFS volume label (defaults to existing ext4 label)\n\
           --temp-dir DIR   Directory for temporary sparse mkfs.ntfs template (default: /tmp)\n\
           --commit         Validate a staged copy and replace an offline regular image file\n\
           --verify-data    Compare file contents before replacing the original image\n\
           --allow-skipped  Permit committing when symlinks or special files would be omitted\n\
           --allow-lossy-metadata  Permit discarding preallocation, extended attributes, and non-default POSIX metadata\n\
                            (Without --commit, the source is opened read-only.)\n"
    );
}

fn run() -> io::Result<()> {
    let mut args = env::args_os().skip(1).peekable();
    if args.peek().is_none() {
        usage();
        process::exit(1);
    }

    let mut target_path: Option<PathBuf> = None;
    let mut label = String::new();
    let mut temp_dir = PathBuf::from(DEFAULT_TEMP_DIR);
    let mut commit = false;
    let mut allow_skipped = false;
    let mut allow_lossy_metadata = false;
    let mut verify_data = false;
    let mut manifest_path = None;

    let mut parse_flags = true;
    while let Some(arg) = args.next() {
        match (parse_flags, arg.to_str()) {
            (true, Some("-h" | "--help")) => {
                usage();
                return Ok(());
            }
            (true, Some("--")) => parse_flags = false,
            (true, Some("--commit")) => commit = true,
            (true, Some("--allow-skipped")) => allow_skipped = true,
            (true, Some("--allow-lossy-metadata")) => allow_lossy_metadata = true,
            (true, Some("--verify-data")) => verify_data = true,
            (true, Some("--dry-run")) => commit = false,
            (true, Some("--source-timestamps")) if manifest_path.is_none() => {
                manifest_path = Some(PathBuf::from(args.next().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "missing source timestamp manifest path",
                    )
                })?));
            }
            (true, Some("--label")) => {
                label = args
                    .next()
                    .and_then(|value| value.into_string().ok())
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "--label requires a UTF-8 value",
                        )
                    })?;
            }
            (true, Some("--temp-dir")) => {
                temp_dir = PathBuf::from(args.next().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "--temp-dir requires a value")
                })?);
            }
            (true, _) if arg.as_bytes().starts_with(b"-") => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown option: {arg:?}"),
                ));
            }
            _ if target_path.is_none() => target_path = Some(PathBuf::from(arg)),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "only one target image/device path may be specified",
                ));
            }
        }
    }

    let target_path = target_path
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing target path"))?;
    if verify_data && !commit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--verify-data requires --commit",
        ));
    }
    if manifest_path.is_some() && (!commit || !verify_data) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "source timestamps require --commit and --verify-data",
        ));
    }
    let timestamps = manifest_path
        .as_deref()
        .map(timestamp_manifest::read)
        .transpose()?;
    convert(
        &target_path,
        &label,
        &temp_dir,
        if commit {
            ConversionMode::Commit {
                allow_skipped,
                allow_lossy_metadata,
                verify_data,
            }
        } else {
            ConversionMode::DryRun
        },
        timestamps.as_ref(),
    )
}

fn main() {
    if let Err(e) = run() {
        eprintln!("ERROR: {e}");
        process::exit(1);
    }
}
