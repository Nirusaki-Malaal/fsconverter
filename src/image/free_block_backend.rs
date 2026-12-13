//! Stage a conversion as redo records in blocks that are free in both layouts.
//!
//! This is the free-block alternative to the tail device-mapper snapshot. It
//! reuses the same `SnapshotBackend` transaction phases: staging writes only to
//! common free space plus a fixed locator in the reserved tail, publication
//! replays the records into their destination blocks, and verification retires
//! the locator. Compatible payload stays in place; mixed-mode rewritten blocks
//! are included in the same durable records.

use std::fs::File;
use std::io;
use std::path::Path;

use super::staged_metadata::StagedTemplate;

use super::bitmap::BitSet;
use super::block::Partition;
use super::metadata_replay::{self, Geometry, MetadataSource, Ready};
use super::partition_journal::{Transaction, CHUNK};
use super::partition_snapshot::SourceView;
use super::partition_transaction::SnapshotBackend;

/// The locator sits this many blocks before the partition end. The journal
/// occupies the final four blocks, so the two never overlap.
const ANCHOR_FROM_END: u64 = 5;

pub(crate) struct ReplayBackend<Stage, Verify> {
    partition: File,
    _claim: File,
    view: SourceView,
    transaction: Transaction,
    geometry: Geometry,
    stage: Stage,
    verify: Verify,
    staged: Option<StagedTemplate>,
    ready: Option<Ready>,
}

impl<Stage, Verify> ReplayBackend<Stage, Verify>
where
    Stage: FnMut(&Path, &Path) -> io::Result<StagedTemplate>,
    Verify: FnMut(&Path) -> io::Result<()>,
{
    /// The partition must be validated and offline. Independent source views
    /// allow native readers to mount without claiming each other's device.
    pub fn claim(
        partition: &Partition,
        transaction: Transaction,
        recovering: bool,
        stage: Stage,
        verify: Verify,
    ) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let claim =
            File::open(super::block::sysfs_path(partition.file.metadata()?.rdev())?.join("dev"))?;
        claim.try_lock()?;
        if !recovering {
            let checked = super::partition_preflight::check_free_block_partition(
                partition,
                transaction.source,
                transaction.destination,
            )?;
            if checked != transaction.layout {
                return Err(invalid(
                    "filesystem geometry changed before taking the conversion lock",
                ));
            }
            if has_anchor(partition)? {
                clear_anchor(partition)?;
            }
        }
        let bytes = partition.bytes;
        let filesystem_bytes = transaction.layout.filesystem_bytes();
        if filesystem_bytes == 0 || filesystem_bytes % CHUNK != 0 || filesystem_bytes >= bytes {
            return Err(invalid(
                "free-block staging requires a filesystem smaller than its partition",
            ));
        }
        let partition_blocks = bytes / CHUNK;
        let filesystem_blocks = filesystem_bytes / CHUNK;
        if partition_blocks < ANCHOR_FROM_END + 2 {
            return Err(invalid("partition is too small for a free-block anchor"));
        }
        let anchor_block = partition_blocks - ANCHOR_FROM_END;
        if anchor_block <= filesystem_blocks + 1 {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "free-block staging needs a reserved tail of at least five blocks",
            ));
        }
        let geometry = Geometry {
            partition_blocks,
            anchor_block,
            partition_id: transaction.partition_id,
        };
        let partition = partition.file.try_clone()?;
        let name =
            transaction
                .operation_id
                .iter()
                .fold(String::from("fsconverter"), |mut name, byte| {
                    use std::fmt::Write;
                    write!(name, "{byte:02x}").expect("writing to a String cannot fail");
                    name
                });
        let view = SourceView::open(name, &partition, filesystem_bytes)?;
        let ready = metadata_replay::open(&partition, geometry)?;
        Ok(Self {
            partition,
            _claim: claim,
            view,
            transaction,
            geometry,
            stage,
            verify,
            staged: None,
            ready,
        })
    }

    fn check(&self, transaction: Transaction) -> io::Result<()> {
        if transaction != self.transaction {
            return Err(invalid(
                "free-block backend belongs to a different conversion",
            ));
        }
        Ok(())
    }
}

