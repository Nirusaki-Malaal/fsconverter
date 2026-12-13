//! Checked extraction of DATA attribute runlists from ntfsinfo's verbose report.
//! Reports with ambiguous names, incomplete extent chains or encoded data fail
//! before metadata is published. Payload is never read through this report.
use crate::image::file_blocks::{DataRun, FileBlocks};
use crate::image::io::capture;
use crate::metadata::streams::invalid;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) fn read(
    device: &Path,
    inode: u64,
    volume: u64,
) -> io::Result<HashMap<String, FileBlocks>> {
    let output = capture(
        Command::new("ntfsinfo")
            .args(["-v", "-i", &inode.to_string()])
            .arg(device),
    )?;
    parse(
        std::str::from_utf8(&output.stdout).map_err(|_| invalid())?,
        volume,
    )
}
/// Short-lived metadata reports shared by the unnamed-file and stream scans.
/// Drop this reader before writing to the source snapshot. Keeping raw reports
/// lets each caller independently validate runlists against its exact bounds.
pub(crate) struct Reports {
    device: PathBuf,
    reports: HashMap<u64, String>,
}
impl Reports {
    pub(crate) fn new(device: &Path) -> Self {
        Self {
            device: device.to_owned(),
            reports: HashMap::new(),
        }
    }
    pub(crate) fn read(
        &mut self,
        device: &Path,
        inode: u64,
        volume: u64,
    ) -> io::Result<HashMap<String, FileBlocks>> {
        if device != self.device {
            return Err(invalid());
        }
        if !self.reports.contains_key(&inode) {
            let output = capture(
                Command::new("ntfsinfo")
                    .args(["-v", "-i", &inode.to_string()])
                    .arg(device),
            )?;
            self.reports.insert(
                inode,
                String::from_utf8(output.stdout).map_err(|_| invalid())?,
            );
        }
        parse(&self.reports[&inode], volume)
    }
}
fn field<'a>(attr: &'a str, key: &str) -> Option<&'a str> {
    attr.lines()
        .find_map(|line| line.trim_start().strip_prefix(key))
        .map(str::trim)
}
fn decimal(attr: &str, key: &str) -> io::Result<u64> {
    field(attr, key)
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.parse().ok())
        .ok_or_else(invalid)
}
fn hex(value: &str) -> io::Result<u64> {
    u64::from_str_radix(value.strip_prefix("0x").ok_or_else(invalid)?, 16).map_err(|_| invalid())
}
fn parse(report: &str, volume: u64) -> io::Result<HashMap<String, FileBlocks>> {
    let mut groups = HashMap::<String, Vec<&str>>::new();
    for attr in report
        .split("\nDumping attribute ")
        .skip(1)
        .filter(|s| s.starts_with("$DATA (0x80)"))
    {
        let name = match field(attr, "Attribute name:") {
            Some(text) => text
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
                .ok_or_else(invalid)?,
            None => "",
        };
        if decimal(attr, "Name length:")? != name.encode_utf16().count() as u64
            || name.chars().any(char::is_control)
        {
            return Err(invalid());
        }
        groups.entry(name.to_owned()).or_default().push(attr);
    }
    let mut result = HashMap::new();
    for (name, mut attrs) in groups {
        let resident = field(attrs[0], "Resident:") == Some("Yes");
        for attr in &attrs {
            if !matches!(field(attr, "Attribute flags:"), Some("0x0000" | "0x8000")) {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "compressed or encrypted NTFS streams need a separate translation handler",
                ));
            }
            if (field(attr, "Resident:") == Some("Yes")) != resident {
                return Err(invalid());
            }
        }
        if resident {
            if attrs.len() != 1 || field(attrs[0], "Attribute flags:") != Some("0x0000") {
                return Err(invalid());
            }
            let bytes = decimal(attrs[0], "Data size:")?;
            if bytes > 4096 {
                return Err(invalid());
            }
            result.insert(
                name,
                FileBlocks {
                    bytes,
                    runs: vec![],
                },
            );
            continue;
        }
        attrs.sort_by_key(|attr| decimal(attr, "Lowest VCN").unwrap_or(u64::MAX));
        let bytes = decimal(attrs[0], "Data size:")?;
        if decimal(attrs[0], "Initialized size:")? != bytes {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "uninitialized NTFS stream bytes need layout translation",
            ));
        }
        let needed = bytes.div_ceil(4096);
        let sparse = field(attrs[0], "Attribute flags:") == Some("0x8000");
        let mut logical = 0;
        let mut runs = Vec::new();
        for attr in attrs {
            // Split attributes are chained by VCN. Each record's runlist may
            // repeat the already-covered prefix and a tail that belongs to a
            // later record, so only the record's own range is authoritative.
            let base = decimal(attr, "Lowest VCN")?;
            let top = decimal(attr, "Highest VCN:")?
                .checked_add(1)
                .ok_or_else(invalid)?;
            if field(attr, "Resident:") != Some("No") || base != logical {
                return Err(invalid());
            }
            let body = attr.split_once("Runlist:").ok_or_else(invalid)?.1;
            for line in body.lines().skip(1) {
                let columns: Vec<_> = line.split_whitespace().collect();
                if columns.len() != 3 {
                    break;
                }
                let start = hex(columns[0])?;
                let len = hex(columns[2])?;
                let end = start.checked_add(len).ok_or_else(invalid)?;
                if end <= base || start >= top {
                    continue;
                }
                if start < base || end > top {
                    return Err(invalid());
                }
                let disk = if matches!(columns[1], "-1" | "0xffffffffffffffff" | "<HOLE>")
                    || (sparse && columns[1] == "<RL_NOT_MAPPED>")
                {
                    None
                } else {
                    Some(hex(columns[1])?)
                };
                let next = logical
                    .checked_add(len)
                    .filter(|&v| v <= needed)
                    .ok_or_else(invalid)?;
                if len == 0
                    || start != logical
                    || disk.is_some_and(|d| d.checked_add(len).is_none_or(|end| end > volume))
                {
                    return Err(invalid());
                }
                runs.push(DataRun {
                    logical_cluster: start,
                    disk_cluster: disk,
                    clusters: len,
                });
                logical = next;
            }
        }
        if logical != needed {
            return Err(invalid());
        }
        result.insert(name, FileBlocks { bytes, runs });
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::parse;

    const SPLIT: &[&str] = &[
        "$DATA (0x80) from mft record 88667
\tResident: \t\t No
\tName length:\t\t 0 (0x0)
\tAttribute flags:\t 0x0000
\tLowest VCN\t\t 0 (0x0)
\tHighest VCN:\t\t 221183 (0x35fff)
\tData size:\t\t 1845954560 (0x6e070800)
\tInitialized size:\t 1845954560 (0x6e070800)
\tRunlist:\tVCN\t\tLCN\t\tLength
\t\t\t0x0\t\t0x38f5f3e\t\t0x6800
\t\t\t0x6800\t\t0x3889800\t\t0x4400
\t\t\t0xac00\t\t0x10d171\t\t0x600
\t\t\t0xb200\t\t0x388e200\t\t0x8000
\t\t\t0x13200\t\t0x6b7a223\t\t0x22e00
\t\t\t0x36000\t\t<RL_NOT_MAPPED>\t0x38071",
        "$DATA (0x80) from mft record 88668
\tResident: \t\t No
\tName length:\t\t 0 (0x0)
\tAttribute flags:\t 0x0000
\tLowest VCN\t\t 221184 (0x36000)
\tHighest VCN:\t\t 364799 (0x590ff)
\tRunlist:\tVCN\t\tLCN\t\tLength
\t\t\t0x0\t\t<RL_NOT_MAPPED>\t0x36000
\t\t\t0x36000\t\t0x6b9d023\t\t0x23100",
        "$DATA (0x80) from mft record 88669
\tResident: \t\t No
\tName length:\t\t 0 (0x0)
\tAttribute flags:\t 0x0000
\tLowest VCN\t\t 364800 (0x59100)
\tHighest VCN:\t\t 450672 (0x6e070)
\tRunlist:\tVCN\t\tLCN\t\tLength
\t\t\t0x0\t\t<RL_NOT_MAPPED>\t0x59100
\t\t\t0x59100\t\t0x6bc0123\t\t0x14f71",
    ];

    #[test]
    fn split_data_attributes_ignore_covered_prefixes_and_tails() {
        let report = format!(
            "Dumping attribute \nDumping attribute {}",
            SPLIT.join("\nDumping attribute ")
        );
        let parsed = parse(&report, 200_000_000).unwrap();
        let blocks = &parsed[""];
        assert_eq!(blocks.bytes, 1_845_954_560);
        assert_eq!(
            blocks.runs.iter().map(|run| run.clusters).sum::<u64>(),
            450_673
        );
        assert!(blocks.runs.iter().all(|run| run.disk_cluster.is_some()));
        assert_eq!(blocks.runs.first().unwrap().disk_cluster, Some(0x38f5f3e));
        assert_eq!(blocks.runs.last().unwrap().disk_cluster, Some(0x6bc0123));
    }
}
