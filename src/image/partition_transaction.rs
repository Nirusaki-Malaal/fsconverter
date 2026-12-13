//! Order the durable steps shared by direct partition conversion routes.

use std::io;

use crate::engine::progress::{report, Stage};

use super::partition_journal::{Journal, Recovery, Transaction};

/// The caller retains exclusive control of the target throughout each operation.
/// Backends must use only the filesystem and snapshot ranges recorded in the journal.
pub trait SnapshotBackend {
    /// Build and verify the result in the snapshot, then flush the snapshot store.
    /// The source filesystem must remain untouched.
    fn stage_verified(&mut self, transaction: Transaction) -> io::Result<()>;

    /// Start or resume a persistent merge and wait for all pending writes to finish.
    /// A merge that has already finished must also be accepted on retry.
    fn merge(&mut self, transaction: Transaction) -> io::Result<()>;

    /// Flush and verify the destination through the original partition.
    fn verify_destination(&mut self, transaction: Transaction) -> io::Result<()>;

    /// Drop any partial staging. This must be safe to retry after interruption.
    fn discard_staging(&mut self, transaction: Transaction) -> io::Result<()>;

    /// Retire recovery storage only after completion is durably recorded.
    fn finalize(&mut self, _transaction: Transaction) -> io::Result<()> {
        Ok(())
    }
}

/// Begin a transaction after the backend has validated the device and reserved space.
pub fn convert(
    journal: &Journal<'_>,
    backend: &mut impl SnapshotBackend,
    transaction: Transaction,
) -> io::Result<()> {
    journal.begin(transaction)?;
    report(Stage::Convert);
    backend.stage_verified(transaction)?;
    journal.record_merge(transaction)?;
    finish_merge(journal, backend, transaction)
}

#[derive(Debug, PartialEq, Eq)]
pub enum RecoveryOutcome {
    NothingPending,
    StagingDiscarded,
    MergeCompleted,
}

/// Resolve the last durable phase without relying on the partition's filesystem signature.
pub fn recover(
    journal: &Journal<'_>,
    backend: &mut impl SnapshotBackend,
) -> io::Result<RecoveryOutcome> {
    match journal.inspect()? {
        Recovery::Empty | Recovery::Complete(_) => Ok(RecoveryOutcome::NothingPending),
        Recovery::Staging(transaction) => {
            backend.discard_staging(transaction)?;
            journal.clear_staging(transaction)?;
            Ok(RecoveryOutcome::StagingDiscarded)
        }
        Recovery::ResumeMerge(transaction) => {
            journal.ensure_merge_record(transaction)?;
            finish_merge(journal, backend, transaction)?;
            Ok(RecoveryOutcome::MergeCompleted)
        }
    }
}

