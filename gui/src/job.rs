use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use crate::partitions::Entry;
use ext4_to_ntfs::adapters::{Filesystem, Route};
use ext4_to_ntfs::engine::progress;
use ext4_to_ntfs::image::{partition_conversion, partition_preflight};

pub struct Job {
    pub partition: Entry,
    pub target: Filesystem,
    pub allow_loss: bool,
    pub verify_contents: bool,
    pub allow_rewriting: bool,
    pub ntfs_mapping: Option<PathBuf>,
    pub commit: bool,
}

impl Job {
    fn args(self) -> Vec<OsString> {
        let mut args = vec![
            "--worker".into(),
            if self.commit { "convert" } else { "check" }.into(),
            self.partition.path.into_os_string(),
            self.partition.uuid.into(),
            self.partition
                .filesystem
                .expect("selected filesystem")
                .to_string()
                .into(),
            self.target.to_string().into(),
            if self.allow_loss { "yes" } else { "no" }.into(),
        ];
        if !self.verify_contents {
            args.push("--skip-content-verification".into());
        }
        if self.allow_rewriting {
            args.push("--allow-data-rewrite".into());
        }
        args.extend(self.ntfs_mapping.map(PathBuf::into_os_string));
        args
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub fn worker(arguments: Vec<OsString>) -> io::Result<()> {
    let [action, path, uuid, route @ ..] = arguments.as_slice() else {
        return Err(invalid("Invalid worker arguments."));
    };
    let path = Path::new(path);
    let uuid = uuid
        .to_str()
        .ok_or_else(|| invalid("Invalid partition UUID."))?;
    progress::enable();
    match (action.to_str(), route) {
        (Some("recover"), []) => {
            use ext4_to_ntfs::image::partition_transaction::RecoveryOutcome;
            let result = partition_conversion::recover_identified(path, Some(uuid))?;
            println!(
                "{}",
                match result {
                    RecoveryOutcome::NothingPending => "No interrupted conversion to recover.",
                    RecoveryOutcome::StagingDiscarded =>
                        "Staging discarded. The source filesystem is intact.",
                    RecoveryOutcome::MergeCompleted => "Conversion merge recovered and verified.",
                }
            );
            Ok(())
        }
        (Some(action @ ("check" | "convert")), [origin, target, consent, mapping @ ..]) => {
            let source = origin
                .to_str()
                .ok_or_else(|| invalid("Invalid source."))?
                .parse()?;
            let destination = target
                .to_str()
                .ok_or_else(|| invalid("Invalid destination."))?
                .parse()?;
            let allow_loss = match consent.to_str() {
                Some("yes") => true,
                Some("no") => false,
                _ => return Err(invalid("Invalid metadata consent.")),
            };
            let mut verify_contents = true;
            let mut allow_rewriting = false;
            let mut mapping = mapping;
            while let [flag, rest @ ..] = mapping {
                if flag == "--skip-content-verification" && verify_contents {
                    verify_contents = false;
                } else if flag == "--allow-data-rewrite" && !allow_rewriting {
                    allow_rewriting = true;
                } else if flag.to_string_lossy().starts_with("--") {
                    return Err(invalid("Invalid or duplicate worker option."));
                } else {
                    break;
                }
                mapping = rest;
            }
            let mapping = match mapping {
                [] => None,
                [path] => Some(Path::new(path)),
                _ => return Err(invalid("Invalid mapping arguments.")),
            };
            if action == "convert" {
                if !verify_contents {
                    println!("Full file-content verification disabled. Filesystem structure and file-block protection checks remain enabled.");
                }
                return ext4_to_ntfs::engine::verification::with_content_verification(
                    verify_contents,
                    || {
                        ext4_to_ntfs::engine::mixed::with_rewriting(allow_rewriting, || {
                            partition_conversion::convert_with_ntfs_mapping(
                                path,
                                source,
                                destination,
                                allow_loss,
                                Some(uuid),
                                mapping,
                            )
                        })
                    },
                );
            }
            if let Some(mapping) = mapping {
                partition_conversion::check_ntfs_mapping(source, destination, allow_loss, mapping)?;
            } else {
                partition_conversion::validate_consent(
                    Route::between(source, destination)?,
                    allow_loss,
                )?;
            }
            let range = ext4_to_ntfs::engine::mixed::with_rewriting(allow_rewriting, || partition_preflight::inspect_with_consent(
                path,
                source,
                destination,
                Some(uuid),
                allow_loss,
            ))?
            .snapshot_range();
            println!("Snapshot range {}..{} bytes. The conversion will stage and verify the result before merging.", range.start, range.end);
            Ok(())
        }
        _ => Err(invalid("Invalid worker arguments.")),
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
    pub fn label(self) -> &'static str {
        match self {
            Self::Check => "Checking source",
            Self::Prepare => "Preparing partition snapshot",
            Self::Convert => "Converting filesystem",
            Self::Verify => "Verifying output",
            Self::Publish => "Merging into partition",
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
    start_worker(job.args())
}

pub fn start_recovery(path: PathBuf, uuid: String) -> Receiver<Event> {
    start_worker(vec![
        "--worker".into(),
        "recover".into(),
        path.into_os_string(),
        uuid.into(),
    ])
}

fn start_worker(args: Vec<OsString>) -> Receiver<Event> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let result = launch(args, &sender).unwrap_or_else(|err| Err(Failure::from_error(err)));
        let _ = sender.send(Event::Finished(result));
    });
    receiver
}

fn launch(args: Vec<OsString>, sender: &Sender<Event>) -> io::Result<Result<(), Failure>> {
    let executable = std::env::current_exe()?;
    let mut child = Command::new("/usr/bin/pkexec")
        .arg(executable)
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
        Ok(Err(if matches!(status.code(), Some(126 | 127)) {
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
