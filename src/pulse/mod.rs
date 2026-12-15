//! A recording-only client for the PulseAudio native protocol. Both PulseAudio and PipeWire
//! (through pipewire-pulse) support this protocol.
//!
//! Each capture has one thread that owns the connection. The handle shares only a stop flag
//! and a cloned socket with the thread. Shutting down the socket wakes a blocked read.

mod discovery;
mod tagstruct;
#[cfg(test)]
mod tests;

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::startup::{self, Late, STARTS, Start};
use crate::{Device, Error, ErrorKind, OnAudio, OnError, Opened, Options};
use tagstruct::{Malformed, Reader, SampleSpec, Writer};

/// Capta's protocol version. It matches the version used by PulseAudio 15 and pipewire-pulse.
const VERSION: u32 = 35;
/// The oldest supported protocol version. It includes every field the client needs to read
/// or write. Only fields added later require a version check.
const MIN_VERSION: u32 = 22;

/// The channel for control packets. Audio arrives on the stream's own channel.
const CONTROL: u32 = u32::MAX;
/// The sentinel for a missing index.
const NO_INDEX: u32 = u32::MAX;
/// The packet header size in bytes. It holds the length, channel, 64-bit offset, and flags.
const HEADER: usize = 20;
/// The maximum packet body size. Capta uses the same limit as the servers.
const MAX_PACKET: usize = 16 << 20;

const FLOAT32LE: u8 = 5;
const POSITION_MONO: u8 = 0;
const VOLUME_NORM: u32 = 0x1_0000;

/// The commands and events this client sends or reads.
mod command {
    pub const ERROR: u32 = 0;
    pub const REPLY: u32 = 2;
    pub const CREATE_RECORD_STREAM: u32 = 5;
    pub const AUTH: u32 = 8;
    pub const SET_CLIENT_NAME: u32 = 9;
    pub const GET_SERVER_INFO: u32 = 20;
    pub const GET_SOURCE_INFO: u32 = 23;
    pub const GET_SOURCE_INFO_LIST: u32 = 24;
    pub const RECORD_STREAM_KILLED: u32 = 65;
    pub const RECORD_STREAM_SUSPENDED: u32 = 77;
    pub const RECORD_STREAM_MOVED: u32 = 79;
}

/// Timeouts for sound server operations.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Timeouts {
    /// The timeout for opening or listing. It covers connection setup through the last reply.
    pub open: Duration,
    /// The timeout for audio during recording. It pauses while the stream is suspended.
    pub stall: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts {
            open: Duration::from_secs(3),
            stall: Duration::from_secs(5),
        }
    }
}

/// Candidate paths for the sound server socket and cookie.
pub(crate) struct Server {
    pub paths: Vec<PathBuf>,
    pub cookies: Vec<PathBuf>,
    pub timeouts: Timeouts,
}

impl Server {
    /// Reads only the environment and `/proc`. The startup thread reads the cookie files.
    fn from_env() -> Result<Server, Error> {
        let env = |name: &str| std::env::var_os(name);
        Ok(Server {
            paths: discovery::candidates(&env, discovery::uid())?,
            cookies: discovery::cookie_paths(&env),
            timeouts: Timeouts::default(),
        })
    }
}

pub(crate) fn devices() -> Result<Vec<Device>, Error> {
    devices_with(&Server::from_env()?, &crate::program_name())
}

pub(crate) fn open(
    options: &Options,
    on_audio: OnAudio,
    on_error: OnError,
) -> Result<Opened, Error> {
    open_with(&Server::from_env()?, options, on_audio, on_error)
}

fn devices_with(server: &Server, app_name: &str) -> Result<Vec<Device>, Error> {
    let deadline = Instant::now() + server.timeouts.open;
    let mut connection = Connection::connect(server, app_name, deadline)?;
    let default = connection.default_source()?;
    let reply = connection.request(
        command::GET_SOURCE_INFO_LIST,
        "the device list request",
        |_| {},
    )?;
    let mut reader = Reader::new(&reply);
    let mut devices = Vec::new();
    while !reader.is_empty() {
        let source = Source::read(&mut reader, connection.version)?;
        if source.monitor_of == NO_INDEX {
            devices.push(source.into_device(default.as_deref()));
        }
    }
    Ok(devices)
}

