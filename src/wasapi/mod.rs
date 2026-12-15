//! Recording through WASAPI on Windows.
//!
//! Each capture has one thread. It enters COM's multithreaded apartment and opens the
//! endpoint in shared mode with a 2 s engine buffer. The engine converts the device's audio
//! to mono floats at the requested rate. The thread reads packets from the buffer every few
//! milliseconds.
//!
//! The `Capture` handle shares only a stop flag and a duplicate event handle with the thread.
//! It signals the event to wake the thread.

mod com;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use com::{
    Apartment, AudioClient, CaptureClient, Captures, Endpoint, Event, Hresult, SharedCapture,
};

use crate::native::{
    Attempt, MAX_DEVICES, MAX_RATE, Pieces, STALL, TIMEOUT, bounded, frames_in, late_error,
    names_device, open_at_rate, overrun, stalled, too_slow, visit,
};
use crate::startup::{self, STARTS, Start};
use crate::{Device, Error, ErrorKind, OnAudio, OnError, Opened, Options};

const PREFIX: &str = "wasapi";
/// The interval between polls of the engine buffer. The `Capture` handle can wake the
/// thread sooner. The system timer may delay it.
const POLL: Duration = Duration::from_millis(5);
/// The maximum engine buffer size in frames. At the highest rate this allows twice the
/// requested duration (4 s instead of 2 s).
const MAX_BUFFER_FRAMES: u32 = 4 * MAX_RATE;
/// The maximum packet size in bytes. One packet can hold a full buffer of mono floats.
const MAX_PACKET_BYTES: usize = MAX_BUFFER_FRAMES as usize * 4;

pub(crate) fn devices() -> Result<Vec<Device>, Error> {
    let deadline = Instant::now() + TIMEOUT;
    let listing = |start: Start<Result<Vec<Device>, Error>>| {
        if start.is_over() {
            return;
        }
        let devices = Apartment::enter()
            .map_err(|code| failure(code, "listing the devices"))
            .and_then(|apartment| list(&apartment, &|| start.is_over()));
        let _ = start.finish(devices);
    };
    match startup::run("capta-devices", deadline, &STARTS, listing) {
        Ok((devices, _thread)) => devices,
        Err(late) => Err(late_error(late, "listing the devices")),
    }
}

fn list(apartment: &Apartment, is_over: &dyn Fn() -> bool) -> Result<Vec<Device>, Error> {
    let failed = |code| failure(code, "listing the devices");
    let enumerator = apartment.enumerator().map_err(failed)?;
    let default = enumerator.default_capture().map_err(failed)?;
    let default = default.and_then(|endpoint| endpoint.id().ok().flatten());
    let captures = enumerator.active_captures().map_err(failed)?;
    let mut devices = Vec::new();
    each_capture(&captures, "listing the devices", is_over, |endpoint| {
        devices.extend(describe(&endpoint, default.as_deref()));
        true
    })?;
    Ok(devices)
}

/// Calls `each` for each endpoint in `captures` until it returns false or startup ends.
/// Rejects lists longer than [`MAX_DEVICES`]. Errors identify the operation as `doing`.
fn each_capture<'a>(
    captures: &Captures<'a>,
    doing: &str,
    is_over: &dyn Fn() -> bool,
    mut each: impl FnMut(Endpoint<'a>) -> bool,
) -> Result<(), Error> {
    let count = captures.count().map_err(|code| failure(code, doing))?;
    let count = bounded(count, MAX_DEVICES).ok_or_else(|| {
        Error::new(
            ErrorKind::Protocol,
            format!("{doing} failed (the audio service listed {count} devices)"),
        )
    })?;
    visit(count, is_over, |index| {
        // The index fits in a u32 because it's below the u32 count.
        let endpoint = captures
            .get(index as u32)
            .map_err(|code| failure(code, doing))?;
        Ok(each(endpoint))
    })
}

/// Returns the entry for this endpoint in `devices` or `None` if its id can't be read.
fn describe(endpoint: &Endpoint<'_>, default: Option<&str>) -> Option<Device> {
    let id = endpoint.id().ok().flatten()?;
    Some(Device {
        is_default: default == Some(id.as_str()),
        name: endpoint.name().ok().flatten().unwrap_or_default(),
        id: format!("{PREFIX}:{id}"),
    })
}

