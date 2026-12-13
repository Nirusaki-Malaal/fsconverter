//! Run existing route engines against an isolated metadata-write capture.
//! Only changed blocks are staged temporarily. Original payload is read in
//! place and protected by the same exception-table audit as tail snapshots.
use super::{
    allocation,
    bitmap::BitSet,
    io::capture,
    partition_snapshot::{snapshot_usage, Mapping},
    staged_metadata::StagedTemplate,
};
use crate::adapters::Filesystem;
use rustix::fs::{major, minor};
use std::fs::File;
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

struct Loop {
    path: PathBuf,
}
impl Drop for Loop {
    fn drop(&mut self) {
        let _ = capture(Command::new("losetup").arg("--detach").arg(&self.path));
    }
}
pub(crate) fn stage(
    source: &Path,
    read_source: &Path,
    source_fs: Filesystem,
    destination: Filesystem,
    bytes: u64,
    mut operation: impl FnMut(&Path, &Path) -> io::Result<BitSet>,
) -> io::Result<StagedTemplate> {
    println!("Scanning {source_fs} allocation map for common recovery space.");
    let source_free = allocation::free_blocks(read_source, source_fs, bytes)?;
    let scratch = tempfile::Builder::new()
        .prefix("fsconverter-metadata-capture-")
        .tempdir()?;
    let path = scratch.path().join("changes");
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    // Sparse upper bound, allocated only for metadata written by the engine.
    let chunks = (bytes / 4096)
        .checked_add(bytes / 4096 / 256)
        .and_then(|n| n.checked_add(8192))
        .ok_or_else(|| io::Error::other("metadata capture size overflow"))?;
    file.set_len(chunks * 4096)?;
    file.write_all_at(&[0; 4096], 0)?;
    let output = capture(
        Command::new("losetup")
            .args(["--find", "--show"])
            .arg(&path),
    )?;
    let loop_device = Loop {
        path: PathBuf::from(
            std::str::from_utf8(&output.stdout)
                .map_err(io::Error::other)?
                .trim(),
        ),
    };
    let origin = File::open(read_source)?.metadata()?.rdev();
    let cow = File::open(&loop_device.path)?.metadata()?.rdev();
    let name = format!(
        "fsconverter-capture-{}",
        scratch.path().file_name().unwrap().to_string_lossy()
    );
    let source_id = File::open(source)?.metadata()?.rdev();
    let mut engine_source = if source_fs == Filesystem::Ntfs {
        None
    } else {
        Some(Mapping::create_readonly(
            format!("{name}-source"),
            &format!(
                "0 {} linear {}:{} 0",
                bytes / 512,
                major(source_id),
                minor(source_id)
            ),
        )?)
    };
    let mut snapshot = Mapping::create(
        name,
        &format!(
            "0 {} snapshot {}:{} {}:{} P 8",
            bytes / 512,
            major(origin),
            minor(origin),
            major(cow),
            minor(cow)
        ),
    )?;
    println!(
        "Staging {source_fs} to {destination}; existing payload blocks remain on the partition."
    );
    let protected = operation(
        engine_source
            .as_ref()
            .map(|mapping| mapping.path())
            .unwrap_or(source),
        snapshot.path(),
    )?;
    File::open(snapshot.path())?.sync_all()?;
    destination.check(snapshot.path())?;
    let destination_free = allocation::free_blocks(snapshot.path(), destination, bytes)?;
    let count = snapshot_usage(&snapshot.status()?, "snapshot")? / 8;
    snapshot.close()?;
    if let Some(view) = &mut engine_source {
        view.close()?;
    }
    capture(
        Command::new("blockdev")
            .arg("--flushbufs")
            .arg(&loop_device.path),
    )?;
    drop(loop_device);
    file.sync_all()?;
    let changes = super::snapshot_changes::read(&file, chunks, &protected, count)?;
    println!(
        "Verified {} changed blocks ({} bytes); protected {} original payload blocks.",
        changes.len(),
        changes.len() as u64 * 4096,
        protected.count_ones()
    );
    Ok(StagedTemplate {
        _scratch: scratch,
        path,
        size: bytes,
        payload: protected.clone(),
        protected,
        source_free,
        destination_free,
        changes,
    })
}
