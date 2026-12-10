//! On-partition transaction records for persistent snapshot conversion.
//!
//! The caller must hold exclusive access and prove that the source and target
//! filesystems end before the recovery space. This module only manages records
//! inside that space. Snapshot and merge operations are performed by the caller.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

use crate::adapters::Filesystem;

const BLOCK: usize = 4096;
pub(super) const CHUNK: u64 = BLOCK as u64;
const MAGIC: &[u8; 8] = b"FSCJNL02";
const STAGING: u8 = 1;
const MERGING: u8 = 2;
const COMPLETE: u8 = 3;
const READY: u8 = 4;

/// Three journal slots plus one isolated block for a destination trailer.
pub const JOURNAL_BYTES: u64 = 4 * CHUNK;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    partition_bytes: u64,
    filesystem_bytes: u64,
}

impl Layout {
    /// The snapshot store sits between the filesystem and the journal.
    pub fn new(partition_bytes: u64, filesystem_bytes: u64) -> io::Result<Self> {
        if partition_bytes % BLOCK as u64 != 0
            || filesystem_bytes % BLOCK as u64 != 0
            || filesystem_bytes == 0
            || partition_bytes.saturating_sub(filesystem_bytes) < JOURNAL_BYTES + 3 * CHUNK
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "partition requires aligned filesystem bounds and reserved snapshot space",
            ));
        }
        Ok(Self {
            partition_bytes,
            filesystem_bytes,
        })
    }

    pub fn snapshot_range(&self) -> std::ops::Range<u64> {
        self.filesystem_bytes..self.partition_bytes - JOURNAL_BYTES
    }

    /// Size of the filesystem that is being converted (excludes the tail).
    pub fn filesystem_bytes(&self) -> u64 {
        self.filesystem_bytes
    }

    /// Total device size including the recovery tail.
    pub fn partition_bytes(&self) -> u64 {
        self.partition_bytes
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transaction {
    /// The GPT partition UUID in canonical byte order.
    pub partition_id: [u8; 16],
    /// A unique random identifier for this conversion attempt.
    pub operation_id: [u8; 16],
    pub layout: Layout,
    pub source: Filesystem,
    pub destination: Filesystem,
}

impl Transaction {
    fn follows(self, completed: Self) -> bool {
        self.partition_id == completed.partition_id
            && self.operation_id != completed.operation_id
            && self.layout.partition_bytes == completed.layout.partition_bytes
            && self.source == completed.destination
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    Empty,
    /// The source was never merged. Staging can be discarded.
    Staging(Transaction),
    /// Only forward recovery is permitted after merge intent is durable.
    ResumeMerge(Transaction),
    Complete(Transaction),
}

pub struct Journal<'a> {
    file: &'a File,
    partition_bytes: u64,
    partition_id: [u8; 16],
}

impl<'a> Journal<'a> {
    /// The caller supplies the opened partition's verified size and GPT UUID.
    pub fn new(file: &'a File, partition_bytes: u64, partition_id: [u8; 16]) -> io::Result<Self> {
        if partition_bytes % BLOCK as u64 != 0
            || partition_bytes < JOURNAL_BYTES + 2 * BLOCK as u64
            || partition_id == [0; 16]
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid partition journal geometry or identity",
            ));
        }
        Ok(Self {
            file,
            partition_bytes,
            partition_id,
        })
    }

    /// Reads the journal without assuming that either filesystem can still be probed.
    pub fn inspect(&self) -> io::Result<Recovery> {
        let begin = self.read(STAGING)?;
        let merge = self.read(MERGING)?;
        let complete = self.read(COMPLETE)?;
        match (begin, merge, complete) {
            // READY is durable only after the snapshot has been verified and
            // flushed. It survives a torn write to the separate merge slot.
            (Slot::Valid(tx), Slot::Empty | Slot::Damaged | Slot::Foreign, Slot::Ready(ready))
                if tx == ready =>
            {
                Ok(Recovery::ResumeMerge(tx))
            }
            (Slot::Valid(tx), Slot::Valid(merge), Slot::Ready(ready))
                if tx == ready && (tx == merge || tx.follows(merge)) =>
            {
                Ok(Recovery::ResumeMerge(tx))
            }
            (
                Slot::Empty | Slot::Foreign,
                Slot::Empty | Slot::Foreign,
                Slot::Empty | Slot::Foreign,
            ) => Ok(Recovery::Empty),
            (Slot::Valid(tx), Slot::Empty, Slot::Empty | Slot::Damaged | Slot::Foreign) => {
                Ok(Recovery::Staging(tx))
            }
            (Slot::Valid(tx), Slot::Valid(prior), Slot::Damaged | Slot::Foreign)
                if tx.follows(prior) =>
            {
                Ok(Recovery::Staging(tx))
            }
            (Slot::Valid(tx), Slot::Valid(next), Slot::Empty | Slot::Damaged | Slot::Foreign)
                if tx == next =>
            {
                Ok(Recovery::ResumeMerge(tx))
            }
            (Slot::Valid(tx), Slot::Valid(next), Slot::Valid(last)) if tx == next && tx == last => {
                Ok(Recovery::Complete(tx))
            }
            // Keep the last verified completion while starting a new conversion.
            // An incomplete begin write or a discarded stage leaves the old
            // matching completion and merge records intact.
            (
                Slot::Empty | Slot::Damaged | Slot::Foreign,
                Slot::Valid(merge),
                Slot::Valid(last),
            ) if merge == last => Ok(Recovery::Complete(last)),
            (Slot::Valid(tx), Slot::Valid(merge), Slot::Valid(last))
                if merge == last && tx.follows(last) =>
            {
                Ok(Recovery::Staging(tx))
            }
            (Slot::Valid(tx), Slot::Valid(merge), Slot::Valid(last))
                if merge == tx && tx.follows(last) =>
            {
                Ok(Recovery::ResumeMerge(tx))
            }
            _ => Err(invalid(
                "partition journal is damaged or inconsistent; recovery state is uncertain",
            )),
        }
    }

    /// Persists start intent before the snapshot store is initialized.
    pub fn begin(&self, transaction: Transaction) -> io::Result<()> {
        self.check_identity(transaction)?;
        match self.inspect()? {
            Recovery::Empty => {
                // A prior filesystem can leave unused bytes in the tail after
                // shrinking. Prepare the unused slots before recording intent.
                for phase in [STAGING, MERGING, COMPLETE] {
                    if matches!(self.read(phase)?, Slot::Foreign) {
                        self.file.write_all_at(&[0; BLOCK], self.offset(phase))?;
                    }
                }
                self.file.sync_all()?;
            }
            Recovery::Complete(old) if transaction.follows(old) => {}
            _ => {
                return Err(invalid(
                    "partition already contains an incompatible conversion journal",
                ))
            }
        }
        self.write(STAGING, transaction)
    }

    /// Call after verifying and flushing the snapshot, before enabling merge.
    pub fn record_merge(&self, transaction: Transaction) -> io::Result<()> {
        if self.inspect()? != Recovery::Staging(transaction) {
            return Err(invalid("partition journal has no matching staging record"));
        }
        self.write(READY, transaction)?;
        self.write(MERGING, transaction)
    }

    pub(super) fn ensure_merge_record(&self, transaction: Transaction) -> io::Result<()> {
        if self.inspect()? != Recovery::ResumeMerge(transaction) {
            return Err(invalid("partition journal has no matching merge intent"));
        }
        match self.read(MERGING)? {
            Slot::Valid(tx) if tx == transaction => self.file.sync_all(),
            _ => self.write(MERGING, transaction),
        }
    }

    /// Call after the merge finishes and the destination has been flushed and checked.
    pub fn record_complete(&self, transaction: Transaction) -> io::Result<()> {
        if self.inspect()? != Recovery::ResumeMerge(transaction)
            || !matches!(self.read(MERGING)?, Slot::Valid(tx) if tx == transaction)
        {
            return Err(invalid("partition journal has no matching merge record"));
        }
        self.write(COMPLETE, transaction)
    }

    /// Clear staging intent only after discarding the unmerged snapshot.
    pub(super) fn clear_staging(&self, transaction: Transaction) -> io::Result<()> {
        if self.inspect()? != Recovery::Staging(transaction) {
            return Err(invalid("only a staging transaction can be discarded"));
        }
        if matches!(self.read(COMPLETE)?, Slot::Damaged | Slot::Foreign) {
            if let Slot::Valid(prior) = self.read(MERGING)? {
                self.write(COMPLETE, prior)?;
            } else {
                self.file.write_all_at(&[0; BLOCK], self.offset(COMPLETE))?;
                self.file.sync_all()?;
            }
        }
        self.file.write_all_at(&[0; BLOCK], self.offset(STAGING))?;
        self.file.sync_all()
    }

    fn offset(&self, phase: u8) -> u64 {
        let phase = if phase == READY { COMPLETE } else { phase };
        self.partition_bytes - JOURNAL_BYTES + u64::from(phase - 1) * BLOCK as u64
    }

    fn read(&self, phase: u8) -> io::Result<Slot> {
        let mut bytes = [0; BLOCK];
        self.file.read_exact_at(&mut bytes, self.offset(phase))?;
        if bytes == [0; BLOCK] {
            return Ok(Slot::Empty);
        }
        if phase == COMPLETE {
            if let Some(transaction) = decode(&bytes, READY) {
                self.check_identity(transaction)?;
                return Ok(Slot::Ready(transaction));
            }
        }
        let Some(transaction) = decode(&bytes, phase) else {
            let header = &bytes[..MAGIC.len()];
            let torn_marker = (1..MAGIC.len()).any(|length| {
                header[..length] == MAGIC[..length]
                    && header[length..].iter().all(|&byte| byte == 0)
            });
            if header.starts_with(b"FSCJNL") || torn_marker || bytes[16..32] == self.partition_id {
                return Ok(Slot::Damaged);
            }
            return Ok(Slot::Foreign);
        };
        self.check_identity(transaction)?;
        Ok(Slot::Valid(transaction))
    }

    fn check_identity(&self, transaction: Transaction) -> io::Result<()> {
        if transaction.partition_id != self.partition_id
            || transaction.layout.partition_bytes != self.partition_bytes
            || transaction.operation_id == [0; 16]
            || transaction.source == transaction.destination
        {
            return Err(invalid(
                "partition journal identity or conversion route does not match",
            ));
        }
        Ok(())
    }

    fn write(&self, phase: u8, transaction: Transaction) -> io::Result<()> {
        self.check_identity(transaction)?;
        self.file
            .write_all_at(&encode(phase, transaction), self.offset(phase))?;
        self.file.sync_all()
    }
}

