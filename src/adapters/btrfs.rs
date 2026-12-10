use std::io;
use std::path::Path;
use std::process::Command;

use crate::image::io::{capture, run_tool};
use crate::metadata::InodeTime;

pub(super) const MAX_NAME_BYTES: usize = 255;

pub(super) fn accepts_label(label: &str) -> bool {
    label.len() <= 255 && !label.contains('/')
}

pub(super) fn accepts_timestamp(time: InodeTime) -> bool {
    time.nanos < 1_000_000_000
}

pub fn check(path: &Path) -> io::Result<()> {
    let info = capture(
        Command::new("btrfs")
            .args(["inspect-internal", "dump-super"])
            .arg(path),
    )?;
    let stdout = String::from_utf8_lossy(&info.stdout);
    let field = |name: &str| {
        stdout.lines().find_map(|line| {
            let mut columns = line.split_whitespace();
            (columns.next() == Some(name))
                .then(|| columns.next())
                .flatten()
        })
    };

    if field("num_devices") != Some("1") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "only standalone single-device Btrfs images can be converted",
        ));
    }
    if field("log_root") != Some("0") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Btrfs image has a pending tree log. Cleanly unmount it before converting",
        ));
    }
    let mut check = Command::new("btrfs");
    check.args(["check", "--readonly"]);
    if crate::engine::verification::content_enabled() {
        check.arg("--check-data-csum");
    }
    run_tool(check.arg(path))
}

pub fn has_btrfs_quotas(image: &Path) -> io::Result<bool> {
    // Both full qgroups and simple quotas have a quota tree. Inspect the
    // offline image so this does not depend on a mounted filesystem's sysfs ABI.
    let result = capture(
        Command::new("btrfs")
            .args(["inspect-internal", "dump-tree", "--roots", "--noscan"])
            .arg(image),
    )?;
    let roots = String::from_utf8_lossy(&result.stdout);
    if !roots.lines().any(|line| line.starts_with("root tree:")) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "could not read Btrfs tree roots",
        ));
    }
    Ok(roots.lines().any(|line| {
        line.starts_with("quota tree key ")
            || line.contains("(QUOTA_TREE ROOT_ITEM ")
            || line.contains("(8 ROOT_ITEM ")
    }))
}

pub fn ensure_no_subvolumes(root: &Path) -> io::Result<()> {
    let result = capture(
        Command::new("btrfs")
            .args(["subvolume", "list", "-a"])
            .arg(root),
    )?;
    if !result.stdout.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Btrfs snapshots or subvolumes require a separate export",
        ));
    }
    Ok(())
}

pub fn format(image: &Path, size: u64, label: &str, nodesize: Option<usize>) -> io::Result<()> {
    let mut mkfs = Command::new("mkfs.btrfs");
    mkfs.args(["--quiet", "--nodiscard", "--data", "single"]);
    if let Some(nodesize) = nodesize {
        mkfs.args(["--nodesize", &nodesize.to_string(), "--sectorsize", "4096"]);
    }
    let small = size < 1024 * 1024 * 1024;
    if small && nodesize.is_none_or(|node| node == 4096) {
        mkfs.args(["--mixed", "--metadata", "single"]);
    } else {
        mkfs.args(["--metadata", if small { "single" } else { "dup" }]);
    }
    if !label.is_empty() {
        mkfs.arg("--label").arg(label);
    }
    run_tool(mkfs.arg(image))
}