fn open_with(
    server: &Server,
    options: &Options,
    on_audio: OnAudio,
    on_error: OnError,
) -> Result<Opened, Error> {
    let deadline = Instant::now() + server.timeouts.open;
    let mut connection = Connection::connect(server, &options.app_name, deadline)?;
    let default = connection.default_source()?;
    let Some(wanted) = options.device.clone().or_else(|| default.clone()) else {
        return Err(Error::new(
            ErrorKind::NoDevice,
            "the sound server has no microphone",
        ));
    };
    let source = connection.source_info(&wanted)?;

    let rate = options.sample_rate;
    let bytes_for = |time: Duration| {
        let frames = (u128::from(rate) * time.as_nanos() / 1_000_000_000).max(1);
        u32::try_from(frames * 4).unwrap_or(u32::MAX)
    };
    let reply = connection.request(
        command::CREATE_RECORD_STREAM,
        "the recording request",
        |w| {
            w.sample_spec(SampleSpec {
                format: FLOAT32LE,
                channels: 1,
                rate,
            })
            .channel_map(&[POSITION_MONO])
            .u32(NO_INDEX)
            // Omitting the name selects the default source and follows changes to it.
            .string(options.device.as_deref())
            .u32(bytes_for(Duration::from_secs(2))) // the server's buffer
            .bool(false) // start corked
            .u32(bytes_for(options.piece)) // the packet size
            .bool(false) // no remapping of channels
            .bool(false) // no remixing of channels
            .bool(false) // take the device's format
            .bool(false) // take the device's rate
            .bool(false) // take the device's channels
            .bool(false) // never move
            .bool(false) // variable rate
            .bool(false) // peak detection
            .bool(true) // adjust the source's latency to the packet size
            .proplist(&[("media.name", "Microphone")])
            .u32(NO_INDEX) // record what one stream plays
            .bool(false) // early requests
            .bool(false) // keep the source from suspending
            .bool(false) // fail when the source suspends
            .u8(0) // formats
            .cvolume(&[VOLUME_NORM])
            .bool(false) // start muted
            .bool(false) // the volume is set
            .bool(false) // muting is set
            .bool(false) // relative volume
            .bool(false); // passthrough
        },
    )?;
    let stream = CreatedStream::read(&reply, rate)?;
    let device = if stream.source_index == source.index {
        source.into_device(default.as_deref())
    } else {
        // The default changed between the two requests.
        Device {
            id: stream.source_name.clone(),
            name: stream.source_name,
            is_default: options.device.is_none(),
        }
    };

    let socket = connection
        .socket
        .try_clone()
        .map_err(|error| io_failure(error, "setting up the recording"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let recording = Recording {
        connection,
        channel: stream.channel,
        rate,
        suspended: stream.suspended,
        stop: Arc::clone(&stop),
        on_audio,
    };
    let thread = std::thread::Builder::new()
        .name("capta".into())
        .spawn(move || recording.run(on_error))
        .map_err(|error| io_failure(error, "starting the capture thread"))?;
    Ok(Opened {
        stream: Stream {
            stop,
            socket,
            thread: Some(thread),
        },
        device,
        sample_rate: rate,
    })
}

/// The server's description of the new stream.
struct CreatedStream {
    channel: u32,
    source_index: u32,
    source_name: String,
    suspended: bool,
}

impl CreatedStream {
    /// Reads the reply and rejects a stream that doesn't match the request.
    fn read(reply: &[u8], rate: u32) -> Result<CreatedStream, Error> {
        let mut reader = Reader::new(reply);
        let channel = reader.u32()?;
        let stream_index = reader.u32()?;
        // The server's buffer and the packet size.
        reader.skip_n(2)?;
        let spec = reader.sample_spec()?;
        let positions = reader.channel_map()?;
        let source_index = reader.u32()?;
        let source_name = reader.string()?;
        let suspended = reader.bool()?;
        let wanted = SampleSpec {
            format: FLOAT32LE,
            channels: 1,
            rate,
        };
        if spec != wanted || positions != [POSITION_MONO] {
            return Err(Error::new(
                ErrorKind::Protocol,
                format!(
                    "the sound server offered format {} with {} channels at {} Hz instead of mono floats at {rate} Hz",
                    spec.format, spec.channels, spec.rate
                ),
            ));
        }
        match source_name {
            Some(source_name)
                if channel != CONTROL && stream_index != NO_INDEX && source_index != NO_INDEX =>
            {
                Ok(CreatedStream {
                    channel,
                    source_index,
                    source_name,
                    suspended,
                })
            }
            _ => Err(Error::new(
                ErrorKind::Protocol,
                "the sound server described the stream it created with an invalid channel or source",
            )),
        }
    }
}

pub(crate) struct Stream {
    stop: Arc<AtomicBool>,
    socket: UnixStream,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.socket.shutdown(Shutdown::Both);
        // If a callback drops its own capture, the thread exits when the callback returns.
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

/// The recording state owned by the capture thread.
struct Recording {
    connection: Connection,
    channel: u32,
    rate: u32,
    suspended: bool,
    stop: Arc<AtomicBool>,
    on_audio: OnAudio,
}

impl Recording {
    fn run(mut self, on_error: OnError) {
        if let Err(error) = self.receive()
            && !self.stop.load(Ordering::SeqCst)
        {
            on_error(error);
        }
    }

    /// Passes audio to `on_audio` until the capture stops. Returns an error if recording fails.
    /// Only decoded samples count as progress. The stall timer stops while the stream is
    /// suspended.
    fn receive(&mut self) -> Result<(), Error> {
        let stall = self.connection.timeouts.stall;
        let mut samples = Vec::new();
        let mut partial = Vec::with_capacity(4);
        let mut audio_due = Instant::now() + stall;
        loop {
            let read_by = if self.suspended {
                Instant::now() + stall
            } else {
                audio_due
            };
            let packet = self.connection.read_packet(read_by);
            if self.stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            match packet? {
                None => {}
                Some(packet) if packet.channel == self.channel => {
                    decode(packet.body, &mut partial, &mut samples);
                    if !samples.is_empty() {
                        (self.on_audio)(&samples, self.rate);
                        samples.clear();
                        // Exclude time spent in the callback from the server timeout.
                        audio_due = Instant::now() + stall;
                    }
                }
                Some(packet) if packet.channel == CONTROL => {
                    if let Some(suspended) = event(packet.body, self.channel)?
                        && suspended != self.suspended
                    {
                        self.suspended = suspended;
                        audio_due = Instant::now() + stall;
                    }
                }
                // Ignore audio from streams this client didn't open.
                Some(_) => {}
            }
            if !self.suspended && Instant::now() >= audio_due {
                return Err(Error::new(
                    ErrorKind::Stalled,
                    format!(
                        "the sound server sent no audio for {:.1} s",
                        stall.as_secs_f32()
                    ),
                ));
            }
        }
    }
}

/// Appends the little-endian floats in `bytes` to `samples`. If a sample spans two packets,
/// stores the first part in `partial` until the rest arrives.
fn decode(mut bytes: &[u8], partial: &mut Vec<u8>, samples: &mut Vec<f32>) {
    if !partial.is_empty() {
        let taken = bytes.len().min(4 - partial.len());
        partial.extend_from_slice(&bytes[..taken]);
        bytes = &bytes[taken..];
        if let Ok(sample) = <[u8; 4]>::try_from(&partial[..]) {
            samples.push(f32::from_le_bytes(sample));
            partial.clear();
        }
    }
    let (whole, rest) = bytes.as_chunks::<4>();
    partial.extend_from_slice(rest);
    samples.extend(whole.iter().map(|&sample| f32::from_le_bytes(sample)));
}

/// Reads an event for the stream on `channel`. Returns the suspension state if the event
/// includes it or an error if the server ended the stream.
fn event(body: &[u8], channel: u32) -> Result<Option<bool>, Error> {
    let mut reader = Reader::new(body);
    let command = reader.u32()?;
    reader.skip()?; // the sequence number, none for events
    match command {
        command::REPLY | command::ERROR => {
            return Err(Error::new(
                ErrorKind::Protocol,
                "the sound server answered a request this client didn't send",
            ));
        }
        command::RECORD_STREAM_KILLED
        | command::RECORD_STREAM_SUSPENDED
        | command::RECORD_STREAM_MOVED => {}
        _ => return Ok(None),
    }
    if reader.u32()? != channel {
        return Ok(None);
    }
    match command {
        command::RECORD_STREAM_KILLED => Err(Error::new(
            ErrorKind::Disconnected,
            "the sound server ended the recording",
        )),
        command::RECORD_STREAM_SUSPENDED => Ok(Some(reader.bool()?)),
        _ => {
            // The new source's index and name.
            reader.skip_n(2)?;
            Ok(Some(reader.bool()?))
        }
    }
}

/// The fields Capta needs from the server's source description.
struct Source {
    index: u32,
    name: String,
    description: Option<String>,
    /// The index of the monitored sink or [`NO_INDEX`] for other sources.
    monitor_of: u32,
}

impl Source {
    fn read(reader: &mut Reader<'_>, version: u32) -> Result<Source, Malformed> {
        let index = reader.u32()?;
        let name = reader
            .string()?
            .ok_or_else(|| Malformed("a source has no name".into()))?;
        let description = reader.string()?;
        // The sample spec, channel map, owning module, volume, and mute.
        reader.skip_n(5)?;
        let monitor_of = reader.u32()?;
        // The monitored sink's name, the latency, driver, flags, properties, configured
        // latency, base volume, state, volume steps, and card.
        reader.skip_n(10)?;
        // Each port has a name, description, and priority. Version 24 added availability.
        // Version 34 added the availability group and type.
        let port_fields = 3 + usize::from(version >= 24) + 2 * usize::from(version >= 34);
        for _ in 0..reader.u32()? {
            reader.skip_n(port_fields)?;
        }
        reader.skip()?; // the active port
        let formats = reader.u8()?;
        reader.skip_n(formats.into())?;
        Ok(Source {
            index,
            name,
            description,
            monitor_of,
        })
    }

    fn into_device(self, default: Option<&str>) -> Device {
        Device {
            is_default: default == Some(self.name.as_str()),
            name: self.description.unwrap_or_else(|| self.name.clone()),
            id: self.name,
        }
    }
}

/// The fields Capta reads from an incoming packet.
struct Packet<'a> {
    channel: u32,
    body: &'a [u8],
}

/// A connection after the handshake.
struct Connection {
    socket: UnixStream,
    /// Bytes read from the socket. The range `start..end` holds unread data.
    buffer: Vec<u8>,
    start: usize,
    end: usize,
    version: u32,
    next_sequence: u32,
    timeouts: Timeouts,
    /// The deadline for opening or listing.
    deadline: Instant,
}

/// The connected socket and login cookie returned by the startup thread on success.
type Connected = Result<(UnixStream, Vec<u8>), Error>;

impl Connection {
    /// Connects to the first server that answers and logs in by `deadline`. The startup thread
    /// reads the cookie and connects because the standard library has no timeout for either
    /// operation.
    fn connect(server: &Server, app_name: &str, deadline: Instant) -> Result<Connection, Error> {
        let paths = server.paths.clone();
        let cookies = server.cookies.clone();
        let connecting = move |start: Start<Connected>| {
            if start.is_over() {
                return;
            }
            let cookie = discovery::read_cookie(&cookies);
            let mut refused = None;
            for path in &paths {
                if start.is_over() {
                    return;
                }
                match UnixStream::connect(path) {
                    // If the connection is late, `finish` returns the socket to close here.
                    Ok(socket) => {
                        let _ = start.finish(Ok((socket, cookie)));
                        return;
                    }
                    Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                        refused = Some(path)
                    }
                    Err(_) => {}
                }
            }
            let _ = start.finish(Err(match refused {
                Some(path) => Error::new(
                    ErrorKind::PermissionDenied,
                    format!(
                        "this user may not connect to the sound server at {}",
                        path.display()
                    ),
                ),
                None => discovery::no_server(&|name| std::env::var_os(name), discovery::uid()),
            }));
        };
        let allowed = server.timeouts.open.as_secs_f32();
        let (socket, cookie) = match startup::run("capta-connect", deadline, &STARTS, connecting) {
            Ok((connected, _thread)) => connected?,
            Err(Late::Deadline) => {
                return Err(Error::new(
                    ErrorKind::Stalled,
                    format!(
                        "connecting to the sound server took more than the {allowed:.1} s allowed"
                    ),
                ));
            }
            Err(Late::Crowded) => {
                return Err(Error::new(
                    ErrorKind::Stalled,
                    format!(
                        "earlier starts were still waiting on the sound server after {allowed:.1} s"
                    ),
                ));
            }
            Err(Late::Failed) => {
                return Err(Error::new(
                    ErrorKind::Io,
                    "the thread connecting to the sound server failed",
                ));
            }
        };
        Connection::log_in(socket, &cookie, server, app_name, deadline)
    }

    fn log_in(
        socket: UnixStream,
        cookie: &[u8],
        server: &Server,
        app_name: &str,
        deadline: Instant,
    ) -> Result<Connection, Error> {
        let mut connection = Connection {
            socket,
            buffer: vec![0; 64 << 10],
            start: 0,
            end: 0,
            version: VERSION,
            next_sequence: 0,
            timeouts: server.timeouts,
            deadline,
        };
        let reply = connection.request(command::AUTH, "the login", |w| {
            // Send the version without setting the shared memory or memfd flags.
            w.u32(VERSION).arbitrary(cookie);
        })?;
        // The server's flags take the top bits.
        let server_version = Reader::new(&reply).u32()? & 0xffff;
        if server_version < MIN_VERSION {
            return Err(Error::new(
                ErrorKind::Unsupported,
                format!(
                    "the sound server speaks protocol {server_version}, older than {MIN_VERSION}"
                ),
            ));
        }
        connection.version = server_version.min(VERSION);
        let pid = std::process::id().to_string();
        connection.request(command::SET_CLIENT_NAME, "the client name", |w| {
            w.proplist(&[
                ("application.name", app_name),
                ("application.process.id", &pid),
            ]);
        })?;
        Ok(connection)
    }

    /// Returns the name of the server's default source if it has one.
    fn default_source(&mut self) -> Result<Option<String>, Error> {
        let reply = self.request(
            command::GET_SERVER_INFO,
            "the server information request",
            |_| {},
        )?;
        let mut reader = Reader::new(&reply);
        // Skip the server name, version, user, host, sample spec, and default sink.
        reader.skip_n(6)?;
        Ok(reader.string()?)
    }

    fn source_info(&mut self, name: &str) -> Result<Source, Error> {
        let reply = self
            .request(command::GET_SOURCE_INFO, "the device request", |w| {
                w.u32(NO_INDEX).string(Some(name));
            })
            .map_err(|error| match error.kind() {
                ErrorKind::NoDevice => Error::new(
                    ErrorKind::NoDevice,
                    format!("the sound server has no device named {name}"),
                ),
                _ => error,
            })?;
        Ok(Source::read(&mut Reader::new(&reply), self.version)?)
    }

    /// Sends a command and returns the reply without its header. Skips events that arrive
    /// before the reply. The same connection deadline applies to the send and the reply.
    fn request(
        &mut self,
        command: u32,
        what: &str,
        fields: impl FnOnce(&mut Writer),
    ) -> Result<Vec<u8>, Error> {
        let sequence = self.next_sequence;
        self.next_sequence += 1;
        let mut packet = Writer {
            bytes: vec![0; HEADER],
        };
        packet.u32(command).u32(sequence);
        fields(&mut packet);
        let mut packet = packet.bytes;
        let length = u32::try_from(packet.len() - HEADER).expect("requests are small");
        packet[..4].copy_from_slice(&length.to_be_bytes());
        packet[4..8].copy_from_slice(&CONTROL.to_be_bytes());
        self.send(&packet, what)?;

        loop {
            let Some(packet) = self.read_packet(self.deadline)? else {
                return Err(self.late(what));
            };
            if packet.channel != CONTROL {
                continue;
            }
            let mut reader = Reader::new(packet.body);
            let reply = reader.u32()?;
            if reply != command::REPLY && reply != command::ERROR {
                continue;
            }
            if reader.u32()? != sequence {
                return Err(Error::new(
                    ErrorKind::Protocol,
                    "the sound server answered a request this client didn't send",
                ));
            }
            if reply == command::ERROR {
                return Err(server_error(reader.u32()?, what));
            }
            return Ok(reader.rest().to_vec());
        }
    }

    /// Writes the entire packet by the connection deadline. Sends small packets in one write
    /// so a server that reads credentials receives them with the packet.
    fn send(&mut self, mut bytes: &[u8], what: &str) -> Result<(), Error> {
        while !bytes.is_empty() {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(self.late(what));
            }
            self.socket
                .set_write_timeout(Some(remaining))
                .map_err(|error| io_failure(error, "sending to the sound server"))?;
            match self.socket.write(bytes) {
                Ok(0) => return Err(io_failure(io::ErrorKind::WriteZero.into(), "sending")),
                Ok(written) => bytes = &bytes[written..],
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                    ) => {}
                Err(error) => return Err(io_failure(error, "sending to the sound server")),
            }
        }
        Ok(())
    }

    fn late(&self, what: &str) -> Error {
        Error::new(
            ErrorKind::Stalled,
            format!(
                "the sound server didn't answer {what} within the {:.1} s allowed",
                self.timeouts.open.as_secs_f32()
            ),
        )
    }

    /// Reads the next packet and checks its header as soon as it's available. Returns `None`
    /// if `deadline` has passed even when a packet is buffered. Keeps any partial packet in
    /// the buffer for the next call.
    fn read_packet(&mut self, deadline: Instant) -> Result<Option<Packet<'_>>, Error> {
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let length = loop {
            let buffered = self.end - self.start;
            let needed = if buffered < HEADER {
                HEADER
            } else {
                HEADER + check_header(&self.buffer[self.start..self.start + HEADER])?
            };
            if buffered >= needed {
                break needed;
            }
            if self.buffer.len() - self.start < needed {
                self.buffer.copy_within(self.start..self.end, 0);
                self.end = buffered;
                self.start = 0;
                if self.buffer.len() < needed {
                    self.buffer.resize(needed, 0);
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            self.socket
                .set_read_timeout(Some(remaining))
                .map_err(|error| io_failure(error, "reading from the sound server"))?;
            match self.socket.read(&mut self.buffer[self.end..]) {
                Ok(0) => {
                    return Err(Error::new(
                        ErrorKind::Disconnected,
                        "the sound server closed the connection",
                    ));
                }
                Ok(read) => self.end += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(io_failure(error, "reading from the sound server")),
            }
        };
        let packet = &self.buffer[self.start..self.start + length];
        self.start += length;
        if self.start == self.end {
            (self.start, self.end) = (0, 0);
        }
        Ok(Some(Packet {
            channel: be_u32(&packet[4..]),
            body: &packet[HEADER..],
        }))
    }
}

