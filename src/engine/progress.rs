//! Optional progress messages for the desktop worker.

use std::cell::Cell;

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
}

pub fn enable() {
    ENABLED.set(true);
}

#[derive(Clone, Copy)]
pub(crate) enum Stage {
    Check,
    Prepare,
    Convert,
    Verify,
    Publish,
}

pub(crate) fn report(stage: Stage) {
    if ENABLED.get() {
        let name = match stage {
            Stage::Check => "check",
            Stage::Prepare => "prepare",
            Stage::Convert => "convert",
            Stage::Verify => "verify",
            Stage::Publish => "publish",
        };
        eprintln!("FSCONVERTER_STAGE {name}");
    }
}

/// Real operation counts for the GUI's per-stage progress and verbose log.
pub(crate) fn work(done: u64, total: u64, description: &str) {
    if total != 0 && done <= total && ENABLED.get() {
        eprintln!("FSCONVERTER_PROGRESS {done} {total} {description}");
    }
}

pub(crate) fn command(command: &std::process::Command) {
    if ENABLED.get() {
        println!(
            "Running {:?} {:?}",
            command.get_program(),
            command.get_args().collect::<Vec<_>>()
        );
    }
}
