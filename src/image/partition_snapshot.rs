//! Device-mapper transport for conversions staged in a partition's reserved tail.

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::{major, makedev, minor, mknodat, FileType, Mode, CWD};

use crate::engine::progress::{report, Stage as ProgressStage};

use super::bitmap::BitSet;
use super::block::{require_snapshot_alignment, sysfs_path};
use super::io::capture;
use super::partition_journal::{Transaction, CHUNK};
use super::partition_transaction::SnapshotBackend;

const SECTOR: u64 = 512;

pub struct DeviceSnapshot<Stage, Verify> {
    // Drop the store before the origin so at least one claim remains during cleanup.
    store: Mapping,
    origin: Mapping,
    _claim: File,
    partition: File,
    transaction: Transaction,
    name: String,
    stage: Stage,
    verify: Verify,
}

impl<Stage, Verify> DeviceSnapshot<Stage, Verify>
where
    Stage: FnMut(&Path, &Path) -> io::Result<BitSet>,
    Verify: FnMut(&Path) -> io::Result<()>,
{
    /// The supplied file must be the validated, offline block partition.
    /// The caller must prove the reserved tail lies outside the source filesystem.
    /// The stage callback receives the bounded source and the snapshot destination.
    pub fn claim(
        mut partition: &File,
        transaction: Transaction,
        stage: Stage,
        verify: Verify,
    ) -> io::Result<Self> {
        let metadata = partition.metadata()?;
        let reserved = transaction.layout.snapshot_range();
        let partition_bytes = partition.seek(SeekFrom::End(0))?;
        if !metadata.file_type().is_block_device()
            || reserved
                .end
                .checked_add(super::partition_journal::JOURNAL_BYTES)
                != Some(partition_bytes)
        {
            return Err(invalid("partition and reserved snapshot geometry differ"));
        }
        require_snapshot_alignment(partition, CHUNK)?;
        // Different device nodes can refer to the same partition, so take the
        // advisory lock on the kernel's canonical device entry.
        let claim = File::open(sysfs_path(metadata.rdev())?.join("dev"))?;
        claim.try_lock()?;
        let name =
            transaction
                .operation_id
                .iter()
                .fold(String::from("fsconverter-"), |mut name, byte| {
                    use std::fmt::Write;
                    write!(name, "{byte:02x}").expect("writing to a String cannot fail");
                    name
                });
        let id = device_number(metadata.rdev());
        let origin_sectors = reserved.start / SECTOR;
        let store_sectors = (reserved.end - reserved.start) / SECTOR;
        let origin = Mapping::create(
            format!("{name}-origin"),
            &format!("0 {origin_sectors} linear {id} 0"),
        )?;
        let store = Mapping::create(
            format!("{name}-store"),
            &format!("0 {store_sectors} linear {id} {origin_sectors}"),
        )?;
        Ok(Self {
            store,
            origin,
            _claim: claim,
            partition: partition.try_clone()?,
            transaction,
            name,
            stage,
            verify,
        })
    }

    /// Release the kernel claims. A cleanup error is reported to the caller.
    pub fn close(mut self) -> io::Result<()> {
        self.store.close()?;
        self.origin.close()
    }

    fn verify_transaction(&self, transaction: Transaction) -> io::Result<()> {
        if transaction != self.transaction {
            return Err(invalid(
                "snapshot mappings belong to a different conversion",
            ));
        }
        Ok(())
    }

    fn reset_store(&self) -> io::Result<()> {
        let store = OpenOptions::new().write(true).open(self.store.path())?;
        store.write_all_at(&[0; CHUNK as usize], 0)?;
        store.sync_all()
    }

    fn map_snapshot(&self, target: &str) -> io::Result<Mapping> {
        let sectors = self.transaction.layout.snapshot_range().start / SECTOR;
        let origin = mapping_device(&self.origin)?;
        let store = mapping_device(&self.store)?;
        Mapping::create(
            format!("{}-snapshot", self.name),
            &format!("0 {sectors} {target} {origin} {store} P {}", CHUNK / SECTOR),
        )
    }
}

