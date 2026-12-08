mod convert;
mod metadata;

pub(crate) use convert::stage_partition;

use std::io;

fn input_error(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
