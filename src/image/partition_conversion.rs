//! Connect native conversion engines to the partition transaction.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::adapters::{Filesystem, Route};
use crate::engine::ext4_to_ntfs as ntfs_engine;
use crate::engine::progress::{report, Stage};

use super::block::Partition;
use super::checks::{is_ntfs_boot_record, NTFS_SECTOR};
use super::free_block_backend::{self, ReplayBackend};
use super::io::capture;
use super::partition_journal::{Journal, Recovery, Transaction};
use super::partition_preflight::{check_partition, protected_ext4_payload};
use super::partition_snapshot::DeviceSnapshot;
use super::partition_transaction::{self, RecoveryOutcome};

/// Stage and verify a conversion before merging it into the selected partition.
/// This route is currently exercised by the loop-device integration suite.
pub fn ext4_to_btrfs(path: &Path) -> io::Result<()> {
    convert(path, Filesystem::Ext4, Filesystem::Btrfs, false, None)
}

/// Stage and verify an ext4-to-NTFS conversion on a bounded partition snapshot.
pub fn ext4_to_ntfs(path: &Path) -> io::Result<()> {
    convert(path, Filesystem::Ext4, Filesystem::Ntfs, false, None)
}

pub fn btrfs_to_ext4(path: &Path) -> io::Result<()> {
    convert(path, Filesystem::Btrfs, Filesystem::Ext4, false, None)
}

pub fn btrfs_to_ntfs(path: &Path) -> io::Result<()> {
    convert(path, Filesystem::Btrfs, Filesystem::Ntfs, false, None)
}

/// Import files and supported metadata with default Linux ownership and modes.
pub fn ntfs_to_ext4(path: &Path, allow_windows_metadata_loss: bool) -> io::Result<()> {
    convert(
        path,
        Filesystem::Ntfs,
        Filesystem::Ext4,
        allow_windows_metadata_loss,
        None,
    )
}

/// Import with default Linux ownership and modes, and new creation and inode change times.
pub fn ntfs_to_btrfs(path: &Path, allow_metadata_loss: bool) -> io::Result<()> {
    convert(
        path,
        Filesystem::Ntfs,
        Filesystem::Btrfs,
        allow_metadata_loss,
        None,
    )
}

pub fn convert(
    path: &Path,
    source: Filesystem,
    destination: Filesystem,
    allow_metadata_loss: bool,
    expected_uuid: Option<&str>,
) -> io::Result<()> {
    convert_with_ntfs_mapping(
        path,
        source,
        destination,
        allow_metadata_loss,
        expected_uuid,
        None,
    )
}

/// Project mapped Windows permissions to POSIX ACLs and archive the original descriptors.
pub fn convert_with_ntfs_mapping(
    path: &Path,
    source: Filesystem,
    destination: Filesystem,
    allow_metadata_loss: bool,
    expected_uuid: Option<&str>,
    mapping_path: Option<&Path>,
) -> io::Result<()> {
    let mapping = check_conversion_options(source, destination, allow_metadata_loss, mapping_path)?;
    report(Stage::Check);
    let partition = Partition::open(path)?;
    partition.verify_uuid(expected_uuid)?;
    convert_open_partition(
        partition,
        source,
        destination,
        allow_metadata_loss,
        mapping.as_ref(),
    )
}

pub(super) fn convert_open_partition(
    partition: Partition,
    source: Filesystem,
    destination: Filesystem,
    allow_metadata_loss: bool,
    mapping: Option<&crate::adapters::ntfs::permissions::Mapping>,
) -> io::Result<()> {
    let route = Route::between(source, destination)?;
    let inspect = |partition: &Partition| check_partition(partition, source, destination);
    let layout = inspect(&partition)?;
    if source == Filesystem::Ext4 {
        protected_ext4_payload(&partition.file, layout, route, allow_metadata_loss)?;
    }
    let start_sector = if destination == Filesystem::Ntfs {
        partition.ntfs_start_sector()?
    } else {
        0
    };
    let mut operation_id = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut operation_id)?;
    let tx = Transaction {
        layout,
        operation_id,
        partition_id: partition.id,
        source,
        destination,
    };

    report(Stage::Prepare);
    let partition = partition.into_writable()?;
    let mut backend = DeviceSnapshot::claim(
        &partition.file,
        tx,
        |view: &Path, snapshot: &Path| {
            stage_route(
                view,
                snapshot,
                source,
                destination,
                allow_metadata_loss,
                mapping,
                start_sector,
                layout,
            )
        },
        |path: &Path| verify_destination(&partition, tx, path),
    )?;
    // The mapper now holds the kernel claim. Recheck the bound after the
    // handoff before the transaction can write into the reserved space.
    if inspect(&partition)? != layout
        || (destination == Filesystem::Ntfs && partition.ntfs_start_sector()? != start_sector)
    {
        return Err(io::Error::other(
            "source filesystem size changed after preflight",
        ));
    }
    let journal = Journal::new(&partition.file, partition.bytes, partition.id)?;
    partition_transaction::convert(&journal, &mut backend, tx)?;
    backend.close()
}

