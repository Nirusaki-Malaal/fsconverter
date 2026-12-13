//! Read-only device discovery. Unsupported devices stay visible with a reason.
use ext4_to_ntfs::adapters::Filesystem;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub filesystem: Option<Filesystem>,
    pub bytes: u64,
    pub uuid: String,
    pub mounted: bool,
    pub system: bool,
    pub label: String,
    pub model: String,
    pub transport: String,
    pub table: String,
    pub blocked_reason: Option<String>,
}
impl Entry {
    pub fn selectable(&self) -> bool {
        self.blocked_reason.is_none() && self.filesystem.is_some() && !self.system
    }
    pub fn title(&self) -> String {
        if !self.label.is_empty() {
            self.label.clone()
        } else if !self.model.is_empty() {
            self.model.clone()
        } else {
            self.path
                .file_name()
                .unwrap_or(self.path.as_os_str())
                .to_string_lossy()
                .into_owned()
        }
    }
}
pub fn list() -> io::Result<Vec<Entry>> {
    // Hot-plug partition metadata is published asynchronously by udev. Waiting
    // is bounded and happens on the background executor, never the UI thread.
    let _ = Command::new("udevadm")
        .args(["settle", "--timeout=3"])
        .output();
    let output = Command::new("lsblk")
        .args([
            "--json",
            "--list",
            "--bytes",
            "--paths",
            "--output",
            "NAME,TYPE,FSTYPE,SIZE,PARTUUID,PTTYPE,MOUNTPOINTS,MODEL,TRAN,LABEL,PKNAME",
        ])
        .env("LC_ALL", "C")
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "Could not scan drives. {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let report: Value = serde_json::from_slice(&output.stdout).map_err(io::Error::other)?;
    parse(&report)
}
fn text<'a>(node: &'a Value, key: &str) -> &'a str {
    node[key].as_str().unwrap_or("").trim()
}
fn flatten<'a>(nodes: &'a [Value], result: &mut Vec<&'a Value>) {
    for node in nodes {
        result.push(node);
        if let Some(children) = node["children"].as_array() {
            flatten(children, result);
        }
    }
}
fn parse(report: &Value) -> io::Result<Vec<Entry>> {
    let devices = report["blockdevices"]
        .as_array()
        .ok_or_else(|| io::Error::other("Missing lsblk device list"))?;
    let mut nodes = Vec::new();
    flatten(devices, &mut nodes);
    let by_path: HashMap<_, _> = nodes
        .iter()
        .map(|node| (text(node, "name"), *node))
        .collect();
    let executable = std::env::current_exe().ok();
    let cwd = std::env::current_dir().ok();
    let mut result = Vec::new();
    for node in &nodes {
        let kind = text(node, "type");
        if !matches!(kind, "part" | "disk") {
            continue;
        }
        let path = text(node, "name");
        if path.is_empty() {
            continue;
        }
        let parent = text(node, "pkname");
        let parent = by_path.get(parent).copied();
        if kind == "disk" && nodes.iter().any(|child| text(child, "pkname") == path) {
            continue;
        }
        let inherited = |key| {
            let own = text(node, key);
            if own.is_empty() {
                parent.map(|parent| text(parent, key)).unwrap_or("")
            } else {
                own
            }
        };
        let table = inherited("pttype").to_owned();
        let filesystem = text(node, "fstype").parse().ok();
        let mounts: Vec<_> = node["mountpoints"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|p| !p.is_empty())
            .collect();
        let system = mounts.iter().any(|mount| {
            [
                "/",
                "/boot",
                "/boot/efi",
                "/home",
                "/root",
                "/usr",
                "/var",
                "/etc",
                "/run",
                "/tmp",
                "/dev",
                "/proc",
                "/sys",
                "[SWAP]",
            ]
            .contains(mount)
                || executable
                    .as_ref()
                    .is_some_and(|exe| exe.starts_with(mount))
                || cwd.as_ref().is_some_and(|cwd| cwd.starts_with(mount))
        });
        let uuid = text(node, "partuuid").to_owned();
        let reason = if system {
            Some("System or active application volume".to_owned())
        } else if kind == "disk" {
            Some(
                if text(node, "fstype").is_empty() {
                    "No partitions detected"
                } else {
                    "A partition is required for conversion"
                }
                .to_owned(),
            )
        } else if table != "gpt" {
            Some(if table.is_empty() {
                "Partition table is not identified yet".to_owned()
            } else {
                format!(
                    "{} partition table is not supported; GPT is required",
                    table.to_uppercase()
                )
            })
        } else if uuid.is_empty() {
            Some("Partition identity is not available yet".to_owned())
        } else if filesystem.is_none() {
            Some(if text(node, "fstype").is_empty() {
                "Filesystem is not identified yet".to_owned()
            } else {
                format!(
                    "{} is not a supported source filesystem",
                    text(node, "fstype")
                )
            })
        } else {
            None
        };
        let bytes = node["size"]
            .as_u64()
            .or_else(|| node["size"].as_str().and_then(|s| s.parse().ok()))
            .unwrap_or(0);
        result.push(Entry {
            path: path.into(),
            filesystem,
            bytes,
            uuid,
            mounted: !mounts.is_empty(),
            system,
            label: text(node, "label").to_owned(),
            model: inherited("model").to_owned(),
            transport: inherited("tran").to_owned(),
            table,
            blocked_reason: reason,
        });
    }
    result.sort_by_key(|entry| {
        (
            entry.transport != "usb",
            !entry.selectable(),
            entry.system,
            entry.path.clone(),
        )
    });
    Ok(result)
}
pub fn diagnostics() -> io::Result<String> {
    let devices:Vec<_>=list()?.iter().map(|entry|json!({"path":entry.path,"label":entry.label,"model":entry.model,"transport":entry.transport,"filesystem":entry.filesystem.map(|f|f.to_string()),"bytes":entry.bytes,"uuid":entry.uuid,"mounted":entry.mounted,"selectable":entry.selectable(),"reason":entry.blocked_reason})).collect();
    serde_json::to_string_pretty(&devices).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inherits_usb_identity_and_gpt_from_parent_in_a_flat_list() {
        let entries=parse(&json!({"blockdevices":[
            {"name":"/dev/sdz","type":"disk","size":1000,"pttype":"gpt","model":"External disk","tran":"usb"},
            {"name":"/dev/sdz1","pkname":"/dev/sdz","type":"part","fstype":"ext4","size":900,"partuuid":"abcd","label":"My drive","mountpoints":["/media/test"]}
        ]})).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].selectable());
        assert!(entries[0].mounted);
        assert_eq!(entries[0].model, "External disk");
        assert_eq!(entries[0].transport, "usb");
        assert_eq!(entries[0].title(), "My drive");
    }
    #[test]
    fn unsupported_and_unidentified_devices_remain_visible() {
        let entries=parse(&json!({"blockdevices":[
            {"name":"/dev/sdz1","type":"part","fstype":"ntfs","size":"1000","partuuid":"01","pttype":"dos","mountpoints":[null]},
            {"name":"/dev/sdy1","type":"part","fstype":null,"size":1000,"partuuid":null,"mountpoints":[]},
            {"name":"/dev/sdx","type":"disk","fstype":"ntfs","size":1000,"tran":"usb","mountpoints":[]}
        ]})).unwrap();
        assert_eq!(entries.len(), 3);
        assert!(entries
            .iter()
            .all(|entry| !entry.selectable() && entry.blocked_reason.is_some()));
        assert!(entries.iter().any(|entry| entry.table == "dos"));
    }
    #[test]
    fn supports_nested_reports_and_blocks_system_mounts() {
        let entries=parse(&json!({"blockdevices":[{"name":"/dev/sdz","type":"disk","pttype":"gpt","children":[
            {"name":"/dev/sdz1","pkname":"/dev/sdz","type":"part","fstype":"ext4","size":900,"partuuid":"abcd","mountpoints":["/"]}
        ]}]})).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].system);
        assert!(!entries[0].selectable());
    }
    #[test]
    fn missing_metadata_does_not_turn_into_a_missing_device() {
        let entries=parse(&json!({"blockdevices":[{"name":"/dev/sdz1","type":"part","fstype":"btrfs","size":900,"pttype":"gpt","mountpoints":[]}]})).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].blocked_reason.as_deref(),
            Some("Partition identity is not available yet")
        );
        assert!(parse(&json!({})).is_err());
    }
}
