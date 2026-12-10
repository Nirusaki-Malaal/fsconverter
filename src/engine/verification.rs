//! Content comparison policy scoped to the current conversion thread.

use std::cell::Cell;

thread_local! {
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

#[cfg(test)]
mod tests {
    use super::*;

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
