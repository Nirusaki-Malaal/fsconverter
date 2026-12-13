//! Read the original clusters of an NTFS file through the offline tools.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::image::bitmap::BitSet;
use crate::image::checks::{ntfs_volume_bytes, NTFS_SECTOR};
use crate::image::io::capture;

pub use crate::image::file_blocks::{DataRun, FileBlocks, SourceBlocks};

/// Read NTFS's allocated-cluster bitmap. Only complete data clusters may be
/// selected as free; the alternate boot sector and its block are excluded.
pub fn read_free_clusters(device: &Path) -> io::Result<BitSet> {
    let mut boot = [0; NTFS_SECTOR as usize];
    File::open(device)?.read_exact_at(&mut boot, 0)?;
    let bytes = ntfs_volume_bytes(&boot)?;
    if boot[13] != 8 {
        return Err(unsupported(
            "NTFS block reuse currently requires 4 KiB clusters",
        ));
    }
    let clusters = (bytes - NTFS_SECTOR) / 4096;
    let output = capture(Command::new("ntfscat").args(["-i", "6"]).arg(device))?;
    let bitmap = output.stdout;
    if bitmap.len() as u64 != clusters.div_ceil(64) * 8 {
        return Err(invalid());
    }
    let mut free = BitSet::new(bytes.div_ceil(4096));
    for cluster in 0..clusters {
        if bitmap[(cluster / 8) as usize] & (1 << (cluster % 8)) == 0 {
            free.set(cluster);
        }
    }
    if free.get(0) {
        return Err(invalid());
    }
    Ok(free)
}

/// Walk an already checked read-only NTFS mount and identify its source data.
/// The caller must keep the device offline and retain the mount throughout.
pub fn read_tree_blocks(device: &Path, root: &Path) -> io::Result<SourceBlocks> {
    read_tree_blocks_inner(device, root, false)
}

// Mixed scanning leaves resident values as nonempty files without runs. The
// engine must materialize these values before handing the map to an extent
// writer. The public strict scanner never returns unresolved bindings.
pub(crate) fn read_tree_blocks_inner(
    device: &Path,
    root: &Path,
    rewrite_resident: bool,
) -> io::Result<SourceBlocks> {
    let mut reports = super::data_attributes::Reports::new(device);
    read_tree_blocks_cached(device, root, rewrite_resident, &mut reports)
}

pub(crate) fn read_tree_blocks_cached(
    device: &Path,
    root: &Path,
    rewrite_resident: bool,
    reports: &mut super::data_attributes::Reports,
) -> io::Result<SourceBlocks> {
    let mut boot = [0; NTFS_SECTOR as usize];
    File::open(device)?.read_exact_at(&mut boot, 0)?;
    let bytes = ntfs_volume_bytes(&boot)?;
    if boot[13] != 8 {
        return Err(unsupported(
            "NTFS block reuse currently requires 4 KiB clusters",
        ));
    }
    let volume_clusters = (bytes - NTFS_SECTOR) / 4096;
    let mut payload = BitSet::new(bytes.div_ceil(4096));
    let mut files = HashMap::new();
    let mut directories = vec![PathBuf::from(root)];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            let metadata = path.symlink_metadata()?;
            if metadata.is_dir() {
                directories.push(path);
                continue;
            }
            if !metadata.is_file() {
                return Err(unsupported(
                    "the NTFS tree contains a non-regular data entry",
                ));
            }
            let inode = metadata.ino();
            if files.contains_key(&inode) {
                continue;
            }
            let blocks = if rewrite_resident {
                reports
                    .read(device, inode, volume_clusters)?
                    .remove("")
                    .ok_or_else(invalid)
            } else {
                read_file_blocks_inner(device, inode, volume_clusters, false)
            }
            .map_err(|err| io::Error::new(err.kind(), format!("{path:?}: {err}")))?;
            if blocks.bytes != metadata.len() {
                return Err(invalid());
            }
            for run in &blocks.runs {
                if let Some(start) = run.disk_cluster {
                    for cluster in start..start + run.clusters {
                        if payload.get(cluster) {
                            return Err(invalid());
                        }
                        payload.set(cluster);
                    }
                }
            }
            files.insert(inode, blocks);
        }
    }
    Ok(SourceBlocks { payload, files })
}

