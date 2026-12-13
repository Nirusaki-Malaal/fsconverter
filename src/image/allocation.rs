//! Destination-independent physical allocation maps for on-partition recovery.
use super::{bitmap::BitSet, io::capture};
use crate::adapters::Filesystem;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

pub(super) fn free_blocks(device: &Path, filesystem: Filesystem, bytes: u64) -> io::Result<BitSet> {
    let map = match filesystem {
        Filesystem::Ext4 => {
            crate::adapters::ext4::open(&File::open(device)?, bytes)?
                .scan()?
                .ext4_free_map
        }
        Filesystem::Ntfs => crate::adapters::ntfs::block_locations::read_free_clusters(device)?,
        Filesystem::Btrfs => btrfs_free(device, bytes)?,
    };
    if map.len() != bytes / 4096 {
        return Err(invalid("filesystem allocation map has an unexpected size"));
    }
    println!(
        "{filesystem} allocation scan: {} free blocks ({} bytes).",
        map.count_ones(),
        map.count_ones() * 4096
    );
    Ok(map)
}
struct Chunk {
    logical: u64,
    length: u64,
    physical: Vec<u64>,
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn number(text: &str) -> io::Result<u64> {
    text.parse()
        .map_err(|_| invalid("invalid Btrfs allocation field"))
}
fn chunks(report: &str, bytes: u64) -> io::Result<Vec<Chunk>> {
    let mut chunks = Vec::new();
    for item in report.split("\n\titem ").skip(1) {
        let Some((_, key)) = item
            .lines()
            .next()
            .and_then(|line| line.split_once(" CHUNK_ITEM "))
        else {
            continue;
        };
        let logical = number(
            key.split(')')
                .next()
                .ok_or_else(|| invalid("missing chunk key"))?,
        )?;
        let length_line = item
            .lines()
            .find_map(|line| line.trim_start().strip_prefix("length "))
            .ok_or_else(|| invalid("missing chunk length"))?;
        let length = number(length_line.split_whitespace().next().unwrap_or(""))?;
        let profile = length_line
            .split_once(" type ")
            .ok_or_else(|| invalid("missing chunk profile"))?
            .1
            .trim();
        if !profile.ends_with("|single") && !profile.ends_with("|DUP") {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "recovery allocation supports only single-device SINGLE and DUP Btrfs chunks",
            ));
        }
        let mut physical = Vec::new();
        for line in item
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix("stripe "))
        {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() != 5
                || fields[1] != "devid"
                || fields[2] != "1"
                || fields[3] != "offset"
            {
                return Err(invalid("invalid Btrfs stripe"));
            }
            let start = number(fields[4])?;
            if start % 4096 != 0 || start.checked_add(length).is_none_or(|end| end > bytes) {
                return Err(invalid("Btrfs stripe extends outside the device"));
            }
            physical.push(start);
        }
        if length == 0
            || length % 4096 != 0
            || logical % 4096 != 0
            || logical.checked_add(length).is_none()
            || physical.len() != if profile.ends_with("|DUP") { 2 } else { 1 }
        {
            return Err(invalid("invalid Btrfs chunk geometry"));
        }
        chunks.push(Chunk {
            logical,
            length,
            physical,
        });
    }
    chunks.sort_by_key(|chunk| chunk.logical);
    if chunks.is_empty()
        || chunks
            .windows(2)
            .any(|pair| pair[0].logical + pair[0].length > pair[1].logical)
    {
        return Err(invalid("Btrfs chunk map is empty or overlaps"));
    }
    Ok(chunks)
}
fn mark(map: &mut BitSet, chunks: &[Chunk], mut logical: u64, mut length: u64) -> io::Result<()> {
    if logical % 4096 != 0 || length == 0 || length % 4096 != 0 {
        return Err(invalid("unaligned Btrfs extent"));
    }
    while length != 0 {
        let index = chunks.partition_point(|chunk| chunk.logical + chunk.length <= logical);
        let chunk = chunks
            .get(index)
            .filter(|chunk| logical >= chunk.logical)
            .ok_or_else(|| invalid("Btrfs extent has no backing chunk"))?;
        let offset = logical - chunk.logical;
        let count = length.min(chunk.length - offset);
        for &physical in &chunk.physical {
            map.clear_range((physical + offset) / 4096, count / 4096);
        }
        logical = logical
            .checked_add(count)
            .ok_or_else(|| invalid("Btrfs extent overflow"))?;
        length -= count;
    }
    Ok(())
}
fn btrfs_free(device: &Path, bytes: u64) -> io::Result<BitSet> {
    let superblock = capture(
        Command::new("btrfs")
            .args(["inspect-internal", "dump-super"])
            .arg(device),
    )?;
    let report = std::str::from_utf8(&superblock.stdout).map_err(io::Error::other)?;
    let field = |name: &str| {
        report
            .lines()
            .find_map(|line| {
                let mut words = line.split_whitespace();
                (words.next() == Some(name)).then(|| words.next()).flatten()
            })
            .ok_or_else(|| invalid("missing Btrfs superblock field"))
    };
    if field("num_devices")? != "1"
        || field("log_root")? != "0"
        || report.contains("EXTENT_TREE_V2")
    {
        return Err(invalid(
            "Btrfs allocation scan requires one device and a clean supported extent tree",
        ));
    }
    let nodesize = number(field("nodesize")?)?;
    if nodesize == 0 || nodesize % 4096 != 0 {
        return Err(invalid("invalid Btrfs nodesize"));
    }
    let chunk_report = capture(
        Command::new("btrfs")
            .args(["inspect-internal", "dump-tree", "--noscan", "-t", "chunk"])
            .arg(device),
    )?;
    let chunks = chunks(
        std::str::from_utf8(&chunk_report.stdout).map_err(io::Error::other)?,
        bytes,
    )?;
    let mut free = BitSet::new(bytes / 4096);
    free.set_range(0, bytes / 4096);
    // Keep boot and superblock reservations unavailable to the redo store.
    for (start, length) in [(0, 1 << 20), (64 << 20, 64 << 10), (256u64 << 30, 64 << 10)] {
        if start < bytes {
            free.clear_range(start / 4096, length.min(bytes - start).div_ceil(4096));
        }
    }
    let mut child = Command::new("btrfs")
        .args(["inspect-internal", "dump-tree", "--noscan", "-t", "extent"])
        .arg(device)
        .env("LC_ALL", "C")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let output = child
        .stdout
        .take()
        .ok_or_else(|| invalid("missing extent report"))?;
    let mut count = 0u64;
    let checked = (|| -> io::Result<()> {
        for line in BufReader::new(output).lines() {
            let line = line?;
            let Some((_, key)) = line.split_once(" key (") else {
                continue;
            };
            let fields: Vec<_> = key
                .split(')')
                .next()
                .unwrap_or("")
                .split_whitespace()
                .collect();
            if fields.len() != 3 {
                return Err(invalid("invalid extent key"));
            }
            let length = match fields[1] {
                "EXTENT_ITEM" => number(fields[2])?,
                "METADATA_ITEM" => nodesize,
                _ => continue,
            };
            mark(&mut free, &chunks, number(fields[0])?, length)?;
            count += 1;
        }
        Ok(())
    })();
    if checked.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    checked?;
    if !status.success() || count == 0 {
        return Err(invalid("Btrfs extent allocation report is incomplete"));
    }
    Ok(free)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn marks_both_dup_copies_and_checks_chunk_boundaries() {
        let mut map = BitSet::new(32);
        map.set_range(0, 32);
        let chunks = [
            Chunk {
                logical: 4096,
                length: 8192,
                physical: vec![16384, 32768],
            },
            Chunk {
                logical: 12288,
                length: 4096,
                physical: vec![49152],
            },
        ];
        mark(&mut map, &chunks, 8192, 8192).unwrap();
        assert!(!map.get(5));
        assert!(!map.get(9));
        assert!(!map.get(12));
        assert!(map.get(4));
        assert!(mark(&mut map, &chunks, 0, 4096).is_err());
        assert!(mark(&mut map, &chunks, 4096, 1).is_err());
    }
}
