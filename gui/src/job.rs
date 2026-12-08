use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use ext4_to_ntfs::adapters::{Filesystem, Route};
use ext4_to_ntfs::engine::{btrfs, ext4_to_ntfs as forward, ntfs_to_ext4 as reverse, progress};
use ext4_to_ntfs::image::{partition_conversion, partition_preflight};
use ext4_to_ntfs::image_io::{absolute_filename, LockedSource};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub path: PathBuf,
    pub filesystem: Filesystem,
    pub bytes: u64,
    identity: String,
    pub partition: bool,
}

impl Image {
    pub fn read(path: &Path) -> io::Result<Self> {
        let path = absolute_filename(path)?;
        let metadata = fs::symlink_metadata(&path)?;
        if fs::metadata(&path)?.file_type().is_block_device() {
            let path = path.canonicalize()?;
            let device = crate::partitions::list()?
                .into_iter()
                .find(|device| device.path == path)
                .ok_or_else(|| invalid("Choose a GPT partition with a supported filesystem."))?;
            return Self::from_partition(device);
        }
        if !metadata.is_file() {
            return Err(invalid(
                "Choose a regular filesystem image or an offline GPT partition.",
            ));
        }
        let identity = format!(
            "{}:{}:{}:{}:{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec()
        );
        Ok(Self {
            filesystem: Filesystem::detect(&path)?,
            path,
            bytes: metadata.len(),
            identity,
            partition: false,
        })
    }

    pub fn from_partition(device: crate::partitions::Entry) -> io::Result<Self> {
        if device.mounted {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "Unmount the partition before selecting it.",
            ));
        }
        Ok(Self {
            path: device.path,
            filesystem: device
                .filesystem
                .ok_or_else(|| invalid("Partition has no supported filesystem signature."))?,
            bytes: device.bytes,
            identity: format!("partition:{}", device.uuid),
            partition: true,
        })
    }
}

pub fn creates_image(source: &Image, target: Filesystem) -> bool {
    !source.partition && source.filesystem == Filesystem::Ntfs && target == Filesystem::Ext4
}

#[derive(Clone)]
pub struct Job {
    pub image: Image,
    pub target: Filesystem,
    pub output: Option<PathBuf>,
    pub allow_skipped: bool,
    pub allow_loss: bool,
    pub admin: bool,
    pub commit: bool,
}

