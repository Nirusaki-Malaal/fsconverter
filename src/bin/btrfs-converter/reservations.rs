use std::collections::HashSet;
use std::fs::{File, FileTimes, Metadata};
use std::io;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{self, Command};

use rustix::fs::{fallocate, ioctl_getflags, ioctl_setflags, FallocateFlags, IFlags};

use ext4_to_ntfs::image_io::capture;

#[derive(Debug)]
struct Extent {
    bytes: Range<u64>,
    unwritten: bool,
}

/// Read the logical rows in filefrag's byte-based FIEMAP report.
fn parse_extents(report: &str) -> io::Result<Vec<Extent>> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid filefrag extent report");
    let mut result: Vec<Extent> = Vec::new();
    for line in report.lines() {
        let Some((number, row)) = line.split_once(':') else {
            continue;
        };
        let Ok(number) = number.trim().parse::<usize>() else {
            continue;
        };
        let (logical, rest) = row.split_once(':').ok_or_else(invalid)?;
        let (start, last) = logical.split_once("..").ok_or_else(invalid)?;
        let start = start.trim().parse::<u64>().map_err(|_| invalid())?;
        let end = last
            .trim()
            .parse::<u64>()
            .ok()
            .and_then(|last| last.checked_add(1))
            .ok_or_else(invalid)?;
        let flags = rest.rsplit(':').next().ok_or_else(invalid)?;
        if number != result.len()
            || end <= start
            || result
                .last()
                .is_some_and(|previous| previous.bytes.end > start)
        {
            return Err(invalid());
        }
        if flags
            .split(',')
            .map(str::trim)
            .any(|flag| matches!(flag, "delalloc" | "unknown_loc"))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "file still has extents with unknown allocation",
            ));
        }
        result.push(Extent {
            bytes: start..end,
            unwritten: flags.split(',').any(|flag| flag.trim() == "unwritten"),
        });
    }
    Ok(result)
}

fn mapped_extents(file: &File) -> io::Result<Vec<Extent>> {
    // Use the open file's procfs path so filenames cannot add lines to the report.
    let pathname = format!("/proc/{}/fd/{}", process::id(), file.as_raw_fd());
    let result = capture(
        Command::new("filefrag")
            .args(["-b1", "-v", "-e"])
            .arg(&pathname),
    )?;
    let report = String::from_utf8_lossy(&result.stdout);
    let summary_prefix = format!("{pathname}: ");
    let complete = report
        .lines()
        .last()
        .and_then(|line| line.strip_prefix(&summary_prefix))
        .is_some_and(|summary| {
            summary.ends_with(" extent found") || summary.ends_with(" extents found")
        });
    if !complete || !result.stderr.is_empty() {
        return Err(io::Error::other(format!(
            "could not determine file extents: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    let extents = parse_extents(&report)?;
    if extents.is_empty() && !report.ends_with("0 extents found\n") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "filefrag reported extents without mappings",
        ));
    }
    Ok(extents)
}

fn allocation_covers(extents: &[Extent], range: &Range<u64>) -> bool {
    let mut covered = range.start;
    for extent in extents {
        if extent.bytes.end <= covered {
            continue;
        }
        if extent.bytes.start > covered {
            break;
        }
        covered = extent.bytes.end;
        if covered >= range.end {
            return true;
        }
    }
    false
}

fn restore(path: &Path, source_metadata: &Metadata, ranges: &[Range<u64>]) -> io::Result<()> {
    let staged = File::open(path)?;
    staged.sync_all()?;
    let existing = mapped_extents(&staged)?;
    let missing = ranges
        .iter()
        .filter(|range| !allocation_covers(&existing, range));
    let mut missing = missing.peekable();
    if missing.peek().is_none() {
        return Ok(());
    }

    // Native conversion can already have copied flags that block fallocate.
    let flags = ioctl_getflags(&staged)?;
    let write_protection = IFlags::IMMUTABLE | IFlags::APPEND;
    let restore_flags = flags.intersects(write_protection);
    if restore_flags {
        ioctl_setflags(&staged, flags - write_protection)?;
    }
    let file = File::options().write(true).open(path)?;
    let times = FileTimes::new()
        .set_accessed(source_metadata.accessed()?)
        .set_modified(source_metadata.modified()?);

    for range in missing {
        fallocate(
            &file,
            FallocateFlags::KEEP_SIZE,
            range.start,
            range.end - range.start,
        )
        .map_err(|err| {
            io::Error::other(format!(
                "could not preserve preallocation for {}: {err}",
                path.display()
            ))
        })?;
    }
    file.set_times(times)?;
    if restore_flags {
        ioctl_setflags(&staged, flags)?;
        if ioctl_getflags(&staged)? != flags {
            return Err(io::Error::other(format!(
                "could not restore inode flags on {}",
                path.display()
            )));
        }
    }
    file.sync_all()?;
    let actual = mapped_extents(&staged)?;
    if file.metadata()?.len() != source_metadata.len()
        || ranges
            .iter()
            .any(|range| !allocation_covers(&actual, range))
    {
        return Err(io::Error::other(format!(
            "staged file lacks its original preallocation: {}",
            path.display()
        )));
    }
    Ok(())
}

/// Copy unwritten reservations to a Linux filesystem, or require consent before an NTFS
/// conversion whose writer would represent them as holes.
pub fn transfer(source: &Path, destination: Option<&Path>) -> io::Result<()> {
    visit(source, |relative, stat, ranges| {
        let Some(root) = destination else {
            return Err(io::Error::new(io::ErrorKind::Unsupported, format!(
                "{} has preallocated ranges. Pass --allow-lossy-metadata to convert them to NTFS sparse ranges",
                relative.display()
            )));
        };
        restore(&root.join(relative), stat, ranges)
    })
}

pub fn check_alignment(source: &Path, block_size: u64) -> io::Result<()> {
    visit(source, |relative, _, ranges| {
        if ranges
            .iter()
            .any(|range| range.start % block_size != 0 || range.end % block_size != 0)
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "preallocated range on {relative:?} is not aligned to the {block_size}-byte Btrfs allocation unit"
                ),
            ));
        }
        Ok(())
    })
}

