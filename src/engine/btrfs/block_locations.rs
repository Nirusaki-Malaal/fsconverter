//! Verify the Btrfs logical data addresses still refer to the source blocks.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::ops::Range;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

use crate::image::bitmap::BitSet;
use crate::image::file_blocks::{DataRun, FileBlocks, SourceBlocks};
use crate::image::io::capture;

struct Chunk {
    logical: Range<u64>,
    physical: u64,
}

fn malformed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "could not verify Btrfs data block locations",
    )
}

pub(super) fn verify(source: &Path, target: &Path, device: &Path) -> io::Result<()> {
    verify_against(source, target, device, |path, _| extents(path))
}

pub(super) fn verify_bound_tree(
    source: &Path,
    target: &Path,
    device: &Path,
    blocks: &SourceBlocks,
) -> io::Result<()> {
    verify_against(source, target, device, |_, inode| {
        let file = blocks.files.get(&inode).ok_or_else(malformed)?;
        let mut runs = Vec::new();
        for run in &file.runs {
            if let Some(disk) = run.disk_cluster {
                append_extent(&mut runs, run.logical_cluster, disk, run.clusters);
            }
        }
        Ok(runs)
    })
}

fn verify_against(
    source: &Path,
    target: &Path,
    device: &Path,
    expected: impl Fn(&Path, u64) -> io::Result<Vec<(u64, u64, u64)>>,
) -> io::Result<()> {
    let chunks = single_stripe_chunks(device)?;
    let mut directories = vec![source.to_path_buf()];
    let mut seen = std::collections::HashSet::new();
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let metadata = path.symlink_metadata()?;
            if metadata.is_dir() {
                directories.push(path);
            } else if metadata.is_file() && seen.insert(metadata.ino()) {
                let relative = path.strip_prefix(source).map_err(io::Error::other)?;
                let old = expected(&path, metadata.ino())?;
                let new = physical_extents(extents(&target.join(relative))?, &chunks)?;
                if old != new {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("Btrfs changed the file block locations for {relative:?}"),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn single_stripe_chunks(device: &Path) -> io::Result<Vec<Chunk>> {
    let dump = capture(
        Command::new("btrfs")
            .args(["inspect-internal", "dump-tree", "--noscan", "-t", "chunk"])
            .arg(device),
    )?;
    let report = std::str::from_utf8(&dump.stdout).map_err(io::Error::other)?;
    let mut chunks = Vec::new();
    for item in report.split("\n\titem ").skip(1) {
        let Some((_, key)) = item
            .lines()
            .next()
            .and_then(|line| line.split_once(" CHUNK_ITEM "))
        else {
            continue;
        };
        let start = key
            .split(')')
            .next()
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(malformed)?;
        let length = item
            .lines()
            .find_map(|line| line.trim_start().strip_prefix("length "))
            .and_then(|line| line.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(malformed)?;
        let stripes: Vec<_> = item
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix("stripe "))
            .collect();
        if let [stripe] = stripes.as_slice() {
            if let Some(offset) = stripe
                .strip_prefix("0 devid 1 offset ")
                .and_then(|v| v.parse::<u64>().ok())
            {
                let end = start.checked_add(length).ok_or_else(malformed)?;
                let physical_end = offset.checked_add(length).ok_or_else(malformed)?;
                if length != 0
                    && [start, end, offset, physical_end]
                        .iter()
                        .all(|n| n % 4096 == 0)
                {
                    chunks.push(Chunk {
                        logical: start / 4096..end / 4096,
                        physical: offset / 4096,
                    });
                }
            }
        }
    }
    chunks.sort_unstable_by_key(|chunk| chunk.logical.start);
    if chunks.is_empty()
        || chunks
            .windows(2)
            .any(|pair| pair[0].logical.end > pair[1].logical.start)
    {
        return Err(malformed());
    }
    Ok(chunks)
}

fn physical_extents(
    ranges: Vec<(u64, u64, u64)>,
    chunks: &[Chunk],
) -> io::Result<Vec<(u64, u64, u64)>> {
    let mut output = Vec::new();
    for (mut file_block, mut logical, mut len) in ranges {
        while len != 0 {
            let index = chunks.partition_point(|chunk| chunk.logical.end <= logical);
            let chunk = chunks
                .get(index)
                .filter(|chunk| chunk.logical.contains(&logical))
                .ok_or_else(malformed)?;
            let physical = chunk.physical + (logical - chunk.logical.start);
            let count = len.min(chunk.logical.end - logical);
            append_extent(&mut output, file_block, physical, count);
            logical += count;
            file_block += count;
            len -= count;
        }
    }
    Ok(output)
}

pub(super) fn read_tree_blocks(
    source: &Path,
    device: &Path,
    bytes: u64,
) -> io::Result<SourceBlocks> {
    let chunks = single_stripe_chunks(device)?;
    let mut payload = BitSet::new(bytes / 4096);
    let mut files = HashMap::new();
    let mut directories = vec![source.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            let metadata = path.symlink_metadata()?;
            if metadata.is_dir() {
                directories.push(path);
            } else if metadata.is_file() && !files.contains_key(&metadata.ino()) {
                let end = metadata.len().div_ceil(4096);
                let mut logical = 0;
                let mut runs = Vec::new();
                for (start, block, len) in physical_extents(extents(&path)?, &chunks)? {
                    if start < logical || start + len > end || block + len > payload.len() {
                        return Err(malformed());
                    }
                    if start > logical {
                        runs.push(DataRun {
                            logical_cluster: logical,
                            disk_cluster: None,
                            clusters: start - logical,
                        });
                    }
                    for cluster in block..block + len {
                        if payload.get(cluster) {
                            return Err(io::Error::new(io::ErrorKind::Unsupported,
                                "Btrfs file blocks are shared by multiple extents and cannot be bound to ext4"));
                        }
                        payload.set(cluster);
                    }
                    runs.push(DataRun {
                        logical_cluster: start,
                        disk_cluster: Some(block),
                        clusters: len,
                    });
                    logical = start + len;
                }
                if logical < end {
                    runs.push(DataRun {
                        logical_cluster: logical,
                        disk_cluster: None,
                        clusters: end - logical,
                    });
                }
                files.insert(
                    metadata.ino(),
                    FileBlocks {
                        bytes: metadata.len(),
                        runs,
                    },
                );
            }
        }
    }
    Ok(SourceBlocks { payload, files })
}

fn extents(path: &Path) -> io::Result<Vec<(u64, u64, u64)>> {
    let output = capture(
        Command::new("filefrag")
            .args(["-b4096", "-v", "--"])
            .arg(path),
    )?;
    let report = std::str::from_utf8(&output.stdout).map_err(io::Error::other)?;
    let mut ranges: Vec<(u64, u64, u64)> = Vec::new();
    for line in report.lines() {
        let mut fields = line.split(':');
        if !fields
            .next()
            .is_some_and(|field| field.trim().parse::<usize>().is_ok())
        {
            continue;
        }
        let mut number = || {
            fields
                .next()
                .and_then(|field| field.split("..").next())
                .and_then(|field| field.trim().parse::<u64>().ok())
                .ok_or_else(malformed)
        };
        let (logical, physical, len) = (number()?, number()?, number()?);
        logical.checked_add(len).ok_or_else(malformed)?;
        physical
            .checked_add(len)
            .and_then(|end| end.checked_mul(4096))
            .ok_or_else(malformed)?;
        if len == 0
            || line.contains("inline")
            || line.contains("unknown_loc")
            || line.contains("encoded")
            || line.contains("unwritten")
        {
            return Err(malformed());
        }
        append_extent(&mut ranges, logical, physical, len);
    }
    if !report.contains(" extent found") && !report.contains(" extents found") {
        return Err(malformed());
    }
    Ok(ranges)
}

fn append_extent(ranges: &mut Vec<(u64, u64, u64)>, logical: u64, physical: u64, len: u64) {
    if let Some(last) = ranges
        .last_mut()
        .filter(|last| last.0 + last.2 == logical && last.1 + last.2 == physical)
    {
        last.2 += len;
    } else {
        ranges.push((logical, physical, len));
    }
}


pub(super) fn verify_streams(root: &Path, device: &Path, streams: &crate::adapters::ntfs::streams::Plan) -> io::Result<()> {
    if streams.streams.is_empty() { return Ok(()); }
    let chunks = single_stripe_chunks(device)?;
    for stream in &streams.streams {
        let mut expected = Vec::new();
        for run in &stream.blocks.runs {
            if let Some(disk) = run.disk_cluster { append_extent(&mut expected, run.logical_cluster, disk, run.clusters); }
        }
        let actual = physical_extents(extents(&root.join(&stream.relative))?, &chunks)?;
        if actual != expected { return Err(malformed()); }
    }
    Ok(())
}