impl Job {
    fn args(&self) -> Vec<OsString> {
        vec![
            "--worker".into(),
            if self.commit { "convert" } else { "check" }.into(),
            self.image.path.clone().into_os_string(),
            self.image.filesystem.to_string().into(),
            self.target.to_string().into(),
            self.image.identity.clone().into(),
            self.output
                .as_ref()
                .map(|path| path.as_os_str().to_owned())
                .unwrap_or_default(),
            if self.allow_skipped { "yes" } else { "no" }.into(),
            if self.allow_loss { "yes" } else { "no" }.into(),
        ]
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub fn worker(arguments: Vec<OsString>) -> io::Result<()> {
    let [action, path, origin, target, identity, output, skipped, loss]: [OsString; 8] = arguments
        .try_into()
        .map_err(|_| invalid("Invalid worker arguments."))?;
    let uuid = identity
        .to_str()
        .and_then(|value| value.strip_prefix("partition:"));
    if action == "recover" {
        let uuid = uuid.ok_or_else(|| invalid("Recovery requires a partition UUID."))?;
        progress::enable();
        let result = partition_conversion::recover_identified(Path::new(&path), Some(uuid))?;
        use ext4_to_ntfs::image::partition_transaction::RecoveryOutcome;
        println!(
            "{}",
            match result {
                RecoveryOutcome::NothingPending => "No interrupted conversion to recover.",
                RecoveryOutcome::StagingDiscarded =>
                    "Staging discarded. The source filesystem is intact.",
                RecoveryOutcome::MergeCompleted => "Conversion merge recovered and verified.",
            }
        );
        return Ok(());
    }
    let commit = match action.to_str() {
        Some("check") => false,
        Some("convert") => true,
        _ => return Err(invalid("Unknown worker action.")),
    };
    let destination: Filesystem = target
        .to_str()
        .ok_or_else(|| invalid("Invalid destination."))?
        .parse()?;
    let allow_lossy_metadata = loss == "yes";
    progress::enable();
    if let Some(uuid) = uuid {
        if !output.is_empty() || skipped != "no" {
            return Err(invalid(
                "Direct conversion does not accept an output path or skipped files.",
            ));
        }
        let source: Filesystem = origin
            .to_str()
            .ok_or_else(|| invalid("Invalid source."))?
            .parse()?;
        let path = Path::new(&path);
        if commit {
            return partition_conversion::convert(
                path,
                source,
                destination,
                allow_lossy_metadata,
                Some(uuid),
            );
        }
        partition_conversion::validate_consent(
            Route::between(source, destination)?,
            allow_lossy_metadata,
        )?;
        let range =
            partition_preflight::inspect(path, source, destination, Some(uuid))?.snapshot_range();
        println!("Snapshot range {}..{} bytes. The conversion will stage and verify the result before merging.", range.start, range.end);
        return Ok(());
    }
    let image = Image::read(Path::new(&path))?;
    if identity != image.identity.as_str() || origin != image.filesystem.to_string().as_str() {
        return Err(invalid(
            "Image changed since selection. Select it again and run preflight.",
        ));
    }
    let allow_skipped = skipped == "yes";
    match Route::between(image.filesystem, destination)? {
        Route::Ext4ToNtfs => {
            if !commit {
                let source = LockedSource::open(image.path.clone(), false)?;
                source.ensure_detached()?;
                Filesystem::Ext4.check(&source.path)?;
                forward::convert(
                    &source.path,
                    "",
                    Path::new(forward::DEFAULT_TEMP_DIR),
                    forward::ConversionMode::Preflight {
                        allow_skipped,
                        allow_lossy_metadata,
                    },
                    None,
                )?;
                return source.verify_unchanged();
            }
            forward::convert(
                &image.path,
                "",
                Path::new(forward::DEFAULT_TEMP_DIR),
                forward::ConversionMode::Commit {
                    allow_skipped,
                    allow_lossy_metadata,
                    verify_data: true,
                },
                None,
            )
        }
        Route::NtfsToExt4 => {
            let options = reverse::Options {
                source: image.path,
                destination: PathBuf::from(output),
                size_mib: None,
                label: None,
                user_mapping: None,
                verify_data: true,
            };
            if !commit {
                return reverse::preflight(options);
            }
            match std::env::var("PKEXEC_UID")
                .ok()
                .and_then(|uid| uid.parse().ok())
            {
                Some(uid) => reverse::convert_as_owner(options, uid),
                None => reverse::convert(options),
            }
        }
        _ => btrfs::run(btrfs::Options {
            image: image.path,
            destination,
            size_bytes: None,
            label: None,
            user_mapping: None,
            commit,
            allow_skipped,
            allow_lossy_metadata,
        }),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Stage {
    Check,
    Prepare,
    Convert,
    Verify,
    Publish,
}

impl Stage {
    pub fn label(self, partition: bool) -> &'static str {
        match (self, partition) {
            (Self::Check, _) => "Checking source",
            (Self::Prepare, true) => "Preparing partition snapshot",
            (Self::Prepare, false) => "Preparing staging image",
            (Self::Convert, _) => "Converting filesystem",
            (Self::Verify, _) => "Verifying output",
            (Self::Publish, true) => "Merging into partition",
            (Self::Publish, false) => "Publishing image",
        }
    }

    pub fn position(self) -> f32 {
        match self {
            Self::Check => 0.12,
            Self::Prepare => 0.28,
            Self::Convert => 0.55,
            Self::Verify => 0.78,
            Self::Publish => 0.92,
        }
    }

    fn parse(name: &str) -> Option<Self> {
        match name {
            "check" => Some(Self::Check),
            "prepare" => Some(Self::Prepare),
            "convert" => Some(Self::Convert),
            "verify" => Some(Self::Verify),
            "publish" => Some(Self::Publish),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Failure {
    pub code: String,
    pub message: String,
}

impl Failure {
    pub fn from_error(error: io::Error) -> Self {
        let code = match error.kind() {
            io::ErrorKind::PermissionDenied => "FS-ACCESS",
            io::ErrorKind::NotFound => "FS-NOT-FOUND",
            io::ErrorKind::AlreadyExists => "FS-EXISTS",
            io::ErrorKind::InvalidInput => "FS-INPUT",
            io::ErrorKind::InvalidData => "FS-DATA",
            io::ErrorKind::Unsupported => "FS-UNSUPPORTED",
            io::ErrorKind::WouldBlock | io::ErrorKind::ResourceBusy => "FS-BUSY",
            io::ErrorKind::StorageFull => "FS-NO-SPACE",
            _ => "FS-TOOL",
        };
        Self {
            code: code.into(),
            message: error.to_string(),
        }
    }
}

pub enum Event {
    Progress(Stage),
    Log(String),
    Finished(Result<(), Failure>),
}

pub fn start(job: Job) -> Receiver<Event> {
    start_worker(job.args(), job.admin)
}

pub fn start_recovery(path: PathBuf, uuid: String) -> Receiver<Event> {
    start_worker(
        vec![
            "--worker".into(),
            "recover".into(),
            path.into_os_string(),
            OsString::new(),
            OsString::new(),
            format!("partition:{uuid}").into(),
            OsString::new(),
            "no".into(),
            "no".into(),
        ],
        true,
    )
}

fn start_worker(args: Vec<OsString>, admin: bool) -> Receiver<Event> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let result =
            launch(args, admin, &sender).unwrap_or_else(|err| Err(Failure::from_error(err)));
        let _ = sender.send(Event::Finished(result));
    });
    receiver
}

fn launch(
    args: Vec<OsString>,
    admin: bool,
    sender: &Sender<Event>,
) -> io::Result<Result<(), Failure>> {
    let executable = std::env::current_exe()?;
    let mut command = if admin {
        let mut launcher = Command::new("/usr/bin/pkexec");
        launcher.arg(executable);
        launcher
    } else {
        Command::new(executable)
    };
    let mut child = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    thread::scope(|scope| {
        scope.spawn(|| read_lines(stdout, sender, false));
        let errors = scope.spawn(|| read_lines(stderr, sender, true));
        let status = child.wait()?;
        let error = errors
            .join()
            .map_err(|_| io::Error::other("Could not read worker diagnostics"))??;
        if status.success() {
            return Ok(Ok(()));
        }
        if let Some(error) = error {
            return Ok(Err(error));
        }
        Ok(Err(if admin && matches!(status.code(), Some(126 | 127)) {
            Failure {
                code: "FS-AUTH".into(),
                message: "Administrator authorization was cancelled or unavailable.".into(),
            }
        } else {
            Failure {
                code: status
                    .code()
                    .map(|code| format!("EXIT-{code}"))
                    .unwrap_or_else(|| format!("SIGNAL-{}", status.signal().unwrap_or(0))),
                message: "The conversion worker stopped. Review the activity log.".into(),
            }
        }))
    })
}

fn read_lines(
    reader: impl Read,
    sender: &Sender<Event>,
    controls: bool,
) -> io::Result<Option<Failure>> {
    let mut error = None;
    for bytes in BufReader::new(reader).split(b'\n') {
        let bytes = bytes?;
        let line = String::from_utf8_lossy(&bytes);
        if controls {
            if let Some(stage) = line
                .strip_prefix("FSCONVERTER_STAGE ")
                .and_then(Stage::parse)
            {
                let _ = sender.send(Event::Progress(stage));
                continue;
            }
            if let Some((code, message)) = line
                .strip_prefix("FSCONVERTER_ERROR ")
                .and_then(|line| line.split_once(' '))
            {
                error = Some(Failure {
                    code: code.into(),
                    message: message.into(),
                });
                continue;
            }
        }
        if !line.is_empty() {
            let _ = sender.send(Event::Log(line.into_owned()));
        }
    }
    Ok(error)
}
