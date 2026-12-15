//! Recording through Core Audio on macOS.
//!
//! Each capture has one thread that creates an Audio Queue. The queue converts the device's
//! audio to mono floats at the requested sample rate. The callback runs on an Audio Toolbox
//! thread and copies each buffer into a ring for the capture thread to read.
//!
//! `Capture` shares only a stop flag and a handle to the capture thread. It uses the handle
//! to wake the thread.

mod ffi;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ffi::{AudioObjectId, CfString, Failure, Gathered, OsStatus, Queue};

use crate::native::{
    Attempt, MAX_RATE, Pieces, STALL, TIMEOUT, frames_in, late_error, names_device, open_at_rate,
    overrun, stalled, too_slow, visit,
};
use crate::startup::{self, STARTS, Start};
use crate::{Device, Error, ErrorKind, OnAudio, OnError, Opened, Options};

const PREFIX: &str = "coreaudio";
/// The target duration for the queue buffers combined. The callback's ring holds that much
/// audio plus one queue buffer.
const QUEUED: Duration = Duration::from_secs(2);
/// The interval between polls for audio. The callback doesn't wake the capture thread
/// because the wakeup could block.
const POLL: Duration = Duration::from_millis(5);
/// The interval between checks that the device is still present.
const CHECK: Duration = Duration::from_millis(250);

pub(crate) fn devices() -> Result<Vec<Device>, Error> {
    let deadline = Instant::now() + TIMEOUT;
    let listing = |start: Start<Result<Vec<Device>, Error>>| {
        if start.is_over() {
            return;
        }
        let _ = start.finish(list(&|| start.is_over()));
    };
    match startup::run("capta-devices", deadline, &STARTS, listing) {
        Ok((devices, _thread)) => devices,
        Err(late) => Err(late_error(late, "listing the devices")),
    }
}

fn list(is_over: &dyn Fn() -> bool) -> Result<Vec<Device>, Error> {
    let failed = |failed| failure(failed, "listing the devices");
    let default = ffi::default_input().map_err(failed)?;
    let objects = ffi::devices().map_err(failed)?;
    let mut devices = Vec::new();
    visit(objects.len(), is_over, |index| {
        devices.extend(input_uid(objects[index]).map(|uid| describe(objects[index], uid, default)));
        Ok(true)
    })?;
    Ok(devices)
}

/// Returns the device UID or `None` if the device has no input or the UID can't be read.
fn input_uid(object: AudioObjectId) -> Option<String> {
    if !ffi::has_input(object).ok()? {
        return None;
    }
    ffi::uid(object).ok()
}

/// Returns the entry for this input device in `devices`.
fn describe(object: AudioObjectId, uid: String, default: Option<AudioObjectId>) -> Device {
    Device {
        id: format!("{PREFIX}:{uid}"),
        name: ffi::name(object).ok().flatten().unwrap_or_default(),
        is_default: default == Some(object),
    }
}