impl<Stage, Verify> SnapshotBackend for DeviceSnapshot<Stage, Verify>
where
    Stage: FnMut(&Path, &Path) -> io::Result<BitSet>,
    Verify: FnMut(&Path) -> io::Result<()>,
{
    fn stage_verified(&mut self, transaction: Transaction) -> io::Result<()> {
        self.verify_transaction(transaction)?;
        self.reset_store()?;
        // The snapshot claims the origin device. Mount a separate read-only
        // mapping to compare source contents without taking that same claim.
        let sectors = transaction.layout.snapshot_range().start / SECTOR;
        let origin = mapping_device(&self.origin)?;
        let mut view = Mapping::create_readonly(
            format!("{}-source-view", self.name),
            &format!("0 {sectors} linear {origin} 0"),
        )?;
        let mut snapshot = self.map_snapshot("snapshot")?;
        let protected_payload = (self.stage)(view.path(), snapshot.path())?;
        report(ProgressStage::Verify);
        File::open(snapshot.path())?.sync_all()?;
        // Query the kernel after writing and flushing. An overflowed store is invalid.
        let change_sectors = snapshot_usage(&snapshot.status()?, "snapshot")?;
        snapshot.close()?;
        view.close()?;
        let store = File::open(self.store.path())?;
        store.sync_all()?;
        let layout = transaction.layout.snapshot_range();
        if protected_payload.len() != layout.start / CHUNK {
            return Err(invalid(
                "file data map does not cover the bounded partition",
            ));
        }
        let sectors_per_chunk = CHUNK / SECTOR;
        if change_sectors % sectors_per_chunk != 0 {
            return Err(invalid(
                "snapshot usage is not aligned with its change table",
            ));
        }
        capture(
            Command::new("blockdev")
                .args(["--flushbufs", "/proc/self/fd/0"])
                .stdin(Stdio::from(store.try_clone()?)),
        )?;
        super::snapshot_changes::verify(
            &store,
            (layout.end - layout.start) / CHUNK,
            &protected_payload,
            change_sectors / sectors_per_chunk,
        )?;
        println!(
            "Recovery store verified: {} bytes of changed metadata blocks, plus the snapshot index and journal.",
            change_sectors * SECTOR
        );
        Ok(())
    }

    fn merge(&mut self, transaction: Transaction) -> io::Result<()> {
        self.verify_transaction(transaction)?;
        let mut snapshot = self.map_snapshot("snapshot-merge")?;
        let mut previous = u64::MAX;
        let mut last_progress = Instant::now();
        loop {
            let remaining = snapshot_usage(&snapshot.status()?, "snapshot-merge")?;
            if remaining == 0 {
                break;
            }
            if remaining < previous {
                previous = remaining;
                last_progress = Instant::now();
            } else if last_progress.elapsed() >= Duration::from_secs(30) {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "persistent snapshot merge stalled",
                ));
            }
            thread::sleep(Duration::from_millis(50));
        }
        File::open(snapshot.path())?.sync_all()?;
        snapshot.close()
    }

    fn verify_destination(&mut self, transaction: Transaction) -> io::Result<()> {
        self.verify_transaction(transaction)?;
        File::open(self.origin.path())?.sync_all()?;
        // Linux caches reads separately for the raw partition and its mapper.
        // Drop stale raw reads before reporting the conversion complete.
        capture(
            Command::new("blockdev")
                .args(["--flushbufs", "/proc/self/fd/0"])
                .stdin(Stdio::from(self.partition.try_clone()?)),
        )?;
        (self.verify)(self.origin.path())
    }

    fn discard_staging(&mut self, transaction: Transaction) -> io::Result<()> {
        self.verify_transaction(transaction)?;
        self.reset_store()
    }
}

pub(super) fn snapshot_usage(status: &str, target: &str) -> io::Result<u64> {
    let fields: Vec<_> = status.split_whitespace().collect();
    let [start, length, actual_target, usage, metadata] = fields.as_slice() else {
        return Err(invalid(format!(
            "snapshot is invalid or exhausted: {status}"
        )));
    };
    let counts = || {
        let (used, total) = usage.split_once('/')?;
        Some((
            used.parse::<u64>().ok()?,
            total.parse::<u64>().ok()?,
            metadata.parse::<u64>().ok()?,
        ))
    };
    if *start == "0" && length.parse::<u64>().is_ok() && *actual_target == target {
        if let Some((used, total, overhead)) = counts() {
            if used <= total && overhead <= used {
                return Ok(used - overhead);
            }
        }
    }
    Err(invalid(format!("unexpected snapshot status: {status}")))
}

pub(super) struct Mapping {
    _directory: tempfile::TempDir,
    name: String,
    path: PathBuf,
    active: bool,
}

