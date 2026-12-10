//! Selective payload rewriting is opt-in and scoped to a conversion thread.
use std::cell::Cell;
thread_local! { static ENABLED: Cell<bool> = const { Cell::new(false) }; }
pub fn enabled() -> bool {
    ENABLED.get()
}
pub fn with_rewriting<T>(enabled: bool, operation: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            ENABLED.set(self.0);
        }
    }
    let _restore = Restore(ENABLED.replace(enabled));
    operation()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rewriting_is_opt_in_scoped_and_thread_local() {
        assert!(!enabled());
        with_rewriting(true, || {
            assert!(enabled());
            assert!(!std::thread::spawn(enabled).join().unwrap());
            with_rewriting(false, || assert!(!enabled()));
            assert!(enabled());
        });
        assert!(!enabled());
        let _ = std::panic::catch_unwind(|| with_rewriting(true, || panic!("failure")));
        assert!(!enabled());
    }
}
