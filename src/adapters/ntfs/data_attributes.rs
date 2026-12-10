//! Checked extraction of DATA attribute runlists from ntfsinfo's verbose report.
//! Reports with ambiguous names, incomplete extent chains or encoded data fail
//! before metadata is published. Payload is never read through this report.
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::process::Command;
use crate::image::file_blocks::{DataRun, FileBlocks};
use crate::image::io::capture;
use crate::metadata::streams::invalid;

pub(crate) fn read(device: &Path, inode: u64, volume: u64) -> io::Result<HashMap<String, FileBlocks>> {
    let output = capture(Command::new("ntfsinfo").args(["-v", "-i", &inode.to_string()]).arg(device))?;
    parse(std::str::from_utf8(&output.stdout).map_err(|_| invalid())?, volume)
}
fn field<'a>(attr: &'a str, key: &str) -> Option<&'a str> {
    attr.lines().find_map(|line| line.trim_start().strip_prefix(key)).map(str::trim)
}
fn decimal(attr: &str, key: &str) -> io::Result<u64> {
    field(attr,key).and_then(|s| s.split_whitespace().next()).and_then(|s| s.parse().ok()).ok_or_else(invalid)
}
fn hex(value: &str) -> io::Result<u64> {
    u64::from_str_radix(value.strip_prefix("0x").ok_or_else(invalid)?,16).map_err(|_| invalid())
}
fn parse(report: &str, volume: u64) -> io::Result<HashMap<String, FileBlocks>> {
    let mut groups = HashMap::<String, Vec<&str>>::new();
    for attr in report.split("\nDumping attribute ").skip(1).filter(|s| s.starts_with("$DATA (0x80)")) {
        let name = match field(attr, "Attribute name:") {
            Some(text) => text.strip_prefix('\'').and_then(|s|s.strip_suffix('\'')).ok_or_else(invalid)?,
            None => "",
        };
        if decimal(attr, "Name length:")? != name.encode_utf16().count() as u64 || name.chars().any(char::is_control) {
            return Err(invalid());
        }
        groups.entry(name.to_owned()).or_default().push(attr);
    }
    let mut result = HashMap::new();
    for (name, mut attrs) in groups {
        let resident = field(attrs[0], "Resident:") == Some("Yes");
        for attr in &attrs {
            if !matches!(field(attr,"Attribute flags:"),Some("0x0000" | "0x8000")) {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "compressed or encrypted NTFS streams need a separate translation handler"));
            }
            if (field(attr,"Resident:") == Some("Yes")) != resident { return Err(invalid()); }
        }
        if resident {
            if attrs.len() != 1 || field(attrs[0],"Attribute flags:") != Some("0x0000") { return Err(invalid()); }
            let bytes = decimal(attrs[0],"Data size:")?;
            if bytes > 4096 { return Err(invalid()); }
            result.insert(name, FileBlocks {bytes,runs:vec![]});
            continue;
        }
        attrs.sort_by_key(|attr| decimal(attr,"Lowest VCN").unwrap_or(u64::MAX));
        let bytes = decimal(attrs[0],"Data size:")?;
        if decimal(attrs[0],"Initialized size:")? != bytes {
            return Err(io::Error::new(io::ErrorKind::Unsupported,"uninitialized NTFS stream bytes need layout translation"));
        }
        let needed = bytes.div_ceil(4096);
        let sparse = field(attrs[0],"Attribute flags:") == Some("0x8000");
        let mut logical = 0;
        let mut runs = Vec::new();
        for attr in attrs {
            if field(attr,"Resident:") != Some("No") || decimal(attr,"Lowest VCN")? != logical { return Err(invalid()); }
            let body = attr.split_once("Runlist:").ok_or_else(invalid)?.1;
            for line in body.lines().skip(1) {
                let columns: Vec<_> = line.split_whitespace().collect();
                if columns.len() != 3 { break; }
                let start = hex(columns[0])?;
                let disk = if sparse && matches!(columns[1],"-1" | "0xffffffffffffffff" | "<HOLE>") { None } else { Some(hex(columns[1])?) };
                let len = hex(columns[2])?;
                let end = logical.checked_add(len).filter(|&v|v<=needed).ok_or_else(invalid)?;
                if len == 0 || start != logical || disk.is_some_and(|d|d.checked_add(len).is_none_or(|end|end>volume)) { return Err(invalid()); }
                runs.push(DataRun {logical_cluster:start,disk_cluster:disk,clusters:len});
                logical = end;
            }
        }
        if logical != needed { return Err(invalid()); }
        result.insert(name,FileBlocks {bytes,runs});
    }
    Ok(result)
}
