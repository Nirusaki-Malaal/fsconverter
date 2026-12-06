#![forbid(unsafe_code)]

use std::env;
use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::ExitCode;

mod convert;
mod metadata;
mod tree;

const MIB: u64 = 1024 * 1024;
const USAGE: &str =
    "Usage: ntfs-to-ext4 [--size-mib MIB] [--label NAME] [--user-mapping FILE] [--verify-data] [--] <source.ntfs.img> <new.ext4.img>";

struct Options {
    source: PathBuf,
    destination: PathBuf,
    size_mib: Option<u64>,
    label: Option<String>,
    user_mapping: Option<PathBuf>,
    verify_data: bool,
}

fn input_error(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> io::Result<Option<Options>> {
    let mut args = args.into_iter();
    let mut paths = Vec::new();
    let mut size_mib = None;
    let mut label = None;
    let mut user_mapping = None;
    let mut verify_data = false;
    let mut parse_flags = true;

    while let Some(arg) = args.next() {
        match (parse_flags, arg.to_str()) {
            (true, Some("-h" | "--help")) => return Ok(None),
            (true, Some("--verify-data")) => verify_data = true,
            (true, Some("--")) => parse_flags = false,
            (true, Some("--size-mib")) if size_mib.is_none() => {
                size_mib = Some(
                    args.next()
                        .and_then(|value| value.to_str()?.parse::<u64>().ok())
                        .filter(|&size| size >= 16 && size.checked_mul(MIB).is_some())
                        .ok_or_else(|| {
                            input_error("--size-mib requires a whole number of at least 16 MiB")
                        })?,
                );
            }
            (true, Some("--label")) if label.is_none() => {
                let value = args
                    .next()
                    .and_then(|value| value.into_string().ok())
                    .filter(|value| value.len() <= 16)
                    .ok_or_else(|| {
                        input_error("--label requires a UTF-8 value of at most 16 bytes")
                    })?;
                label = Some(value);
            }
            (true, Some("--user-mapping")) if user_mapping.is_none() => {
                let path = args
                    .next()
                    .map(PathBuf::from)
                    .ok_or_else(|| input_error("--user-mapping requires a mapping file"))?;
                user_mapping = Some(path);
            }
            (true, _) if arg.as_bytes().starts_with(b"-") => {
                return Err(input_error(format!("unknown or repeated option {arg:?}")));
            }
            _ => paths.push(PathBuf::from(arg)),
        }
    }

    let [source, destination] = paths
        .try_into()
        .map_err(|_| input_error("expected an NTFS source image and a new ext4 image path"))?;
    Ok(Some(Options {
        source,
        destination,
        size_mib,
        label,
        user_mapping,
        verify_data,
    }))
}

fn main() -> ExitCode {
    match parse_args(env::args_os().skip(1)) {
        Ok(Some(options)) => match convert::convert(options) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("ERROR: {err}");
                ExitCode::FAILURE
            }
        },
        Ok(None) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("ERROR: {err}\n{USAGE}");
            ExitCode::FAILURE
        }
    }
}