fn finish_merge(
    journal: &Journal<'_>,
    backend: &mut impl SnapshotBackend,
    transaction: Transaction,
) -> io::Result<()> {
    report(Stage::Publish);
    backend.merge(transaction)?;
    backend.verify_destination(transaction)?;
    if std::env::var_os("FSCONVERTER_TEST_ABORT_AFTER_VERIFY").is_some() {
        return Err(io::Error::other(
            "simulated interruption after destination verification",
        ));
    }
    journal.record_complete(transaction)?;
    if std::env::var_os("FSCONVERTER_TEST_ABORT_AFTER_COMMIT").is_some() {
        return Err(io::Error::other(
            "simulated interruption after durable completion",
        ));
    }
    backend.finalize(transaction)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::Filesystem;
    use crate::image::partition_journal::Layout;
    use std::fs::File;

    const SIZE: u64 = 128 * 1024;
    const PARTITION_ID: [u8; 16] = [1; 16];

    struct Backend<'a> {
        journal: &'a Journal<'a>,
        calls: Vec<&'static str>,
        fail: Option<&'static str>,
    }

    impl Backend<'_> {
        fn check(&mut self, step: &'static str, recovery: Recovery) -> io::Result<()> {
            self.calls.push(step);
            assert_eq!(self.journal.inspect()?, recovery);
            if self.fail == Some(step) {
                return Err(io::Error::other("simulated interruption"));
            }
            Ok(())
        }
    }

    impl SnapshotBackend for Backend<'_> {
        fn stage_verified(&mut self, tx: Transaction) -> io::Result<()> {
            self.check("stage", Recovery::Staging(tx))
        }

        fn merge(&mut self, tx: Transaction) -> io::Result<()> {
            self.check("merge", Recovery::ResumeMerge(tx))
        }

        fn verify_destination(&mut self, tx: Transaction) -> io::Result<()> {
            self.check("verify", Recovery::ResumeMerge(tx))
        }

        fn discard_staging(&mut self, tx: Transaction) -> io::Result<()> {
            self.check("discard", Recovery::Staging(tx))
        }
    }

    fn fixture() -> (File, Transaction) {
        let file = tempfile::tempfile().unwrap();
        file.set_len(SIZE).unwrap();
        let transaction = Transaction {
            partition_id: PARTITION_ID,
            operation_id: [2; 16],
            layout: Layout::new(SIZE, SIZE / 2).unwrap(),
            source: Filesystem::Ext4,
            destination: Filesystem::Btrfs,
        };
        (file, transaction)
    }

    #[test]
    fn cleanup_observes_durable_completion_and_can_fail_without_losing_it() {
        struct Probe<'a> {
            journal: &'a Journal<'a>,
            finalized: bool,
        }
        impl SnapshotBackend for Probe<'_> {
            fn stage_verified(&mut self, _: Transaction) -> io::Result<()> {
                Ok(())
            }
            fn merge(&mut self, _: Transaction) -> io::Result<()> {
                Ok(())
            }
            fn verify_destination(&mut self, tx: Transaction) -> io::Result<()> {
                assert_eq!(self.journal.inspect()?, Recovery::ResumeMerge(tx));
                Ok(())
            }
            fn discard_staging(&mut self, _: Transaction) -> io::Result<()> {
                Ok(())
            }
            fn finalize(&mut self, tx: Transaction) -> io::Result<()> {
                assert_eq!(self.journal.inspect()?, Recovery::Complete(tx));
                self.finalized = true;
                Err(io::Error::other("interrupted cleanup"))
            }
        }
        let (file, tx) = fixture();
        let journal = Journal::new(&file, SIZE, PARTITION_ID).unwrap();
        let mut probe = Probe {
            journal: &journal,
            finalized: false,
        };
        assert!(convert(&journal, &mut probe, tx).is_err());
        assert!(probe.finalized);
        assert_eq!(journal.inspect().unwrap(), Recovery::Complete(tx));
        assert_eq!(
            recover(&journal, &mut probe).unwrap(),
            RecoveryOutcome::NothingPending
        );
    }

    #[test]
    fn interruption_replays_only_the_recorded_phase() {
        for step in ["stage", "merge", "verify"] {
            let (file, tx) = fixture();
            let journal = Journal::new(&file, SIZE, PARTITION_ID).unwrap();
            let mut backend = Backend {
                journal: &journal,
                calls: Vec::new(),
                fail: Some(step),
            };
            assert!(convert(&journal, &mut backend, tx).is_err());
            assert_eq!(backend.calls.last(), Some(&step));

            let reopened = Journal::new(&file, SIZE, PARTITION_ID).unwrap();
            let mut backend = Backend {
                journal: &reopened,
                calls: Vec::new(),
                fail: None,
            };
            let outcome = recover(&reopened, &mut backend).unwrap();
            if step == "stage" {
                assert_eq!(outcome, RecoveryOutcome::StagingDiscarded);
                assert_eq!(backend.calls, ["discard"]);
                assert_eq!(reopened.inspect().unwrap(), Recovery::Empty);
            } else {
                assert_eq!(outcome, RecoveryOutcome::MergeCompleted);
                assert_eq!(backend.calls, ["merge", "verify"]);
                assert_eq!(reopened.inspect().unwrap(), Recovery::Complete(tx));
            }
            assert_eq!(
                recover(&reopened, &mut backend).unwrap(),
                RecoveryOutcome::NothingPending
            );
        }
    }

    #[test]
    fn unreadable_merge_intent_never_calls_the_backend() {
        use std::os::unix::fs::FileExt;

        let (file, tx) = fixture();
        let journal = Journal::new(&file, SIZE, PARTITION_ID).unwrap();
        journal.begin(tx).unwrap();
        // Simulate a torn write in the middle of the three journal slots.
        let merge_slot = SIZE - super::super::partition_journal::JOURNAL_BYTES + 4096;
        file.write_all_at(b"FSCJNL02\x02", merge_slot).unwrap();

        let mut backend = Backend {
            journal: &journal,
            calls: Vec::new(),
            fail: None,
        };
        assert_eq!(
            recover(&journal, &mut backend).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(backend.calls.is_empty());
    }

    #[test]
    fn interrupted_discard_keeps_the_record_for_retry() {
        let (file, tx) = fixture();
        let journal = Journal::new(&file, SIZE, PARTITION_ID).unwrap();
        journal.begin(tx).unwrap();
        let mut backend = Backend {
            journal: &journal,
            calls: Vec::new(),
            fail: Some("discard"),
        };
        assert!(recover(&journal, &mut backend).is_err());
        assert_eq!(journal.inspect().unwrap(), Recovery::Staging(tx));
        backend.fail = None;
        assert_eq!(
            recover(&journal, &mut backend).unwrap(),
            RecoveryOutcome::StagingDiscarded
        );
        assert_eq!(backend.calls, ["discard", "discard"]);
    }
}
