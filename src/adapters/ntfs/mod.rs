pub mod block_locations;
mod export;
mod import;
pub mod linux_metadata;
mod names;
pub mod permissions;
pub(crate) mod streams;

use std::io;
use std::path::Path;

use crate::filesystems::ntfs::times as ntfs_times;
use crate::image::checks as filesystem_checks;
use crate::metadata::InodeTime;

pub use export::check_filename;
pub(crate) use export::ExportPlan;
pub use import::{open_checked_import, Import};
pub use names::sanitize_dir_names;

pub const DEFAULT_LABEL: &str = "NTFS";

pub fn check(path: &Path) -> io::Result<()> {
    filesystem_checks::check_ntfs(path)
}

pub(super) fn accepts_label(label: &str) -> bool {
    label.encode_utf16().count() <= 32
}

pub(super) fn accepts_timestamp(time: InodeTime) -> bool {
    ntfs_times::to_filetime(time).is_some()
}

pub const MAX_LINK_NAMES: u64 = 1024;

pub(crate) fn accepts_link_count(links: u64) -> bool {
    links <= MAX_LINK_NAMES
}

/// Whether the NTFS writer would lose the Linux mode or ownership.
pub fn loses_posix_permissions(
    mode: u16,
    uid: u32,
    gid: u32,
    directory: bool,
    recovery: bool,
) -> bool {
    let expected = if directory { 0o755 } else { 0o644 };
    let recovery_mode = directory && recovery && mode == 0o700;
    (mode != expected && !recovery_mode) || uid != 0 || gid != 0
}

pub fn export_label<'a>(requested: &'a str, source: &'a str) -> &'a str {
    if !requested.is_empty() {
        requested
    } else if !source.is_empty() {
        source
    } else {
        DEFAULT_LABEL
    }
}

mod data_attributes;
pub(crate) mod resident;
/// Bind unnamed data and ADS from one immutable metadata-read phase.
/// Reports are dropped here before callers can write to a staging snapshot.
pub(crate) fn scan_data_and_streams(
    device: &std::path::Path,
    root: &std::path::Path,
) -> std::io::Result<(crate::image::file_blocks::SourceBlocks, streams::Plan)> {
    let mut reports = data_attributes::Reports::new(device);
    let mut blocks = block_locations::read_tree_blocks_cached(
        device,
        root,
        crate::engine::mixed::enabled(),
        &mut reports,
    )?;
    let streams = streams::Plan::read_cached(device, root, &mut blocks, &mut reports)?;
    Ok((blocks, streams))
}