fn stage_route(
    view: &Path,
    snapshot: &Path,
    source: Filesystem,
    destination: Filesystem,
    allow_metadata_loss: bool,
    mapping: Option<&crate::adapters::ntfs::permissions::Mapping>,
    start_sector: u64,
    layout: super::partition_journal::Layout,
) -> io::Result<super::bitmap::BitSet> {
    let route = Route::between(source, destination)?;
    match route {
        Route::NtfsToExt4 => crate::engine::ntfs_to_ext4::stage(view, snapshot, mapping, true)
            .map(|blocks| blocks.payload),
        Route::NtfsToBtrfs => crate::engine::btrfs::stage_from_ntfs(view, snapshot, mapping),
        Route::BtrfsToExt4 => crate::engine::btrfs::stage_to_ext4(view, snapshot),
        Route::BtrfsToNtfs => {
            crate::engine::btrfs::stage_to_ntfs(view, snapshot, start_sector, allow_metadata_loss)
        }
        Route::Ext4ToBtrfs | Route::Ext4ToNtfs => {
            let protected =
                protected_ext4_payload(&File::open(view)?, layout, route, allow_metadata_loss)?;
            if route == Route::Ext4ToBtrfs {
                crate::engine::btrfs::stage_ext4_partition(view, snapshot)?;
            } else {
                ntfs_engine::stage_partition(view, snapshot, start_sector, allow_metadata_loss)?;
            }
            Ok(protected)
        }
    }
}

/// Stage NTFS to ext4 as redo records in blocks free in both layouts. This
/// avoids the contiguous snapshot tail; only a small journal/anchor tail is
/// needed. File payload keeps its original disk locations.
pub fn convert_free_block(
    path: &Path,
    source: Filesystem,
    destination: Filesystem,
    allow_metadata_loss: bool,
) -> io::Result<()> {
    convert_free_block_identified(path, source, destination, allow_metadata_loss, None)
}

pub fn convert_free_block_identified(
    path: &Path,
    source: Filesystem,
    destination: Filesystem,
    allow_metadata_loss: bool,
    expected_uuid: Option<&str>,
) -> io::Result<()> {
    convert_free_block_with_ntfs_mapping(
        path,
        source,
        destination,
        allow_metadata_loss,
        expected_uuid,
        None,
    )
}

pub fn convert_free_block_with_ntfs_mapping(
    path: &Path,
    source: Filesystem,
    destination: Filesystem,
    allow_metadata_loss: bool,
    expected_uuid: Option<&str>,
    mapping_path: Option<&Path>,
) -> io::Result<()> {
    let route = Route::between(source, destination)?;
    let mapping = check_conversion_options(source, destination, allow_metadata_loss, mapping_path)?;
    report(Stage::Check);
    let partition = Partition::open(path)?;
    partition.verify_uuid(expected_uuid)?;
    let layout =
        super::partition_preflight::check_free_block_partition(&partition, source, destination)?;
    let mut operation_id = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut operation_id)?;
    let tx = Transaction {
        layout,
        operation_id,
        partition_id: partition.id,
        source,
        destination,
    };
    report(Stage::Prepare);
    let partition = partition.into_writable()?;
    let start_sector = if destination == Filesystem::Ntfs {
        partition.ntfs_start_sector()?
    } else {
        0
    };
    let verify_file = partition.file.try_clone()?;
    let mut backend = ReplayBackend::claim(
        &partition,
        tx,
        false,
        |mount: &Path, read: &Path| {
            report(Stage::Convert);
            if route == Route::NtfsToExt4 && mapping.is_none() {
                return crate::engine::ntfs_to_ext4::build_template(mount, read, true);
            }
            super::metadata_capture::stage(
                mount,
                read,
                source,
                destination,
                layout.filesystem_bytes(),
                |view, snapshot| {
                    stage_route(
                        view,
                        snapshot,
                        source,
                        destination,
                        allow_metadata_loss,
                        mapping.as_ref(),
                        start_sector,
                        layout,
                    )
                },
            )
        },
        move |bounded: &Path| verify_free_block(&verify_file, tx, bounded),
    )?;
    let journal = Journal::new(&partition.file, partition.bytes, partition.id)?;
    partition_transaction::convert(&journal, &mut backend, tx)
}

fn verify_free_block(file: &File, tx: Transaction, bounded: &Path) -> io::Result<()> {
    let raw = format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd());
    let raw = Path::new(&raw);
    // Reads through the raw device and its aliases are cached separately.
    capture(
        Command::new("blockdev")
            .args(["--flushbufs", "/proc/self/fd/0"])
            .stdin(Stdio::from(file.try_clone()?)),
    )?;
    if Filesystem::detect(raw)? != tx.destination {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "raw partition does not contain the expected destination",
        ));
    }
    capture(Command::new("blockdev").arg("--flushbufs").arg(bounded))?;
    let partition = Partition {
        file: file.try_clone()?,
        bytes: tx.layout.partition_bytes(),
        id: tx.partition_id,
    };
    verify_destination(&partition, tx, bounded)
}