/// Checks the packet header and returns the body length. Capta requires a nonempty body.
/// It doesn't offer shared memory and recording streams don't seek, so every packet must
/// have zero flags. Audio packets must also have zero offset.
fn check_header(header: &[u8]) -> Result<usize, Error> {
    let length = be_u32(header) as usize;
    let channel = be_u32(&header[4..]);
    let offset = &header[8..16];
    let flags = be_u32(&header[16..]);
    let refuse = |detail: String| Err(Error::new(ErrorKind::Protocol, detail));
    if length == 0 {
        return refuse("the sound server sent an empty packet".into());
    }
    if length > MAX_PACKET {
        return refuse(format!(
            "the sound server sent a packet of {length} bytes, more than the {MAX_PACKET} allowed"
        ));
    }
    if flags != 0 {
        return refuse(format!(
            "the sound server sent a packet with flags {flags:#x}, as for shared memory or seeking, which this client doesn't use"
        ));
    }
    if channel != CONTROL && offset != [0; 8] {
        return refuse(
            "the sound server sent audio that seeks, which this client doesn't use".into(),
        );
    }
    Ok(length)
}

fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().unwrap())
}

fn io_failure(error: io::Error, doing: &str) -> Error {
    match error.kind() {
        io::ErrorKind::BrokenPipe
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted => Error::new(
            ErrorKind::Disconnected,
            "the sound server closed the connection",
        ),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
            Error::new(ErrorKind::Stalled, "the sound server stopped reading")
        }
        _ => Error::new(ErrorKind::Io, format!("{doing} failed ({error})")),
    }
}