/// Inspect the unnamed stream of a file on a clean, offline 4 KiB-cluster volume.
/// Unsupported representations are refused instead of materializing data.
pub fn read_file_blocks(device: &Path, inode: u64, volume_clusters: u64) -> io::Result<FileBlocks> {
    read_file_blocks_inner(device, inode, volume_clusters, false)
}

fn read_file_blocks_inner(
    device: &Path,
    inode: u64,
    volume_clusters: u64,
    rewrite_resident: bool,
) -> io::Result<FileBlocks> {
    if rewrite_resident {
        return super::data_attributes::read(device, inode, volume_clusters)?
            .remove("")
            .ok_or_else(invalid);
    }
    let inode = inode.to_string();
    let info = capture(Command::new("ntfsinfo").args(["-i", &inode]).arg(device))?;
    let report = std::str::from_utf8(&info.stdout).map_err(io::Error::other)?;
    let (bytes, sparse, resident) = stream_size(report, rewrite_resident)?;
    if bytes == 0 || resident {
        return Ok(FileBlocks {
            bytes,
            runs: Vec::new(),
        });
    }
    let data = capture(Command::new("ntfscluster").args(["-I", &inode]).arg(device))?;
    let report = String::from_utf8_lossy(&data.stdout);
    let runs = parse_runs(&report, bytes.div_ceil(4096), volume_clusters, sparse)?;
    Ok(FileBlocks { bytes, runs })
}

fn stream_size(report: &str, rewrite_resident: bool) -> io::Result<(u64, bool, bool)> {
    let mut attrs = report
        .split("\nDumping attribute ")
        .skip(1)
        .filter(|attr| attr.starts_with("$DATA (0x80)"));
    let attr = attrs.next().ok_or_else(invalid)?;
    if attrs.next().is_some()
        || attr
            .lines()
            .any(|line| line.trim_start().starts_with("Attribute name:"))
    {
        return Err(unsupported(
            "NTFS has additional data streams or split data attributes",
        ));
    }
    let field = |key: &str| {
        attr.lines().find_map(|line| {
            line.trim_start()
                .strip_prefix(key)?
                .split_whitespace()
                .next()
        })
    };
    let bytes = field("Data size:")
        .and_then(|text| text.parse::<u64>().ok())
        .ok_or_else(invalid)?;
    if bytes == 0 {
        return Ok((0, false, false));
    }
    let flags = match field("Attribute flags:") {
        Some("0x0000") => false,
        Some("0x8000") => true,
        _ => {
            return Err(unsupported(
                "encoded NTFS file data cannot be reused at the same offsets",
            ))
        }
    };
    if field("Resident:") == Some("Yes") && rewrite_resident && bytes <= 4096 && !flags {
        return Ok((bytes, false, true));
    }
    if field("Resident:") != Some("No") {
        return Err(unsupported(
            "NTFS resident file data would have to move out of the MFT",
        ));
    }
    if field("Initialized size:").and_then(|v| v.parse::<u64>().ok()) != Some(bytes) {
        return Err(unsupported(
            "NTFS has uninitialized bytes that require a different layout",
        ));
    }
    Ok((bytes, flags, false))
}

fn parse_runs(report: &str, needed: u64, volume: u64, sparse: bool) -> io::Result<Vec<DataRun>> {
    let mut groups = report.split("\n    0x80 - ").skip(1);
    let group = groups
        .next()
        .filter(|body| body.starts_with("non-resident\n"))
        .ok_or_else(invalid)?;
    if groups.next().is_some() {
        return Err(invalid());
    }
    let mut lines = group.lines().skip(1);
    if lines
        .next()
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        != Some(vec!["VCN", "LCN", "Length"])
    {
        return Err(invalid());
    }
    let mut runs = Vec::new();
    let mut next_logical = 0;
    let mut physical_ranges = Vec::new();
    for line in lines {
        if line.starts_with("    0x") {
            break;
        }
        let fields: Vec<_> = line.split_whitespace().collect();
        let [logical, physical, len] = fields.as_slice() else {
            return Err(invalid());
        };
        let logical = logical.parse::<u64>().map_err(|_| invalid())?;
        let len = len.parse::<u64>().map_err(|_| invalid())?;
        if logical != next_logical || len == 0 {
            return Err(invalid());
        }
        next_logical = logical
            .checked_add(len)
            .filter(|&end| end <= needed)
            .ok_or_else(invalid)?;
        let disk_cluster = if sparse && *physical == "-1" {
            None
        } else {
            let start = physical.parse::<u64>().map_err(|_| invalid())?;
            let end = start
                .checked_add(len)
                .filter(|&end| end <= volume)
                .ok_or_else(invalid)?;
            physical_ranges.push(start..end);
            Some(start)
        };
        runs.push(DataRun {
            logical_cluster: logical,
            disk_cluster,
            clusters: len,
        });
    }
    physical_ranges.sort_unstable_by_key(|range| range.start);
    if next_logical != needed
        || physical_ranges
            .windows(2)
            .any(|runs| runs[0].end > runs[1].start)
    {
        return Err(invalid());
    }
    Ok(runs)
}