/// Validate the mapping syntax and consent without touching a partition.
pub fn check_ntfs_mapping(
    source: Filesystem,
    destination: Filesystem,
    allow_loss: bool,
    mapping: &Path,
) -> io::Result<()> {
    check_conversion_options(source, destination, allow_loss, Some(mapping)).map(|_| ())
}

fn check_conversion_options(
    source: Filesystem,
    destination: Filesystem,
    allow_loss: bool,
    path: Option<&Path>,
) -> io::Result<Option<crate::adapters::ntfs::permissions::Mapping>> {
    let route = Route::between(source, destination)?;
    validate_permissions_options(route, allow_loss, path)?;
    path.map(crate::adapters::ntfs::permissions::Mapping::open)
        .transpose()
}

fn validate_permissions_options(
    route: Route,
    allow_metadata_loss: bool,
    mapping: Option<&Path>,
) -> io::Result<()> {
    if mapping.is_none() {
        return validate_consent(route, allow_metadata_loss);
    }
    if !matches!(route, Route::NtfsToExt4 | Route::NtfsToBtrfs) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--ntfs-user-map requires an NTFS source",
        ));
    }
    if !allow_metadata_loss {
        return Err(io::Error::new(io::ErrorKind::Unsupported,
            "POSIX ACL projection can change Windows access semantics. Pass --allow-lossy-metadata to accept the projection"));
    }
    Ok(())
}

pub fn validate_consent(route: Route, allow_metadata_loss: bool) -> io::Result<()> {
    let message = match route {
        Route::NtfsToExt4 => "NTFS to ext4 replaces native Windows ownership and ACLs",
        Route::NtfsToBtrfs => {
            "NTFS to Btrfs replaces native Windows ownership, ACLs, creation and inode change times"
        }
        _ => return Ok(()),
    };
    if allow_metadata_loss {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("{message}. Pass --allow-lossy-metadata to proceed"),
    ))
}

/// Recover an interrupted conversion when its mapper devices have been released.
pub fn recover(path: &Path) -> io::Result<RecoveryOutcome> {
    recover_identified(path, None)
}

pub fn recover_identified(path: &Path, expected_uuid: Option<&str>) -> io::Result<RecoveryOutcome> {
    let partition = Partition::open(path)?;
    partition.verify_uuid(expected_uuid)?;
    let journal = Journal::new(&partition.file, partition.bytes, partition.id)?;
    let tx = match journal.inspect()? {
        Recovery::Staging(tx) | Recovery::ResumeMerge(tx) => tx,
        Recovery::Empty | Recovery::Complete(_) => return Ok(RecoveryOutcome::NothingPending),
    };
    Route::between(tx.source, tx.destination)?;

    let partition = partition.into_writable()?;
    if free_block_backend::has_anchor(&partition)? {
        let verify_file = partition.file.try_clone()?;
        let mut backend = ReplayBackend::claim(
            &partition,
            tx,
            true,
            |_: &Path, _: &Path| Err(io::Error::other("recovery cannot stage a new conversion")),
            move |bounded: &Path| verify_free_block(&verify_file, tx, bounded),
        )?;
        let journal = Journal::new(&partition.file, partition.bytes, partition.id)?;
        return partition_transaction::recover(&journal, &mut backend);
    }
    let mut backend = DeviceSnapshot::claim(
        &partition.file,
        tx,
        |_: &Path, _: &Path| Err(io::Error::other("recovery cannot stage a new conversion")),
        |path: &Path| verify_destination(&partition, tx, path),
    )?;
    let journal = Journal::new(&partition.file, partition.bytes, partition.id)?;
    // The backend also verifies the transaction before each write.
    let outcome = partition_transaction::recover(&journal, &mut backend)?;
    backend.close()?;
    Ok(outcome)
}

fn verify_destination(partition: &Partition, tx: Transaction, bounded: &Path) -> io::Result<()> {
    tx.destination.check(bounded)?;
    let raw = format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        partition.file.as_raw_fd()
    );
    let raw = Path::new(&raw);
    let trailer = partition.bytes - NTFS_SECTOR;
    if tx.destination == Filesystem::Ntfs {
        // The NTFS check on the raw device also expects a backup at its physical end.
        let volume = File::open(bounded)?;
        let mut primary = [0; NTFS_SECTOR as usize];
        volume.read_exact_at(&mut primary, 0)?;
        let mut alternate = [0; NTFS_SECTOR as usize];
        volume.read_exact_at(
            &mut alternate,
            tx.layout.snapshot_range().start - NTFS_SECTOR,
        )?;
        if primary != alternate || !is_ntfs_boot_record(&primary) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "staged NTFS boot records do not match",
            ));
        }
        partition.file.write_all_at(&primary, trailer)?;
        partition.file.sync_all()?;
        return Filesystem::Ntfs.check(raw);
    }
    if tx.source == Filesystem::Ntfs {
        // The old physical backup is outside the merge range. Clear it only
        // once the merged destination has passed its filesystem check.
        partition
            .file
            .write_all_at(&[0; NTFS_SECTOR as usize], trailer)?;
        partition.file.sync_all()?;
        if Filesystem::detect(raw)? != tx.destination {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "raw partition does not contain the expected destination",
            ));
        }
    }
    Ok(())
}