pub(crate) struct Stream {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // If a callback drops its own capture, the thread exits when the callback returns.
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != std::thread::current().id()
        {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// The startup result. On success the capture thread sends the device and sample rate.
type Handover = Result<(Device, u32), Error>;

pub(crate) fn open(
    options: &Options,
    on_audio: OnAudio,
    on_error: OnError,
) -> Result<Opened, Error> {
    let deadline = Instant::now() + TIMEOUT;
    let stop = Arc::new(AtomicBool::new(false));
    let capture = {
        let options = options.clone();
        let stop = Arc::clone(&stop);
        move |start: Start<Handover>| record(&options, start, &stop, on_audio, on_error)
    };
    match startup::run("capta", deadline, &STARTS, capture) {
        Ok((Ok((device, sample_rate)), thread)) => Ok(Opened {
            stream: Stream {
                stop,
                thread: Some(thread),
            },
            device,
            sample_rate,
        }),
        Ok((Err(error), _thread)) => Err(error),
        Err(late) => Err(late_error(late, "opening the device")),
    }
}

/// Opens the device and runs the recording on the capture thread.
fn record(
    options: &Options,
    start: Start<Handover>,
    stop: &AtomicBool,
    mut on_audio: OnAudio,
    on_error: OnError,
) {
    let recorder = match Recorder::open(options, &start) {
        Ok(recorder) => recorder,
        Err(error) => {
            let _ = start.finish(Err(error));
            return;
        }
    };
    let handover = Ok((recorder.device.clone(), recorder.rate));
    if start.finish(handover).is_err() {
        // Startup timed out before the capture thread read the ring. Drop the queue without
        // calling `on_audio` or `on_error`.
        return;
    }
    // Release the startup permit now that the capture has been handed over.
    drop(start);
    let result = recorder.run(stop, &mut on_audio, frames_in(recorder.rate, options.piece));
    drop(recorder);
    if let Err(error) = result
        && !stop.load(Ordering::SeqCst)
    {
        on_error(error);
    }
}

/// A running queue and the device it records from.
struct Recorder {
    queue: Queue,
    object: AudioObjectId,
    device: Device,
    rate: u32,
}

impl Recorder {
    /// Opens and starts the device. Checks that startup is still in progress before each phase.
    fn open<T>(options: &Options, start: &Start<T>) -> Result<Recorder, Error> {
        let failed = |failed| failure(failed, "opening the device");
        let is_over = || start.is_over();
        if is_over() {
            return Err(too_slow());
        }
        let default = ffi::default_input().map_err(failed)?;
        let (object, uid) = match &options.device {
            None => {
                let none = || Error::new(ErrorKind::NoDevice, "the system has no microphone");
                let object = default.ok_or_else(none)?;
                (object, input_uid(object).ok_or_else(none)?)
            }
            Some(wanted) => {
                let objects = ffi::devices().map_err(failed)?;
                let mut found = None;
                visit(objects.len(), &is_over, |index| {
                    // Match the UID exactly but ignore case in the prefix.
                    let uid =
                        input_uid(objects[index]).filter(|uid| names_device(wanted, PREFIX, uid));
                    let named = uid.is_some();
                    found = uid.map(|uid| (objects[index], uid));
                    Ok(!named)
                })?;
                found.ok_or_else(|| {
                    Error::new(
                        ErrorKind::NoDevice,
                        format!("the system has no device named {wanted}"),
                    )
                })?
            }
        };
        let cf_uid = CfString::new(&uid).map_err(failed)?;
        let device = describe(object, uid, default);

        let attempt = |rate| {
            let queue = prepare_queue(&cf_uid, rate, options.piece).map_err(Attempt::Failed)?;
            if is_over() {
                return Err(Attempt::Late);
            }
            queue.start().map_err(Attempt::Failed)?;
            Ok(queue)
        };
        let refuses_rate = |failed: &Failure| matches!(failed, Failure::Status(status) if is_format_refusal(*status));
        // Round to the nearest Hz. Return 0 for an out-of-range result so Capta skips it.
        let own_rate = || {
            ffi::nominal_rate(object).map(|own| {
                let own = own.round();
                if (1.0..=f64::from(MAX_RATE)).contains(&own) {
                    own as u32
                } else {
                    0
                }
            })
        };
        let (queue, rate) = open_at_rate(
            options.sample_rate,
            &is_over,
            attempt,
            refuses_rate,
            own_rate,
        )
        .map_err(|attempt| match attempt {
            Attempt::Late => too_slow(),
            Attempt::Failed(failed_start) => failed(failed_start),
        })?;
        Ok(Recorder {
            queue,
            object,
            device,
            rate,
        })
    }

    /// Passes `piece` frames at a time to `on_audio` until the capture stops. Returns an
    /// error if recording fails.
    fn run(&self, stop: &AtomicBool, on_audio: &mut OnAudio, piece: usize) -> Result<(), Error> {
        let mut pieces = Pieces::new(piece);
        let mut samples = Vec::new();
        let mut audio_due = Instant::now() + STALL;
        let mut check_due = Instant::now() + CHECK;
        loop {
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            std::thread::park_timeout(POLL);
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            let gathered = self.queue.drain(&mut samples);
            pieces.extend(samples.drain(..));
            pieces.deliver(|piece| {
                on_audio(piece, self.rate);
                // Exclude time spent in the callback from the device timeout.
                audio_due = Instant::now() + STALL;
                !stop.load(Ordering::SeqCst)
            });
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            match gathered {
                Gathered::Fine => {}
                Gathered::Gap | Gathered::Full => return Err(overrun()),
                Gathered::Malformed => {
                    return Err(Error::new(
                        ErrorKind::Protocol,
                        "the system handed over a buffer that ends inside a sample",
                    ));
                }
                Gathered::Overlap => {
                    return Err(Error::new(
                        ErrorKind::Protocol,
                        "the system handed over two buffers at once",
                    ));
                }
                Gathered::Failed(status) => return Err(recording(Failure::Status(status))),
            }
            if Instant::now() >= check_due {
                if !ffi::is_alive(self.object).unwrap_or(false) {
                    return Err(Error::new(
                        ErrorKind::Disconnected,
                        "recording failed (the device is gone)",
                    ));
                }
                check_due = Instant::now() + CHECK;
            }
            if Instant::now() >= audio_due {
                return Err(stalled());
            }
        }
    }
}

/// Creates a queue to record from device `uid` at `rate`. Each buffer lasts about `piece`.
/// The buffers together cover the duration specified by [`QUEUED`].
fn prepare_queue(uid: &CfString, rate: u32, piece: Duration) -> Result<Queue, Failure> {
    let buffer = piece.clamp(Duration::from_millis(10), Duration::from_millis(100));
    let frames = frames_in(rate, buffer);
    let bytes = frames
        .checked_mul(4)
        .and_then(|bytes| u32::try_from(bytes).ok())
        .ok_or(Failure::Malformed("a buffer too large"))?;
    let count = QUEUED.as_nanos().div_ceil(buffer.as_nanos()).clamp(3, 200) as usize;
    let capacity = frames_in(rate, QUEUED).saturating_add(frames);
    // Allow the start time to drift up to 1 ms plus one frame from the previous buffer's end.
    let tolerance = f64::from(rate) / 1000.0 + 1.0;
    let queue = Queue::new_input(rate, capacity, tolerance)?;
    queue.set_device(uid)?;
    queue.add_buffers(count, bytes)?;
    Ok(queue)
}

/// Checks whether the status indicates a format rejection. The system can reject a format
/// if it can't convert to the requested rate.
fn is_format_refusal(status: OsStatus) -> bool {
    const PARAM_ERROR: OsStatus = -50;
    const QUEUE_INVALID_PARAMETER: OsStatus = -66682;
    status == PARAM_ERROR
        || status == QUEUE_INVALID_PARAMETER
        || status == four_char(b"fmt?")
        || status == four_char(b"!dat")
}

const fn four_char(code: &[u8; 4]) -> OsStatus {
    i32::from_be_bytes(*code)
}

fn failure(failed: Failure, doing: &str) -> Error {
    let status = match failed {
        Failure::Status(status) => status,
        Failure::Malformed(what) => {
            return Error::new(
                ErrorKind::Protocol,
                format!("{doing} failed (the system answered with {what})"),
            );
        }
    };
    let (kind, reason) = match status {
        s if s == four_char(b"stop") => (
            ErrorKind::NoServer,
            "the audio system isn't running".to_owned(),
        ),
        s if s == four_char(b"!dev") || s == four_char(b"!obj") || s == -66680 => {
            (ErrorKind::NoDevice, "the device is gone".to_owned())
        }
        s if s == four_char(b"!hog") => (
            ErrorKind::Busy,
            "another program has the device to itself".to_owned(),
        ),
        -66676 => (
            ErrorKind::PermissionDenied,
            "the system refused access to the microphone".to_owned(),
        ),
        s if is_format_refusal(s) => (
            ErrorKind::Unsupported,
            "the device can't record in this format".to_owned(),
        ),
        -66671 => (
            ErrorKind::Disconnected,
            "the system ended the recording".to_owned(),
        ),
        other => (ErrorKind::Io, format!("status {}", describe_status(other))),
    };
    Error::new(kind, format!("{doing} failed ({reason})"))
}

/// Converts a recording failure to an error. Losing the device or audio system during
/// recording counts as a disconnection.
fn recording(failed: Failure) -> Error {
    let error = failure(failed, "recording");
    match error.kind() {
        ErrorKind::NoDevice | ErrorKind::NoServer => {
            Error::new(ErrorKind::Disconnected, error.to_string())
        }
        _ => error,
    }
}

/// Formats a status as a four-character code if all four characters are printable. Otherwise
/// returns the number as a string.
fn describe_status(status: OsStatus) -> String {
    let bytes = status.to_be_bytes();
    if bytes
        .iter()
        .all(|byte| byte.is_ascii_graphic() || *byte == b' ')
    {
        format!("'{}'", String::from_utf8_lossy(&bytes))
    } else {
        status.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_say_what_happened() {
        let error = failure(Failure::Status(four_char(b"!hog")), "opening the device");
        assert_eq!(error.kind(), ErrorKind::Busy);
        assert_eq!(
            error.to_string(),
            "opening the device failed (another program has the device to itself)"
        );
        let error = recording(Failure::Status(four_char(b"!dev")));
        assert_eq!(error.kind(), ErrorKind::Disconnected);
        assert_eq!(error.to_string(), "recording failed (the device is gone)");
        let error = failure(Failure::Status(four_char(b"what")), "listing the devices");
        assert_eq!(
            error.to_string(),
            "listing the devices failed (status 'what')"
        );
        let error = failure(Failure::Status(-66681), "starting the device");
        assert_eq!(error.kind(), ErrorKind::Io);
        assert_eq!(
            error.to_string(),
            "starting the device failed (status -66681)"
        );
        let error = failure(Failure::Malformed("a null queue"), "opening the device");
        assert_eq!(error.kind(), ErrorKind::Protocol);
    }

    #[test]
    fn a_rate_the_system_refuses_is_a_format_refusal() {
        assert!(is_format_refusal(four_char(b"fmt?")));
        assert!(is_format_refusal(-50));
        assert!(!is_format_refusal(four_char(b"!hog")));
    }
}