pub(crate) struct Stream {
    stop: Arc<AtomicBool>,
    wake: Event,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.wake.set();
        // If a callback drops its own capture, the thread exits when the callback returns.
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

/// The startup result. On success the capture thread sends the device, rate, and event.
type Handover = Result<(Device, u32, Event), Error>;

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
        Ok((Ok((device, sample_rate, wake)), thread)) => Ok(Opened {
            stream: Stream {
                stop,
                wake,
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
    let apartment = match Apartment::enter() {
        Ok(apartment) => apartment,
        Err(code) => {
            let _ = start.finish(Err(failure(code, "opening the device")));
            return;
        }
    };
    // The event wakes this thread when the `Capture` handle drops. The audio engine never
    // sees it.
    let events = Event::new().and_then(|event| Ok((event.try_clone()?, event)));
    let (wake, event) = match events {
        Ok(events) => events,
        Err(error) => {
            let _ = start.finish(Err(io_failure(&error, "opening the device")));
            return;
        }
    };
    let client = match Client::open(&apartment, options, &start, event) {
        Ok(client) => client,
        Err(error) => {
            let _ = start.finish(Err(error));
            return;
        }
    };
    let handover = Ok((client.device.clone(), client.rate, wake));
    if start.finish(handover).is_err() {
        // Startup timed out before any audio reached `on_audio`.
        let _ = client.audio.stop();
        return;
    }
    // Release the startup permit now that the capture has been handed over.
    drop(start);
    let result = client.run(stop, &mut on_audio, frames_in(client.rate, options.piece));
    let _ = client.audio.stop();
    drop(client);
    drop(apartment);
    if let Err(error) = result
        && !stop.load(Ordering::SeqCst)
    {
        on_error(error);
    }
}

/// A running shared-mode stream and the state needed to read it.
struct Client<'a> {
    audio: AudioClient<'a>,
    capture: CaptureClient<'a>,
    event: Event,
    device: Device,
    rate: u32,
    buffer_frames: u32,
}

impl<'a> Client<'a> {
    /// Opens and starts the device. Checks that startup is still in progress before each phase.
    fn open<T>(
        apartment: &'a Apartment,
        options: &Options,
        start: &Start<T>,
        event: Event,
    ) -> Result<Client<'a>, Error> {
        let failed = |code| failure(code, "opening the device");
        let is_over = || start.is_over();
        if is_over() {
            return Err(too_slow());
        }
        let enumerator = apartment.enumerator().map_err(failed)?;
        let default = enumerator.default_capture().map_err(failed)?;
        let (endpoint, device) = match &options.device {
            None => {
                let endpoint = default.ok_or_else(|| {
                    Error::new(ErrorKind::NoDevice, "the system has no microphone")
                })?;
                let device = describe(&endpoint, None).ok_or_else(|| {
                    Error::new(
                        ErrorKind::Protocol,
                        "the system gave the default microphone an id that isn't valid UTF-16",
                    )
                })?;
                (
                    endpoint,
                    Device {
                        is_default: true,
                        ..device
                    },
                )
            }
            Some(wanted) => {
                let unknown = || {
                    Error::new(
                        ErrorKind::NoDevice,
                        format!("the system has no device named {wanted}"),
                    )
                };
                let default = default.and_then(|endpoint| endpoint.id().ok().flatten());
                let captures = enumerator.active_captures().map_err(failed)?;
                let mut found = None;
                each_capture(&captures, "opening the device", &is_over, |endpoint| {
                    let named = endpoint
                        .id()
                        .ok()
                        .flatten()
                        .is_some_and(|id| names_device(wanted, PREFIX, &id));
                    if named {
                        found = Some(endpoint);
                    }
                    !named
                })?;
                let endpoint = found.ok_or_else(unknown)?;
                let device = describe(&endpoint, default.as_deref()).ok_or_else(unknown)?;
                (endpoint, device)
            }
        };

        let (audio, rate) = initialize(&endpoint, options.sample_rate, &is_over)?;
        let buffer_frames = audio.buffer_frames().map_err(failed)?;
        if buffer_frames == 0 || buffer_frames > MAX_BUFFER_FRAMES {
            return Err(Error::new(
                ErrorKind::Protocol,
                format!("the audio engine made a buffer of {buffer_frames} frames"),
            ));
        }
        let capture = audio.capture_client().map_err(failed)?;
        if is_over() {
            return Err(too_slow());
        }
        audio
            .start()
            .map_err(|code| failure(code, "starting the device"))?;
        Ok(Client {
            audio,
            capture,
            event,
            device,
            rate,
            buffer_frames,
        })
    }

    /// Passes `piece` frames at a time to `on_audio` until the capture stops. Returns an
    /// error if recording fails.
    fn run(&self, stop: &AtomicBool, on_audio: &mut OnAudio, piece: usize) -> Result<(), Error> {
        let mut pieces = Pieces::new(piece);
        let mut audio_due = Instant::now() + STALL;
        let mut first = true;
        loop {
            // Only the `Capture` handle signals the event to end the wait early.
            self.event
                .wait(POLL)
                .map_err(|error| io_failure(&error, "waiting for audio"))?;
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            while self.capture.next_packet_frames().map_err(recording)? > 0 {
                let read =
                    self.capture
                        .read_packet(4, self.buffer_frames, MAX_PACKET_BYTES, |packet| {
                            take_packet(&packet, first, &mut pieces)
                        });
                match read.map_err(recording)? {
                    Some(taken) => taken?,
                    None => break,
                }
                first = false;
                pieces.deliver(|piece| {
                    on_audio(piece, self.rate);
                    // Exclude time spent in the callback from the device timeout.
                    audio_due = Instant::now() + STALL;
                    !stop.load(Ordering::SeqCst)
                });
                if stop.load(Ordering::SeqCst) {
                    return Ok(());
                }
            }
            if Instant::now() >= audio_due {
                return Err(stalled());
            }
        }
    }
}

/// Adds a packet's samples to `pieces`. A gap before the packet ends the recording. The
/// engine leaves the gap flag undefined on the first packet, so Capta ignores it there.
fn take_packet(packet: &com::Packet<'_>, first: bool, pieces: &mut Pieces) -> Result<(), Error> {
    let Some(bytes) = packet.bytes else {
        return Err(Error::new(
            ErrorKind::Protocol,
            format!(
                "the audio engine described a packet of {} frames, more than its buffer or Capta holds",
                packet.frames
            ),
        ));
    };
    if packet.flags & com::DATA_DISCONTINUITY != 0 && !first {
        return Err(overrun());
    }
    if packet.flags & com::SILENT != 0 {
        pieces.extend(std::iter::repeat_n(0.0, bytes.len() / 4));
    } else {
        let (samples, _) = bytes.as_chunks::<4>();
        pieces.extend(samples.iter().map(|&sample| f32::from_le_bytes(sample)));
    }
    Ok(())
}

/// Initializes a client for mono floats at `rate`. If the engine can't convert to `rate`,
/// retries at the engine's own rate. Checks that startup is still in progress before each
/// attempt and before querying the engine's rate. Returns the client and its recording rate.
fn initialize<'a>(
    endpoint: &Endpoint<'a>,
    rate: u32,
    is_over: &dyn Fn() -> bool,
) -> Result<(AudioClient<'a>, u32), Error> {
    let attempt = |rate| {
        let audio = endpoint.activate_client().map_err(Attempt::Failed)?;
        audio
            .initialize(&SharedCapture::mono_f32(rate))
            .map_err(Attempt::Failed)?;
        Ok(audio)
    };
    // Don't reuse a client after initialization fails. Query the rate on a new client.
    let own_rate = || endpoint.activate_client()?.mix_rate();
    open_at_rate(
        rate,
        is_over,
        attempt,
        |code| is_format_refusal(*code),
        own_rate,
    )
    .map_err(|attempt| match attempt {
        Attempt::Late => too_slow(),
        Attempt::Failed(code) => failure(code, "opening the device"),
    })
}

