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
