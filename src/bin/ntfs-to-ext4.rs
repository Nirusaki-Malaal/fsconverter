#![forbid(unsafe_code)]

use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const MIB: u64 = 1024 * 1024;
const USAGE: &str =
    "Usage: ntfs-to-ext4 [--size-mib MIB] [--label NAME] [--] <source.ntfs.img> <new.ext4.img>";

struct Options {
    source: PathBuf,
    destination: PathBuf,
    size_mib: Option<u64>,
    label: Option<String>,
}

fn input_error(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> io::Result<Option<Options>> {
    let mut args = args.into_iter();
    let mut paths = Vec::new();
    let mut size_mib = None;
    let mut label = None;
    let mut parse_flags = true;

    while let Some(arg) = args.next() {
        match (parse_flags, arg.to_str()) {
            (true, Some("-h" | "--help")) => return Ok(None),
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
    }))
}

fn run_tool(command: &mut Command) -> io::Result<()> {
    let name = command.get_program().to_string_lossy().into_owned();
    let status = command
        .status()
        .map_err(|err| io::Error::new(err.kind(), format!("could not run {name}: {err}")))?;
    if !status.success() {
        return Err(io::Error::other(format!("{name} failed ({status})")));
    }
    Ok(())
}

struct ReadOnlyMount {
    directory: tempfile::TempDir,
    underlying_device: u64,
    active: bool,
}

impl ReadOnlyMount {
    fn open(source: &Path) -> io::Result<Self> {
        let directory = tempfile::Builder::new().prefix("ntfs-to-ext4-").tempdir()?;
        let underlying_device = directory.path().metadata()?.dev();
        let mut mount = Self {
            directory,
            underlying_device,
            active: false,
        };
        let result = run_tool(
            Command::new("ntfs-3g")
                .args(["-o", "ro,norecover,nodev,nosuid,noexec,no_def_opts,streams_interface=xattr,fmask=0177,dmask=0077,usermapping=/dev/null"])
                .arg(source)
                .arg(mount.directory.path())
                .env("LC_ALL", "C.UTF-8"),
        );
        mount.active = mount.directory.path().metadata()?.dev() != mount.underlying_device;
        result?;
        if !mount.active {
            return Err(io::Error::other("ntfs-3g did not mount the source image"));
        }
        Ok(mount)
    }

    fn close(&mut self) -> io::Result<()> {
        run_tool(
            Command::new("fusermount3")
                .arg("-u")
                .arg(self.directory.path()),
        )?;
        self.active = false;
        Ok(())
    }
}

impl Drop for ReadOnlyMount {
    fn drop(&mut self) {
        if self.active && self.close().is_err() {
            // A lazy unmount can detach a busy read-only mount during cleanup.
            let _ = run_tool(
                Command::new("fusermount3")
                    .args(["-u", "-z"])
                    .arg(self.directory.path()),
            );
        }
    }
}

fn check_tree(root: &Path) -> io::Result<u64> {
    let mut pending = vec![root.to_path_buf()];
    let mut count = 0;
    while let Some(path) = pending.pop() {
        let kind = path.symlink_metadata()?.file_type();
        if !(kind.is_file() || kind.is_dir() || kind.is_symlink()) {
            return Err(input_error(format!(
                "unsupported special file {}",
                path.display()
            )));
        }
        if path == root.join("lost+found") && !kind.is_dir() {
            return Err(input_error(
                "the source has a non-directory named lost+found at its root",
            ));
        }
        if xattr::list(&path)
            .map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("could not inspect streams on {}: {err}", path.display()),
                )
            })?
            .any(|name| name.as_bytes().starts_with(b"user."))
        {
            return Err(input_error(format!(
                "alternate NTFS data streams require separate export: {}",
                path.strip_prefix(root).unwrap_or(&path).display()
            )));
        }

        count += 1;
        if kind.is_dir() {
            for entry in fs::read_dir(&path)? {
                let entry = entry?;
                if entry.file_name().as_bytes().len() > 255 {
                    return Err(input_error(format!(
                        "filename exceeds the ext4 limit of 255 bytes: {}",
                        entry.path().display()
                    )));
                }
                pending.push(entry.path());
            }
        }
    }
    Ok(count)
}

fn convert(options: Options) -> io::Result<()> {
    let source = options.source.canonicalize()?;
    let source_metadata = source.metadata()?;
    if !source_metadata.is_file() {
        return Err(input_error("source must be a regular NTFS volume image"));
    }

    let destination_name = options
        .destination
        .file_name()
        .ok_or_else(|| input_error("destination must have a filename"))?;
    let parent = options
        .destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()?;
    let destination = parent.join(destination_name);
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
        let source_mib = source_metadata.len().div_ceil(MIB);
        source_mib + source_mib.div_ceil(8) + 64
    });
    let size = size_mib
        .checked_mul(MIB)
        .ok_or_else(|| input_error("destination image size exceeds the supported range"))?;
    let mut source_mount = ReadOnlyMount::open(&source)?;
    let entries = check_tree(source_mount.directory.path())?;

    // Stage beside the destination so the checked image can be published without replacing a file.
    let staging = tempfile::Builder::new()
        .prefix(".ntfs-to-ext4-")
        .tempdir_in(&parent)?;
    let image = tempfile::NamedTempFile::new_in(staging.path())?;
    image.as_file().set_len(size)?;
    let inode_count = (entries + 128).max(size / (16 * 1024));
    let mut mkfs = Command::new("mkfs.ext4");
    mkfs.args([
        "-q",
        "-b",
        "4096",
        "-m",
        "0",
        "-E",
        "nodiscard,no_copy_xattrs",
        "-N",
    ])
    .arg(inode_count.to_string())
    .arg("-d")
    .arg(source_mount.directory.path());
    if let Some(label) = options.label {
        mkfs.arg("-L").arg(label);
    }
    run_tool(mkfs.arg(image.path()))?;
    source_mount.close()?;

    run_tool(Command::new("e2fsck").args(["-f", "-n"]).arg(image.path()))?;
    image.as_file().sync_all()?;
    image
        .persist_noclobber(&destination)
        .map_err(|err| err.error)?;
    File::open(parent)?.sync_all()?;
    println!("Created {} ({size_mib} MiB)", destination.display());
    Ok(())
}

fn main() -> ExitCode {
    match parse_args(env::args_os().skip(1)) {
        Ok(Some(options)) => match convert(options) {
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
