use std::fmt;

/// The error category. Use it to handle the error or write your own message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    /// No microphone is available or none matches the requested name.
    NoDevice,
    /// No sound server is running or PipeWire is running without its PulseAudio service.
    NoServer,
    /// Another program has the device.
    Busy,
    /// The sound server or the system refused access to the microphone.
    PermissionDenied,
    /// The sound server disconnected or ended the recording. Unplugging the device can
    /// cause this.
    Disconnected,
    /// The sound server stopped answering or sending audio.
    Stalled,
    /// The system couldn't keep up and dropped audio. The recording has a gap. macOS and
    /// Windows report this error.
    Overrun,
    /// Capta couldn't read a response from the sound server.
    Protocol,
    /// The system doesn't support a requested option. One example is a network sound server.
    Unsupported,
    /// An operating system call failed.
    Io,
}

/// An error from opening or running a capture. It displays as a lowercase phrase you can
/// use in a sentence like "Couldn't open the microphone ({error})."
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    kind: ErrorKind,
    detail: String,
}

impl Error {
    pub(crate) fn new(kind: ErrorKind, detail: impl Into<String>) -> Self {
        Error {
            kind,
            detail: detail.into(),
        }
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for Error {}
