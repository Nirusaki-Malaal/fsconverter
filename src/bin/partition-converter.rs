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
  partition-converter preflight GPT_PARTITION SOURCE DESTINATION [--allow-lossy-metadata] [--ntfs-user-map FILE] [--allow-data-rewrite] [--free-block]
  partition-converter convert GPT_PARTITION SOURCE DESTINATION --commit [--allow-lossy-metadata] [--ntfs-user-map FILE] [--allow-data-rewrite] [--free-block]
  partition-converter recover GPT_PARTITION

Filesystems: ext4, ntfs, btrfs
All six routes preserve file block locations for supported layouts.
Conversion requires an offline GPT partition with room for metadata recovery.
--allow-lossy-metadata permits the route's documented permission and metadata replacements.
--allow-data-rewrite enables resident NTFS files and reversible alternate-stream translation.
Nonresident stream blocks are reused. Resident values require free clusters.
--free-block stages NTFS to ext4 as redo records in blocks free in both layouts.
Other unsupported layouts are refused. Rewriting is disabled by default.";

fn usage() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, USAGE)
}

fn filesystem(value: &OsStr) -> io::Result<Filesystem> {
    value.to_str().ok_or_else(usage)?.parse()
}

fn options(mut flags: &[OsString]) -> io::Result<(bool, Option<&Path>, bool, bool, bool)> {
    let mut allow_loss = false;
    let mut ntfs_map = None;
    let mut allow_shrink = false;
    let mut rewrite = false;
    let mut free_block = false;
    while !flags.is_empty() {
        match flags {
            [flag, rest @ ..] if flag == "--allow-lossy-metadata" && !allow_loss => {
                allow_loss = true;
                flags = rest;
            }
            [flag, path, rest @ ..] if flag == "--ntfs-user-map" && ntfs_map.is_none() => {
                ntfs_map = Some(Path::new(path));
                flags = rest;
            }
            [flag, rest @ ..] if flag == "--unsafe" && !allow_shrink => {
                allow_shrink = true;
                flags = rest;
            }
            [flag, rest @ ..] if flag == "--allow-data-rewrite" && !rewrite => {
                rewrite = true;
                flags = rest;
            }
            [flag, rest @ ..] if flag == "--free-block" && !free_block => {
                free_block = true;
                flags = rest;
            }
            _ => return Err(usage()),
        }
    }
    Ok((allow_loss, ntfs_map, allow_shrink, rewrite, free_block))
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
        [action, path, source, destination, flags @ ..] if action == "preflight" => {
            let (allow_loss, mapping, allow_shrink, rewrite, free_block) = options(flags)?;
            let source = filesystem(source)?;
            let destination = filesystem(destination)?;
            refuse_retired_mode(allow_shrink, source, destination)?;
            if free_block {
                if mapping.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "--free-block does not support --ntfs-user-map yet",
                    ));
                }
                if rewrite {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "--free-block does not support --allow-data-rewrite yet",
                    ));
                }
                let layout = partition_preflight::check_free_block(
                    Path::new(path),
                    source,
                    destination,
                    None,
                )?;
                print_preflight(layout);
                return Ok(());
            }
            if let Some(path) = mapping {
                partition_conversion::check_ntfs_mapping(source, destination, allow_loss, path)?;
            }
            let layout = ext4_to_ntfs::engine::mixed::with_rewriting(rewrite, || partition_preflight::inspect_with_consent(
                Path::new(path),
                source,
                destination,
                None,
                allow_loss,
            ))?;
            print_preflight(layout);
        }
        [action, path, source, destination, commit, flags @ ..]
            if action == "convert" && commit == "--commit" =>
        {
            let (allow_loss, mapping, allow_shrink, rewrite, free_block) = options(flags)?;
            let source = filesystem(source)?;
            let destination = filesystem(destination)?;
            refuse_retired_mode(allow_shrink, source, destination)?;
            if free_block {
                if mapping.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "--free-block does not support --ntfs-user-map yet",
                    ));
                }
                ext4_to_ntfs::engine::mixed::with_rewriting(rewrite, || {
                    partition_conversion::convert_free_block(
                        Path::new(path),
                        source,
                        destination,
                        allow_loss,
                    )
                })?;
            } else {
                ext4_to_ntfs::engine::mixed::with_rewriting(rewrite, || {
                    partition_conversion::convert_with_ntfs_mapping(
                        Path::new(path),
                        source,
                        destination,
                        allow_loss,
                        None,
                        mapping,
                    )
                })?;
            }
            println!(
                "Converted {} from {source} to {destination}.",
                Path::new(path).display()
            );
        }
        _ => return Err(usage()),
    }
    Ok(())
}

fn refuse_retired_mode(
    unsafe_mode: bool,
    source: Filesystem,
    destination: Filesystem,
) -> io::Result<()> {
    if !unsafe_mode {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("--unsafe {source} to {destination} was removed because it could not keep file data at its original disk locations"),
    ))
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