impl Mapping {
    pub(super) fn create(name: String, table: &str) -> io::Result<Self> {
        Self::open(name, table, false)
    }

    pub(super) fn create_readonly(name: String, table: &str) -> io::Result<Self> {
        Self::open(name, table, true)
    }

    fn open(name: String, table: &str, readonly: bool) -> io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix(&format!("{name}-node-"))
            .tempdir_in("/dev")?;
        let mut create = Command::new("dmsetup");
        create.args(["create", "--noudevrules", "-M", "0600"]);
        if readonly {
            create.arg("--readonly");
        }
        capture(create.args([&name, "--table", table]))?;
        let mapping = Self {
            path: directory.path().join("device"),
            _directory: directory,
            name,
            active: true,
        };
        let info = capture(Command::new("dmsetup").args([
            "info",
            "-c",
            "--noheadings",
            "--separator",
            ":",
            "-o",
            "major,minor",
            &mapping.name,
        ]))?;
        let id = std::str::from_utf8(&info.stdout).map_err(|err| invalid(err.to_string()))?;
        let (major, minor) = id
            .trim()
            .split_once(':')
            .and_then(|(major, minor)| {
                Some((major.trim().parse().ok()?, minor.trim().parse().ok()?))
            })
            .ok_or_else(|| invalid("device mapper returned an invalid device number"))?;
        // Use a root-only node rather than publishing an automountable mapper name.
        mknodat(
            CWD,
            &mapping.path,
            FileType::BlockDevice,
            Mode::RUSR | Mode::WUSR,
            makedev(major, minor),
        )?;
        Ok(mapping)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn status(&self) -> io::Result<String> {
        let result = capture(Command::new("dmsetup").args(["status", &self.name]))?;
        String::from_utf8(result.stdout).map_err(|err| invalid(err.to_string()))
    }

    pub(super) fn close(&mut self) -> io::Result<()> {
        if self.active {
            capture(Command::new("dmsetup").args([
                "remove",
                "--noudevrules",
                "--retry",
                &self.name,
            ]))?;
            self.active = false;
        }
        Ok(())
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// Linear device-mapper views of the same partition. Free-block staging mounts
/// one while reading NTFS metadata through the other, so `ntfsinfo` never
/// contends with the read-only NTFS mount or the writable replay handle.
pub(super) struct SourceView {
    mount: Mapping,
    read: Mapping,
}

impl SourceView {
    pub(super) fn open(name: String, file: &File, bytes: u64) -> io::Result<Self> {
        let metadata = file.metadata()?;
        if !metadata.file_type().is_block_device() || bytes == 0 || bytes % SECTOR != 0 {
            return Err(invalid("source view requires an aligned block partition"));
        }
        let id = device_number(metadata.rdev());
        let table = format!("0 {} linear {id} 0", bytes / SECTOR);
        // The mount view is writable only so `ntfs-3g.probe --readwrite` can
        // accept it; the mount itself is always read-only.
        let mount = Mapping::create(format!("{name}-mount-view"), &table)?;
        let read = Mapping::create_readonly(format!("{name}-read-view"), &table)?;
        Ok(Self { mount, read })
    }

    pub(super) fn mount_path(&self) -> &Path {
        self.mount.path()
    }

    pub(super) fn read_path(&self) -> &Path {
        self.read.path()
    }
}

fn mapping_device(mapping: &Mapping) -> io::Result<String> {
    let metadata = mapping.path().metadata()?;
    if !metadata.file_type().is_block_device() {
        return Err(invalid("device-mapper path is not a block device"));
    }
    Ok(device_number(metadata.rdev()))
}

fn device_number(device: u64) -> String {
    format!("{}:{}", major(device), minor(device))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_status_distinguishes_complete_merge_from_failure() {
        assert_eq!(
            snapshot_usage("0 262144 snapshot-merge 24/4096 24", "snapshot-merge").unwrap(),
            0
        );
        assert_eq!(
            snapshot_usage("0 262144 snapshot-merge 32/4096 24", "snapshot-merge").unwrap(),
            8
        );
        for status in [
            "0 262144 snapshot-merge Invalid",
            "0 262144 snapshot Overflow",
            "0 262144 snapshot-merge 20/4096 24",
            "0 262144 snapshot-merge 4097/4096 24",
            "0 262144 snapshot 24/4096 24",
        ] {
            assert!(
                snapshot_usage(status, "snapshot-merge").is_err(),
                "{status}"
            );
        }
    }
}
