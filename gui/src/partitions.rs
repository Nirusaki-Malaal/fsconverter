use std::io;
use std::path::PathBuf;
use std::process::Command;

use ext4_to_ntfs::adapters::Filesystem;
use serde_json::Value;

#[derive(Clone)]
pub struct Entry {
    pub path: PathBuf,
    pub filesystem: Option<Filesystem>,
    pub bytes: u64,
    pub uuid: String,
    pub mounted: bool,
}

pub fn list() -> io::Result<Vec<Entry>> {
    let output = Command::new("lsblk")
        .args([
            "--json",
            "--list",
            "--bytes",
            "--paths",
            "--output",
            "NAME,TYPE,FSTYPE,SIZE,PARTUUID,PTTYPE,MOUNTPOINTS",
        ])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "Could not list partitions. {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let report: Value = serde_json::from_slice(&output.stdout).map_err(io::Error::other)?;
    let devices = report["blockdevices"]
        .as_array()
        .ok_or_else(|| io::Error::other("Missing lsblk device list"))?;
    Ok(devices.iter().filter_map(entry).collect())
}

fn entry(device: &Value) -> Option<Entry> {
    if device["type"].as_str()? != "part" || device["pttype"].as_str()? != "gpt" {
        return None;
    }
    let path = PathBuf::from(device["name"].as_str()?);
    let bytes = device["size"].as_u64()?;
    let uuid = device["partuuid"].as_str()?.to_owned();
    let filesystem = device["fstype"].as_str().and_then(|kind| kind.parse().ok());
    let mounted = device["mountpoints"]
        .as_array()?
        .iter()
        .any(|mount| mount.as_str().is_some_and(|path| !path.is_empty()));
    Some(Entry {
        path,
        filesystem,
        bytes,
        uuid,
        mounted,
    })
}