enum Slot {
    Empty,
    Foreign,
    Valid(Transaction),
    Ready(Transaction),
    Damaged,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn encode(phase: u8, tx: Transaction) -> [u8; BLOCK] {
    let mut bytes = [0; BLOCK];
    bytes[..8].copy_from_slice(MAGIC);
    bytes[8] = phase;
    bytes[9] = filesystem_code(tx.source);
    bytes[10] = filesystem_code(tx.destination);
    bytes[16..32].copy_from_slice(&tx.partition_id);
    bytes[32..48].copy_from_slice(&tx.operation_id);
    bytes[48..56].copy_from_slice(&tx.layout.partition_bytes.to_le_bytes());
    bytes[56..64].copy_from_slice(&tx.layout.filesystem_bytes.to_le_bytes());
    // The trailer crosses later logical sectors. Validation covers the full record.
    let crc = checksum(&bytes[..BLOCK - 4]);
    bytes[BLOCK - 4..].copy_from_slice(&crc.to_le_bytes());
    bytes
}

fn decode(bytes: &[u8; BLOCK], phase: u8) -> Option<Transaction> {
    if &bytes[..8] != MAGIC
        || bytes[8] != phase
        || bytes[11..16]
            .iter()
            .chain(&bytes[64..BLOCK - 4])
            .any(|&byte| byte != 0)
        || checksum(&bytes[..BLOCK - 4]) != u32::from_le_bytes(bytes[BLOCK - 4..].try_into().ok()?)
    {
        return None;
    }
    Some(Transaction {
        partition_id: bytes[16..32].try_into().ok()?,
        operation_id: bytes[32..48].try_into().ok()?,
        layout: Layout::new(
            u64::from_le_bytes(bytes[48..56].try_into().ok()?),
            u64::from_le_bytes(bytes[56..64].try_into().ok()?),
        )
        .ok()?,
        source: filesystem(bytes[9])?,
        destination: filesystem(bytes[10])?,
    })
}

fn filesystem_code(value: Filesystem) -> u8 {
    match value {
        Filesystem::Ext4 => 1,
        Filesystem::Ntfs => 2,
        Filesystem::Btrfs => 3,
    }
}

fn filesystem(code: u8) -> Option<Filesystem> {
    match code {
        1 => Some(Filesystem::Ext4),
        2 => Some(Filesystem::Ntfs),
        3 => Some(Filesystem::Btrfs),
        _ => None,
    }
}

pub(super) fn checksum(bytes: &[u8]) -> u32 {
    // CRC-32/ISO-HDLC, used to detect torn or damaged records.
    const TABLE: [u32; 256] = {
        let mut result = [0; 256];
        let mut index = 0;
        while index < 256 {
            let mut crc = index as u32;
            let mut bit = 0;
            while bit < 8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
                bit += 1;
            }
            result[index] = crc;
            index += 1;
        }
        result
    };
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc = (crc >> 8) ^ TABLE[((crc as u8) ^ byte) as usize];
    }
    !crc
}