/// Converts a server error code to an error using libpulse's name for the code.
fn server_error(code: u32, what: &str) -> Error {
    const NAMES: [&str; 27] = [
        "no error",
        "access denied",
        "unknown command",
        "invalid argument",
        "entity exists",
        "no such entity",
        "connection refused",
        "protocol error",
        "timeout",
        "no authentication key",
        "internal error",
        "connection terminated",
        "entity killed",
        "invalid server",
        "module initialization failed",
        "bad state",
        "no data",
        "incompatible protocol version",
        "too large",
        "not supported",
        "unknown error code",
        "no such extension",
        "obsolete functionality",
        "missing implementation",
        "client forked",
        "input/output error",
        "device or resource busy",
    ];
    let kind = match code {
        1 | 9 => ErrorKind::PermissionDenied,
        5 => ErrorKind::NoDevice,
        8 => ErrorKind::Stalled,
        11 | 12 => ErrorKind::Disconnected,
        3 | 17 | 18 | 19 | 23 => ErrorKind::Unsupported,
        26 => ErrorKind::Busy,
        _ => ErrorKind::Protocol,
    };
    let name = NAMES
        .get(code as usize)
        .copied()
        .unwrap_or("unknown error code");
    Error::new(kind, format!("the sound server refused {what} ({name})"))
}

impl From<Malformed> for Error {
    fn from(Malformed(detail): Malformed) -> Self {
        Error::new(
            ErrorKind::Protocol,
            format!("the sound server sent a reply that can't be read ({detail})"),
        )
    }
}
