//! Microphone capture in pure Rust.
//!
//! Capta needs no C library or system development package. On Linux it uses the PulseAudio
//! native protocol over a Unix socket. Both PulseAudio and PipeWire (through pipewire-pulse)
//! support this protocol. Capta calls the system libraries directly on Windows (WASAPI) and
//! macOS (Core Audio).
//!
//! The system mixes the input channels down to mono and resamples the audio to the requested
//! rate. If Windows or macOS rejects that rate, Capta tries the device's own rate instead.
//!
//! ```no_run
//! let options = capta::Options { sample_rate: 16_000, ..capta::Options::default() };
//! let capture = capta::open(
//!     &options,
//!     |samples, rate| println!("{} samples at {rate} Hz", samples.len()),
//!     |error| eprintln!("The microphone stopped ({error})."),
//! )?;
//! std::thread::sleep(std::time::Duration::from_secs(5));
//! drop(capture);
//! # Ok::<(), capta::Error>(())
//! ```
//!
//! Each capture runs on its own thread. The thread calls `on_audio` with mono `f32` samples
//! and their sample rate. Pass the samples on and return promptly. If the callback blocks for
//! seconds, the system drops audio.

#![cfg_attr(target_os = "linux", forbid(unsafe_code))]

mod error;
#[cfg_attr(
    not(any(target_os = "linux", target_os = "windows", target_os = "macos")),
    allow(dead_code)
)]
mod startup;

#[cfg(any(test, target_os = "windows", target_os = "macos"))]
#[cfg_attr(target_os = "linux", allow(dead_code))]
mod native;

#[cfg(target_os = "linux")]
mod pulse;
#[cfg(target_os = "linux")]
use pulse as backend;

#[cfg(target_os = "windows")]
mod wasapi;
#[cfg(target_os = "windows")]
use wasapi as backend;

#[cfg(target_os = "macos")]
mod coreaudio;
#[cfg(target_os = "macos")]
use coreaudio as backend;

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
mod unsupported;
#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
use unsupported as backend;

use std::time::Duration;

pub use error::{Error, ErrorKind};

/// An available audio input device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// The id to pass to [`Options::device`].
    ///
    /// - Linux uses the sound server's source name (for example
    ///   `alsa_input.pci-0000_00_1f.3.analog-stereo`).
    /// - Windows uses `wasapi:` followed by the endpoint id.
    /// - macOS uses `coreaudio:` followed by the device UID.
    pub id: String,
    /// The display name (for example "Built-in Audio Analog Stereo").
    pub name: String,
    pub is_default: bool,
}

/// Recording settings.
#[derive(Clone, Debug)]
pub struct Options {
    /// The [`Device::id`] to record from or `None` for the system default. With `None`,
    /// recording follows changes to the default device on Linux. On macOS and Windows it stays
    /// on the device that was the default when recording started.
    pub device: Option<String>,
    /// The requested sample rate in Hz. On Linux the sound server delivers this exact rate.
    /// On macOS and Windows, Capta falls back to the device's own rate if the system can't
    /// convert to the requested rate. `on_audio` receives the actual rate.
    pub sample_rate: u32,
    /// The duration of audio per `on_audio` call (1 ms to 1 s). On Linux the duration is
    /// approximate because the sound server sets the packet size. On macOS and Windows it's
    /// exact.
    pub piece: Duration,
    /// The program name displayed by the Linux sound server.
    pub app_name: String,
}

impl Default for Options {
    /// Selects the default device at 16 kHz with 20 ms pieces and uses the program name for
    /// `app_name`.
    fn default() -> Self {
        Options {
            device: None,
            sample_rate: 16_000,
            piece: Duration::from_millis(20),
            app_name: program_name(),
        }
    }
}

/// Returns the running program's file name without its extension.
pub(crate) fn program_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| Some(path.file_stem()?.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "capta".into())
}

/// The callback that receives mono samples and their rate.
pub(crate) type OnAudio = Box<dyn FnMut(&[f32], u32) + Send>;
/// The callback that receives the error that stopped a running capture.
pub(crate) type OnError = Box<dyn FnOnce(Error) + Send>;

/// Lists input devices except output monitors.
///
/// Call this off the UI thread. It blocks for a few round trips to the sound server and
/// times out after 3 s.
pub fn devices() -> Result<Vec<Device>, Error> {
    backend::devices()
}

/// Starts recording.
///
/// `open` blocks until recording starts or fails. This usually takes tens to hundreds of
/// milliseconds. The timeout is 3 s. Keep this call off the UI thread and the worker threads
/// of an async runtime.
///
/// Both callbacks run on the capture thread. If an error stops the recording, `on_error`
/// runs at most once. `on_audio` never runs after it.
///
/// After 5 s without audio the capture fails with `Stalled`. On Linux the timeout doesn't
/// apply while the stream is suspended.
pub fn open(
    options: &Options,
    on_audio: impl FnMut(&[f32], u32) + Send + 'static,
    on_error: impl FnOnce(Error) + Send + 'static,
) -> Result<Capture, Error> {
    if !(1..=384_000).contains(&options.sample_rate) {
        return Err(Error::new(
            ErrorKind::Unsupported,
            format!("a rate of {} Hz isn't supported", options.sample_rate),
        ));
    }
    if !(Duration::from_millis(1)..=Duration::from_secs(1)).contains(&options.piece) {
        return Err(Error::new(
            ErrorKind::Unsupported,
            format!("pieces of {:?} aren't supported", options.piece),
        ));
    }
    let opened = backend::open(options, Box::new(on_audio), Box::new(on_error))?;
    Ok(Capture {
        device: opened.device,
        sample_rate: opened.sample_rate,
        _stream: opened.stream,
    })
}

/// A handle to a recording. Dropping the handle stops the recording.
///
/// If `on_audio` or `on_error` is running, the drop waits for it to return. Neither callback
/// may wait for the thread dropping the handle. No callback runs after the drop returns.
///
/// If a callback drops its own capture, the drop returns immediately.
pub struct Capture {
    device: Device,
    sample_rate: u32,
    _stream: backend::Stream,
}

impl Capture {
    /// Returns the device on which recording started.
    pub fn device(&self) -> &Device {
        &self.device
    }

    /// Returns the sample rate passed to `on_audio`.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capture")
            .field("device", &self.device)
            .field("sample_rate", &self.sample_rate)
            .finish()
    }
}

pub(crate) struct Opened {
    pub stream: backend::Stream,
    pub device: Device,
    pub sample_rate: u32,
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_capture_can_move_between_threads() {
        fn send_and_sync<T: Send + Sync>() {}
        send_and_sync::<super::Capture>();
        send_and_sync::<super::Device>();
        send_and_sync::<super::Error>();
    }
}