/// Inspect a partition's recovery record even if it has no recognizable filesystem.
pub fn inspect_partition(path: &std::path::Path) -> io::Result<Recovery> {
    let partition = super::block::Partition::open(path)?;
    Journal::new(&partition.file, partition.bytes, partition.id)?.inspect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (File, Transaction) {
        let file = tempfile::tempfile().unwrap();
        let tx = Transaction {
            partition_id: [1; 16],
            operation_id: [2; 16],
            layout: Layout::new(32 * 4096, 16 * 4096).unwrap(),
            source: Filesystem::Ext4,
            destination: Filesystem::Btrfs,
        };
        file.set_len(tx.layout.partition_bytes).unwrap();
        (file, tx)
    }

    fn reopen(file: &File, tx: Transaction) -> Journal<'_> {
        Journal::new(file, tx.layout.partition_bytes, tx.partition_id).unwrap()
    }

    #[test]
    fn durable_phases_and_identity() {
        let (file, tx) = fixture();
        let journal = reopen(&file, tx);
        assert_eq!(journal.inspect().unwrap(), Recovery::Empty);
        assert!(journal.record_complete(tx).is_err());
        journal.begin(tx).unwrap();
        assert_eq!(reopen(&file, tx).inspect().unwrap(), Recovery::Staging(tx));
        assert!(journal.begin(tx).is_err());
        assert!(journal
            .record_merge(Transaction {
                operation_id: [3; 16],
                ..tx
            })
            .is_err());
        journal.record_merge(tx).unwrap();
        assert_eq!(
            reopen(&file, tx).inspect().unwrap(),
            Recovery::ResumeMerge(tx)
        );
        journal.record_complete(tx).unwrap();
        assert_eq!(reopen(&file, tx).inspect().unwrap(), Recovery::Complete(tx));
        assert!(reopen(
            &file,
            Transaction {
                partition_id: [3; 16],
                ..tx
            }
        )
        .inspect()
        .is_err());
    }

    #[test]
    fn torn_records_cannot_suggest_discarding_a_partial_merge() {
        for cut in (1..BLOCK).step_by(511) {
            let (file, tx) = fixture();
            let journal = reopen(&file, tx);
            journal.begin(tx).unwrap();
            file.write_all_at(&encode(MERGING, tx)[..cut], journal.offset(MERGING))
                .unwrap();
            assert!(journal.inspect().is_err(), "cut at {cut}");
        }
        let (file, tx) = fixture();
        let journal = reopen(&file, tx);
        journal.begin(tx).unwrap();
        journal.record_merge(tx).unwrap();
        file.write_all_at(&encode(COMPLETE, tx)[..512], journal.offset(COMPLETE))
            .unwrap();
        assert_eq!(journal.inspect().unwrap(), Recovery::ResumeMerge(tx));
        journal.record_complete(tx).unwrap();
        assert_eq!(journal.inspect().unwrap(), Recovery::Complete(tx));
    }

    #[test]
    fn redundant_merge_intent_recovers_torn_writes_for_first_and_later_conversions() {
        for follows_prior in [false, true] {
            for cut in [1, 9, 64, 512, BLOCK - 4] {
                let (file, prior) = fixture();
                let journal = reopen(&file, prior);
                let tx = if follows_prior {
                    journal.begin(prior).unwrap();
                    journal.record_merge(prior).unwrap();
                    journal.record_complete(prior).unwrap();
                    Transaction {
                        operation_id: [3; 16],
                        layout: Layout::new(prior.layout.partition_bytes, 20 * CHUNK).unwrap(),
                        source: prior.destination,
                        destination: prior.source,
                        ..prior
                    }
                } else {
                    prior
                };
                journal.begin(tx).unwrap();
                file.write_all_at(&encode(READY, tx)[..cut], journal.offset(READY))
                    .unwrap();
                assert_eq!(journal.inspect().unwrap(), Recovery::Staging(tx));
                journal.clear_staging(tx).unwrap();
                assert_eq!(
                    journal.inspect().unwrap(),
                    if follows_prior {
                        Recovery::Complete(prior)
                    } else {
                        Recovery::Empty
                    }
                );

                journal.begin(tx).unwrap();
                journal.write(READY, tx).unwrap();
                file.write_all_at(&encode(MERGING, tx)[..cut], journal.offset(MERGING))
                    .unwrap();
                assert_eq!(journal.inspect().unwrap(), Recovery::ResumeMerge(tx));
                journal.ensure_merge_record(tx).unwrap();
                file.write_all_at(&encode(COMPLETE, tx)[..cut], journal.offset(COMPLETE))
                    .unwrap();
                assert_eq!(journal.inspect().unwrap(), Recovery::ResumeMerge(tx));
                journal.record_complete(tx).unwrap();
                assert_eq!(journal.inspect().unwrap(), Recovery::Complete(tx));
            }
        }
    }

    #[test]
    fn journal_never_writes_into_the_snapshot_store() {
        let (file, tx) = fixture();
        let snapshot_range = tx.layout.snapshot_range();
        let data = vec![0x42; snapshot_range.end as usize];
        file.write_all_at(&data, 0).unwrap();
        let journal = reopen(&file, tx);
        journal.begin(tx).unwrap();
        journal.record_merge(tx).unwrap();
        journal.record_complete(tx).unwrap();
        let mut read = vec![0; data.len()];
        file.read_exact_at(&mut read, 0).unwrap();
        assert_eq!(read, data);
        assert!(Layout::new(16 * 4096, 16 * 4096 - JOURNAL_BYTES).is_err());
        assert_eq!(checksum(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn next_conversion_preserves_previous_completion_until_the_new_merge_is_durable() {
        let (file, prior) = fixture();
        let journal = reopen(&file, prior);
        journal.begin(prior).unwrap();
        journal.record_merge(prior).unwrap();
        journal.record_complete(prior).unwrap();
        let next = Transaction {
            operation_id: [3; 16],
            source: prior.destination,
            destination: prior.source,
            ..prior
        };
        assert!(journal.begin(prior).is_err());
        file.write_all_at(&encode(STAGING, next)[..512], journal.offset(STAGING))
            .unwrap();
        assert_eq!(journal.inspect().unwrap(), Recovery::Complete(prior));
        journal.begin(next).unwrap();
        assert_eq!(journal.inspect().unwrap(), Recovery::Staging(next));
        journal.clear_staging(next).unwrap();
        assert_eq!(journal.inspect().unwrap(), Recovery::Complete(prior));

        journal.begin(next).unwrap();
        file.write_all_at(&encode(MERGING, next)[..512], journal.offset(MERGING))
            .unwrap();
        assert!(journal.inspect().is_err());
        file.write_all_at(&encode(MERGING, next), journal.offset(MERGING))
            .unwrap();
        assert_eq!(journal.inspect().unwrap(), Recovery::ResumeMerge(next));
        file.write_all_at(&encode(COMPLETE, next)[..512], journal.offset(COMPLETE))
            .unwrap();
        assert_eq!(journal.inspect().unwrap(), Recovery::ResumeMerge(next));
        journal.record_complete(next).unwrap();
        assert_eq!(journal.inspect().unwrap(), Recovery::Complete(next));
    }

    #[test]
    fn unused_tail_can_hold_leftover_data_after_a_filesystem_shrink() {
        let (file, tx) = fixture();
        let journal = reopen(&file, tx);
        for phase in [STAGING, MERGING, COMPLETE] {
            file.write_all_at(&[0xa5; BLOCK], journal.offset(phase))
                .unwrap();
        }
        assert_eq!(journal.inspect().unwrap(), Recovery::Empty);
        journal.begin(tx).unwrap();
        assert_eq!(journal.inspect().unwrap(), Recovery::Staging(tx));
        journal.record_merge(tx).unwrap();
        journal.record_complete(tx).unwrap();
        assert_eq!(journal.inspect().unwrap(), Recovery::Complete(tx));
    }
}
