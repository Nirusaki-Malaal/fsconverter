use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::ExitCode;

use ext4_to_ntfs::image::partition_journal::{inspect_partition, Recovery};

const USAGE: &str = "Usage: partition-converter status GPT_PARTITION";

fn run() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let action = args.next();
    if matches!(
        action.as_deref().and_then(OsStr::to_str),
        Some("-h" | "--help")
    ) {
        println!("{USAGE}");
        return Ok(());
    }
    if let (Some("status"), Some(path), None) = (
        action.as_deref().and_then(OsStr::to_str),
        args.next(),
        args.next(),
    ) {
        match inspect_partition(Path::new(&path))? {
            Recovery::Empty => println!("No conversion journal found in the reserved partition tail."),
            Recovery::Staging(tx) => println!("Interrupted staging from {} to {}. The merge was not started.", tx.source, tx.destination),
            Recovery::ResumeMerge(tx) => println!("Interrupted publication from {} to {}. The merge must resume before the partition is used.", tx.source, tx.destination),
            Recovery::Complete(tx) => println!("Recorded conversion from {} to {} is complete.", tx.source, tx.destination),
        }
        return Ok(());
    }
    Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE))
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