fn is_format_refusal(code: Hresult) -> bool {
    matches!(code, com::AUDCLNT_E_UNSUPPORTED_FORMAT | com::E_INVALIDARG)
}

fn failure(code: Hresult, doing: &str) -> Error {
    let (kind, reason) = match code {
        com::AUDCLNT_E_DEVICE_INVALIDATED
        | com::AUDCLNT_E_ENDPOINT_CREATE_FAILED
        | com::E_NOTFOUND => (ErrorKind::NoDevice, "the device is gone".to_owned()),
        com::AUDCLNT_E_DEVICE_IN_USE => (
            ErrorKind::Busy,
            "another program has the device to itself".to_owned(),
        ),
        com::AUDCLNT_E_SERVICE_NOT_RUNNING => (
            ErrorKind::NoServer,
            "the Windows Audio service isn't running".to_owned(),
        ),
        com::E_ACCESSDENIED => (
            ErrorKind::PermissionDenied,
            "the system refused access to the microphone".to_owned(),
        ),
        com::AUDCLNT_E_UNSUPPORTED_FORMAT => (
            ErrorKind::Unsupported,
            "the device can't record in this format".to_owned(),
        ),
        com::AUDCLNT_E_RESOURCES_INVALIDATED => (
            ErrorKind::Disconnected,
            "the audio engine ended the stream".to_owned(),
        ),
        com::E_OUTOFMEMORY => (ErrorKind::Io, "out of memory".to_owned()),
        Hresult(other) => (
            ErrorKind::Io,
            format!("error 0x{:08X}", other.cast_unsigned()),
        ),
    };
    Error::new(kind, format!("{doing} failed ({reason})"))
}

