#![forbid(unsafe_code)]

mod conversion;
mod filesystem;
mod mount;
mod ntfs_import;
mod protection;
mod reservations;
mod timestamps;
mod tree_metadata;
mod xattr_geometry;

use std::env;
use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::ExitCode;

use filesystem::Filesystem;

const USAGE: &str = "Usage: btrfs-converter --to {btrfs|ext4|ntfs} [--commit] [--size-mib MIB] [--label NAME] [--user-mapping FILE] [--allow-skipped] [--allow-lossy-metadata] [--] IMAGE";

struct Options {
    image: PathBuf,
    destination: Filesystem,
    size_bytes: Option<u64>,
    label: Option<String>,
    user_mapping: Option<PathBuf>,
    commit: bool,
    allow_skipped: bool,
    allow_lossy_metadata: bool,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn parse(args: impl IntoIterator<Item = OsString>) -> io::Result<Option<Options>> {
    let mut args = args.into_iter();
    let mut image = None;
    let mut destination = None;
    let mut size_bytes = None;
    let mut label = None;
    let mut user_mapping = None;
    let mut commit = false;
    let mut allow_skipped = false;
    let mut allow_lossy_metadata = false;
    let mut flags = true;

    while let Some(arg) = args.next() {
        match (flags, arg.to_str()) {
            (true, Some("--help" | "-h")) => return Ok(None),
            (true, Some("--")) => flags = false,
            (true, Some("--commit")) => commit = true,
            (true, Some("--allow-skipped")) => allow_skipped = true,
            (true, Some("--allow-lossy-metadata")) => allow_lossy_metadata = true,
            (true, Some("--to")) if destination.is_none() => {
                destination = Some(
                    args.next()
                        .and_then(|v| v.to_str()?.parse().ok())
                        .ok_or_else(|| invalid("--to requires btrfs, ext4, or ntfs"))?,
                );
            }
            (true, Some("--size-mib")) if size_bytes.is_none() => {
                size_bytes = Some(
                    args.next()
                        .and_then(|v| v.to_str()?.parse::<u64>().ok())
                        .filter(|&v| v >= 32)
                        .and_then(|v| v.checked_mul(1024 * 1024))
                        .ok_or_else(|| {
                            invalid("--size-mib requires a whole number of at least 32 MiB")
                        })?,
                );
            }
            (true, Some("--label")) if label.is_none() => {
                label = Some(
                    args.next()
                        .and_then(|v| v.into_string().ok())
                        .ok_or_else(|| invalid("--label requires a UTF-8 value"))?,
                );
            }
            (true, Some("--user-mapping")) if user_mapping.is_none() => {
                user_mapping = Some(
                    args.next()
                        .map(PathBuf::from)
                        .ok_or_else(|| invalid("--user-mapping requires a mapping file"))?,
                );
            }
            (true, _) if arg.as_bytes().starts_with(b"-") => {
                return Err(invalid(format!("unknown or repeated option {arg:?}")));
            }
            _ if image.is_none() => image = Some(PathBuf::from(arg)),
            _ => return Err(invalid("expected exactly one source image")),
        }
    }

    let destination = destination.ok_or_else(|| invalid("missing --to destination"))?;
    if allow_skipped && destination != Filesystem::Ntfs {
        return Err(invalid(
            "--allow-skipped applies only when converting to NTFS",
        ));
    }
    Ok(Some(Options {
        image: image.ok_or_else(|| invalid("missing source image"))?,
        destination,
        size_bytes,
        label,
        user_mapping,
        commit,
        allow_skipped,
        allow_lossy_metadata,
    }))
}

fn main() -> ExitCode {
    let outcome = parse(env::args_os().skip(1)).and_then(|options| match options {
        Some(options) => conversion::run(options),
        None => {
            println!("{USAGE}");
            Ok(())
        }
    });
    if let Err(err) = outcome {
        eprintln!("ERROR: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
