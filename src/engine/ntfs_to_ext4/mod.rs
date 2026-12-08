mod convert;
mod metadata;

pub(crate) use convert::stage_partition;
pub use convert::{convert, convert_as_owner, preflight};

use std::io;
use std::path::PathBuf;

pub const MIB: u64 = 1024 * 1024;

pub struct Options {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub size_mib: Option<u64>,
    pub label: Option<String>,
    pub user_mapping: Option<PathBuf>,
    pub verify_data: bool,
}

fn input_error(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