/// Converts a recording failure to an error. Losing the device or service during recording
/// counts as a disconnection.
fn recording(code: Hresult) -> Error {
    let error = failure(code, "recording");
    match error.kind() {
        ErrorKind::NoDevice | ErrorKind::NoServer => {
            Error::new(ErrorKind::Disconnected, error.to_string())
        }
        _ => error,
    }
}

fn io_failure(error: &std::io::Error, doing: &str) -> Error {
    Error::new(ErrorKind::Io, format!("{doing} failed ({error})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(flags: u32, bytes: Option<&[u8]>) -> com::Packet<'_> {
        com::Packet {
            flags,
            frames: bytes.map_or(9, |bytes| (bytes.len() / 4) as u32),
            bytes,
        }
    }

    #[test]
    fn packets_become_samples() {
        let mut pieces = Pieces::new(2);
        let bytes: Vec<u8> = [0.5f32, -0.25]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        take_packet(&packet(0, Some(&bytes)), false, &mut pieces).unwrap();
        take_packet(&packet(com::SILENT, Some(&bytes)), false, &mut pieces).unwrap();
        let mut heard = Vec::new();
        pieces.deliver(|piece| {
            heard.push(piece.to_vec());
            true
        });
        assert_eq!(heard, [[0.5, -0.25], [0.0, 0.0]]);
    }

    #[test]
    fn a_gap_ends_the_recording_except_at_the_start() {
        let mut pieces = Pieces::new(1);
        let bytes = 1f32.to_le_bytes();
        let gap = packet(com::DATA_DISCONTINUITY, Some(&bytes));
        take_packet(&gap, true, &mut pieces).unwrap();
        let error = take_packet(&gap, false, &mut pieces).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Overrun);
        let mut count = 0;
        pieces.deliver(|_| {
            count += 1;
            true
        });
        assert_eq!(count, 1, "only the first packet's sample");
    }

    #[test]
    fn a_packet_the_buffer_cant_hold_is_refused() {
        let mut pieces = Pieces::new(1);
        let error = take_packet(&packet(0, None), false, &mut pieces).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Protocol);
    }

    #[test]
    fn failures_say_what_happened() {
        let error = failure(com::AUDCLNT_E_DEVICE_IN_USE, "opening the device");
        assert_eq!(error.kind(), ErrorKind::Busy);
        assert_eq!(
            error.to_string(),
            "opening the device failed (another program has the device to itself)"
        );
        let error = recording(com::AUDCLNT_E_DEVICE_INVALIDATED);
        assert_eq!(error.kind(), ErrorKind::Disconnected);
        assert_eq!(error.to_string(), "recording failed (the device is gone)");
        let error = failure(
            Hresult(0x8000_4005_u32.cast_signed()),
            "listing the devices",
        );
        assert_eq!(error.kind(), ErrorKind::Io);
        assert_eq!(
            error.to_string(),
            "listing the devices failed (error 0x80004005)"
        );
    }
}
