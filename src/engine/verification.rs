//! Content comparison policy scoped to the current conversion thread.

use std::cell::Cell;

thread_local! {
    static BTRFS_DATA: Cell<bool> = const { Cell::new(true) };
    static CONTENT: Cell<bool> = const { Cell::new(true) };
}

pub fn content_enabled() -> bool {
    CONTENT.get()
}

/// Filesystem structure and protected-block checks run independently.
pub fn with_content_verification<T>(enabled: bool, operation: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            CONTENT.set(self.0);
        }
    }
    let _restore = Restore(CONTENT.replace(enabled));
    operation()
}

/// Destination policy, separate from whether conversion reads file contents.
/// Keep the guard alive only for the current conversion. Metadata checksums
/// and the durable recovery protocol are independent of this file-data flag.
#[must_use]
pub struct BtrfsDataPolicy(bool);
impl Drop for BtrfsDataPolicy {
    fn drop(&mut self) {
        BTRFS_DATA.set(self.0);
    }
}
pub fn btrfs_data_policy(enabled: bool) -> BtrfsDataPolicy {
    BtrfsDataPolicy(BTRFS_DATA.replace(enabled))
}
pub(crate) fn btrfs_data_checksums_enabled() -> bool {
    BTRFS_DATA.get()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn btrfs_policy_does_not_change_verification_or_leak() {
        assert!(btrfs_data_checksums_enabled());
        {
            let _policy = btrfs_data_policy(false);
            assert!(!btrfs_data_checksums_enabled());
            assert!(content_enabled());
            assert!(std::thread::spawn(btrfs_data_checksums_enabled)
                .join()
                .unwrap());
            {
                let _nested = btrfs_data_policy(true);
                assert!(btrfs_data_checksums_enabled());
            }
            assert!(!btrfs_data_checksums_enabled());
        }
        assert!(btrfs_data_checksums_enabled());
        let _ = std::panic::catch_unwind(|| {
            let _policy = btrfs_data_policy(false);
            panic!("interrupted");
        });
        assert!(btrfs_data_checksums_enabled());
    }

    #[test]
    fn policy_is_scoped_and_does_not_leak_to_other_threads() {
        assert!(content_enabled());
        with_content_verification(false, || {
            assert!(!content_enabled());
            assert!(std::thread::spawn(content_enabled).join().unwrap());
            with_content_verification(true, || assert!(content_enabled()));
            assert!(!content_enabled());
        });
        assert!(content_enabled());
        let _ = std::panic::catch_unwind(|| {
            with_content_verification(false, || panic!("interrupted conversion"));
        });
        assert!(content_enabled());
    }
}
