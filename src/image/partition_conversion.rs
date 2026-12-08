//! Connect the native ext4-to-Btrfs engine to the partition transaction.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use crate::adapters::Filesystem;
use crate::engine::btrfs::stage_ext4_partition;

use super::block::Partition;
use super::partition_journal::{Journal, Recovery, Transaction};
use super::partition_preflight::check_ext4_partition;
use super::partition_snapshot::DeviceSnapshot;
use super::partition_transaction::{self, RecoveryOutcome};

/// Stage and verify a conversion before merging it into the selected partition.
/// This route is currently exercised by the loop-device integration suite.
pub fn ext4_to_btrfs(path: &Path) -> io::Result<()> {
    let partition = Partition::open(path)?;
    let layout = check_ext4_partition(&partition)?;
    let mut operation_id = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut operation_id)?;
    let tx = Transaction {
        layout,
        operation_id,
        partition_id: partition.id,
        source: Filesystem::Ext4,
        destination: Filesystem::Btrfs,
    };

    let partition = partition.into_writable()?;
    let mut backend = DeviceSnapshot::claim(&partition.file, tx, stage_ext4_partition, verify)?;
    // The mapper now holds the kernel claim. Recheck the bound after the
    // handoff before the transaction can write into the reserved space.
    if check_ext4_partition(&partition)? != layout {
        return Err(io::Error::other(
            "source filesystem size changed after preflight",
        ));
    }
    let journal = Journal::new(&partition.file, partition.bytes, partition.id)?;
    partition_transaction::convert(&journal, &mut backend, tx)?;
    backend.close()
}

/// Recover an interrupted conversion when its mapper devices have been released.
pub fn recover(path: &Path) -> io::Result<RecoveryOutcome> {
    let partition = Partition::open(path)?;
    let journal = Journal::new(&partition.file, partition.bytes, partition.id)?;
    let tx = match journal.inspect()? {
        Recovery::Staging(tx) | Recovery::ResumeMerge(tx) => tx,
        Recovery::Empty | Recovery::Complete(_) => return Ok(RecoveryOutcome::NothingPending),
    };
    if (tx.source, tx.destination) != (Filesystem::Ext4, Filesystem::Btrfs) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported partition recovery route",
        ));
    }

    let partition = partition.into_writable()?;
    let mut backend = DeviceSnapshot::claim(&partition.file, tx, stage_ext4_partition, verify)?;
    let journal = Journal::new(&partition.file, partition.bytes, partition.id)?;
    // The backend also verifies the transaction before each write.
    let outcome = partition_transaction::recover(&journal, &mut backend)?;
    backend.close()?;
    Ok(outcome)
}

fn verify(destination: &Path) -> io::Result<()> {
    Filesystem::Btrfs.check(destination)
}