fn visit(
    source: &Path,
    mut visit_file: impl FnMut(&Path, &Metadata, &[Range<u64>]) -> io::Result<()>,
) -> io::Result<()> {
    let mut directories = vec![source.to_path_buf()];
    let mut seen = HashSet::new();

    while let Some(directory) = directories.pop() {
        for entry in directory.read_dir()? {
            let entry = entry?;
            let path = entry.path();
            let stat = path.symlink_metadata()?;
            if stat.is_dir() {
                directories.push(path);
                continue;
            }
            if !stat.is_file() || stat.blocks() == 0 || !seen.insert(stat.ino()) {
                continue;
            }

            let file = File::open(&path)?;
            let extents = mapped_extents(&file)
                .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", path.display())))?;
            let mut ranges: Vec<Range<u64>> = Vec::new();
            for extent in extents.into_iter().filter(|extent| extent.unwritten) {
                if let Some(previous) = ranges.last_mut() {
                    if previous.end == extent.bytes.start {
                        previous.end = extent.bytes.end;
                        continue;
                    }
                }
                ranges.push(extent.bytes);
            }
            if ranges.is_empty() {
                continue;
            }

            let relative = path.strip_prefix(source).map_err(io::Error::other)?;
            visit_file(relative, &stat, &ranges)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_byte_offsets_and_distinguishes_reserved_ranges_from_holes() {
        let report = "\
            0: 0.. 4095: 1000.. 5095: 4096: \n\
            1: 8192.. 12287: 5100.. 9195: 4096: 5096: unwritten,eof\n\
            2: 16384.. 20479: 9200..13295: 4096: 9196: last,unwritten,eof\n";
        let extents = parse_extents(report).unwrap();
        assert!(!extents[0].unwritten);
        assert!(extents[1].unwritten && extents[2].unwritten);
        assert!(allocation_covers(&extents, &(8192..12288)));
        assert!(!allocation_covers(&extents, &(4096..8192)));
        assert!(!allocation_covers(&extents, &(8192..20480)));
    }
}