fn unsupported(detail: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, detail)
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid or incomplete NTFS block-location output",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATA: &str = "Dump: /file\n    0x80 - non-resident\n   VCN LCN Length\n    0 8704 1\n    1 -1 2\n    3 9120 1\n";

    #[test]
    fn mixed_mode_only_relaxes_plain_resident_data() {
        let resident = "Header\nDumping attribute $DATA (0x80)\nResident: Yes\nAttribute flags: 0x0000\nData size: 12\n";
        assert!(stream_size(resident, false).is_err());
        assert_eq!(stream_size(resident, true).unwrap(), (12, false, true));
        assert!(stream_size(&resident.replace("0x0000", "0x0001"), true).is_err());
        assert!(stream_size(&resident.replace("Data size: 12", "Data size: 4097"), true).is_err());
        assert!(stream_size(
            &resident.replace("Data size:", "Attribute name: secret\nData size:"),
            true
        )
        .is_err());
        assert!(stream_size(
            &format!("{resident}\nDumping attribute $DATA (0x80)\n"),
            true
        )
        .is_err());
    }

    #[test]
    fn validates_physical_ranges_and_sparse_holes() {
        assert_eq!(
            parse_runs(DATA, 4, 16383, true).unwrap()[1].disk_cluster,
            None
        );
        assert!(parse_runs(DATA, 4, 16383, false).is_err());
        assert!(parse_runs(DATA, 4, 9120, true).is_err());
        assert!(parse_runs(&DATA.replace("9120", "8704"), 4, 16383, true).is_err());
        assert!(parse_runs(DATA, 5, 16383, true).is_err());
    }

    #[test]
    fn reads_actual_ntfs_file_locations_when_tools_are_installed() {
        if std::process::Command::new("mkntfs")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let volume = tmp.path().join("fixture");
        std::fs::File::create(&volume)
            .unwrap()
            .set_len(64 * 1024 * 1024)
            .unwrap();
        let payload = tmp.path().join("payload");
        let bytes = vec![0x53; 98_304];
        std::fs::write(&payload, &bytes).unwrap();
        capture(
            Command::new("mkntfs")
                .args(["-FQq", "-c", "4096"])
                .arg(&volume),
        )
        .unwrap();
        capture(
            Command::new("ntfscp")
                .arg(&volume)
                .arg(payload)
                .arg("/file"),
        )
        .unwrap();
        let info = capture(Command::new("ntfsinfo").args(["-F", "/file"]).arg(&volume)).unwrap();
        let inode = String::from_utf8_lossy(&info.stdout)
            .lines()
            .find_map(|line| {
                line.strip_prefix("Dumping Inode ")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .unwrap();
        let blocks = read_file_blocks(&volume, inode, 16_383).unwrap();
        assert_eq!(blocks.bytes, bytes.len() as u64);
        use std::os::unix::fs::FileExt;
        let file = std::fs::File::open(volume).unwrap();
        let mut observed = Vec::new();
        for run in blocks.runs {
            let mut data = vec![0; run.clusters as usize * 4096];
            file.read_exact_at(&mut data, run.disk_cluster.unwrap() * 4096)
                .unwrap();
            observed.extend(data);
        }
        assert_eq!(observed, bytes);
    }
}
