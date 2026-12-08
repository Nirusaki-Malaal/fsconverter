use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;
use std::process::ExitCode;

use ext4_to_ntfs::adapters::Filesystem;
use ext4_to_ntfs::image::partition_journal::{inspect_partition, Recovery};
use ext4_to_ntfs::image::partition_transaction::RecoveryOutcome;
use ext4_to_ntfs::image::{partition_conversion, partition_preflight};

const USAGE: &str = "Usage:
  partition-converter status GPT_PARTITION
  partition-converter preflight GPT_PARTITION SOURCE DESTINATION
  partition-converter convert GPT_PARTITION SOURCE DESTINATION --commit [--allow-lossy-metadata]
  partition-converter recover GPT_PARTITION

Filesystems: ext4, ntfs, btrfs
Conversion requires an offline GPT data partition with room after its current filesystem
for recovery. NTFS imports require --allow-lossy-metadata.";

fn usage() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, USAGE)
}

fn filesystem(value: &OsStr) -> io::Result<Filesystem> {
    value.to_str().ok_or_else(usage)?.parse()
}

fn run() -> io::Result<()> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [help] if help == "-h" || help == "--help" => println!("{USAGE}"),
        [action, path] if action == "status" => print_status(Path::new(path))?,
        [action, path] if action == "recover" => {
            match partition_conversion::recover(Path::new(path))? {
                RecoveryOutcome::NothingPending => {
                    println!("No interrupted conversion to recover.")
                }
                RecoveryOutcome::StagingDiscarded => {
                    println!("Staging discarded. The source filesystem is intact.")
                }
                RecoveryOutcome::MergeCompleted => {
                    println!("Conversion merge recovered and verified.")
                }
            }
        }
        [action, path] if action == "preflight-ext4-to-btrfs" => {
            let layout = partition_preflight::ext4_to_btrfs(Path::new(path))?;
            print_preflight(layout);
        }
        [action, path, source, destination] if action == "preflight" => {
            let layout = partition_preflight::inspect(
                Path::new(path),
                filesystem(source)?,
                filesystem(destination)?,
                None,
            )?;
            print_preflight(layout);
        }
        [action, path, source, destination, commit, flags @ ..]
            if action == "convert" && commit == "--commit" =>
        {
            let allow_loss = match flags {
                [] => false,
                [flag] if flag == "--allow-lossy-metadata" => true,
                _ => return Err(usage()),
            };
            let source = filesystem(source)?;
            let destination = filesystem(destination)?;
            partition_conversion::convert(Path::new(path), source, destination, allow_loss, None)?;
            println!(
                "Converted {} from {source} to {destination}.",
                Path::new(path).display()
            );
        }
        _ => return Err(usage()),
    }
    Ok(())
}

fn print_preflight(layout: ext4_to_ntfs::image::partition_journal::Layout) {
    let range = layout.snapshot_range();
    println!(
        "Read-only preflight passed. Snapshot range: {}..{} bytes. Conversion must still stage and verify the result.",
        range.start, range.end
    );
}

fn print_status(path: &Path) -> io::Result<()> {
    match inspect_partition(path)? {
        Recovery::Empty => println!("No conversion journal found in the reserved partition tail."),
        Recovery::Staging(tx) => println!(
            "Interrupted staging from {} to {}. The merge was not started.",
            tx.source, tx.destination
        ),
        Recovery::ResumeMerge(tx) => println!(
            "Interrupted publication from {} to {}. The merge must resume before the partition is used.",
            tx.source, tx.destination
        ),
        Recovery::Complete(tx) => println!(
            "Recorded conversion from {} to {} is complete.",
            tx.source, tx.destination
        ),
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("ERROR: {err}");
            ExitCode::FAILURE
        }
    }
}
