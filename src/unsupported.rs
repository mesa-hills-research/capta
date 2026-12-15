//! On systems without a backend, both `devices` and `open` return `Unsupported`.

use crate::{Device, Error, ErrorKind, OnAudio, OnError, Opened, Options};

fn unsupported() -> Error {
    Error::new(
        ErrorKind::Unsupported,
        "Capta records only on Linux, macOS and Windows",
    )
}

pub(crate) fn devices() -> Result<Vec<Device>, Error> {
    Err(unsupported())
}

pub(crate) fn open(_: &Options, _: OnAudio, _: OnError) -> Result<Opened, Error> {
    Err(unsupported())
}

/// A placeholder for the stream type. `open` always fails on these systems.
pub(crate) struct Stream;