impl<Stage, Verify> SnapshotBackend for ReplayBackend<Stage, Verify>
where
    Stage: FnMut(&Path, &Path) -> io::Result<StagedTemplate>,
    Verify: FnMut(&Path) -> io::Result<()>,
{
    fn stage_verified(&mut self, transaction: Transaction) -> io::Result<()> {
        self.check(transaction)?;
        if self.ready.is_some() {
            return Err(invalid("free-block staging already exists"));
        }
        let staged = (self.stage)(self.view.mount_path(), self.view.read_path())?;
        let filesystem_blocks = staged.payload.len();
        if filesystem_blocks == 0 || staged.size != filesystem_blocks * CHUNK {
            return Err(invalid("staged metadata template is not block aligned"));
        }
        if filesystem_blocks >= self.geometry.anchor_block {
            return Err(invalid("metadata anchor overlaps the filesystem"));
        }
        if staged.destination_free.len() != filesystem_blocks
            || staged.source_free.len() != filesystem_blocks
        {
            return Err(invalid("staged metadata maps have the wrong length"));
        }
        // Records may only use blocks outside the filesystem's tail, so the
        // bitsets are widened to the whole partition with the tail marked used.
        let source_free = extend(&staged.source_free, self.geometry.partition_blocks);
        let destination_free = extend(&staged.destination_free, self.geometry.partition_blocks);
        let protected = extend(&staged.protected, self.geometry.partition_blocks);
        crate::engine::progress::report(crate::engine::progress::Stage::Verify);
        println!(
            "Allocating durable recovery data from common free blocks: {} verified changes.",
            staged.changes.len()
        );
        let image = File::open(&staged.path)?;
        let ready = metadata_replay::prepare(
            &self.partition,
            self.geometry,
            MetadataSource {
                image: &image,
                changes: &staged.changes,
                source_free: &source_free,
                destination_free: &destination_free,
                protected_files: &protected,
            },
        )?;
        self.staged = Some(staged);
        self.ready = Some(ready);
        if std::env::var_os("FSCONVERTER_TEST_ABORT_AFTER_STAGE").is_some() {
            return Err(io::Error::other("simulated interruption after staging"));
        }
        Ok(())
    }

    fn merge(&mut self, transaction: Transaction) -> io::Result<()> {
        self.check(transaction)?;
        if std::env::var_os("FSCONVERTER_TEST_ABORT_BEFORE_REPLAY").is_some() {
            return Err(io::Error::other("simulated interruption before replay"));
        }
        self.ready
            .as_ref()
            .ok_or_else(|| invalid("free-block staging is missing"))?
            .replay(&self.partition)
    }

    fn verify_destination(&mut self, transaction: Transaction) -> io::Result<()> {
        self.check(transaction)?;
        (self.verify)(self.view.mount_path())
    }

    fn finalize(&mut self, transaction: Transaction) -> io::Result<()> {
        self.check(transaction)?;
        self.ready
            .as_ref()
            .ok_or_else(|| invalid("free-block staging is missing"))?
            .retire_after_verification(&self.partition, || {
                let journal = super::partition_journal::Journal::new(
                    &self.partition,
                    self.geometry.partition_blocks * CHUNK,
                    self.geometry.partition_id,
                )?;
                if journal.inspect()? != super::partition_journal::Recovery::Complete(transaction) {
                    return Err(invalid(
                        "recovery data cannot be retired before durable completion",
                    ));
                }
                Ok(())
            })
    }

    fn discard_staging(&mut self, transaction: Transaction) -> io::Result<()> {
        self.check(transaction)?;
        self.staged = None;
        self.ready = None;
        metadata_replay::discard(&self.partition, self.geometry)
    }
}

/// Geometry used by recovery. The anchor is always the fifth block from the
/// end, so it is discoverable from the partition size alone.
pub(crate) fn anchor_geometry(partition: &Partition) -> io::Result<Geometry> {
    let partition_blocks = partition.bytes / CHUNK;
    if partition_blocks < ANCHOR_FROM_END + 1 {
        return Err(invalid("partition is too small for a free-block anchor"));
    }
    Ok(Geometry {
        partition_blocks,
        anchor_block: partition_blocks - ANCHOR_FROM_END,
        partition_id: partition.id,
    })
}

/// Whether an interrupted free-block staging locator is present. A tail-based
/// conversion leaves no matching locator, so recovery falls back to the
/// device-mapper backend.
pub(crate) fn has_anchor(partition: &Partition) -> io::Result<bool> {
    let geometry = anchor_geometry(partition)?;
    metadata_replay::open(&partition.file, geometry).map(|ready| ready.is_some())
}

/// Drop a stale locator left by a finished conversion so the next staging can
/// claim it. Only called after the journal proves no conversion is pending.
pub(crate) fn clear_anchor(partition: &Partition) -> io::Result<()> {
    let geometry = anchor_geometry(partition)?;
    metadata_replay::discard(&partition.file, geometry)
}

/// Copy set ranges into a wider bitset. Tail bits stay clear so the redo store
/// never selects the reserved region.
fn extend(bits: &BitSet, len: u64) -> BitSet {
    let mut out = BitSet::new(len);
    for range in bits.set_ranges() {
        out.set_range(range.start, range.end - range.start);
    }
    out
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
