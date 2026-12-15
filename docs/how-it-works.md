# How Capta works

## Linux

Capta uses the PulseAudio native protocol for recording only. PipeWire supports the protocol
through pipewire-pulse.

### Finding the server

Capta tries Unix sockets in the same order as libpulse and connects to the first one that
answers. If `$PULSE_SERVER` is nonempty, Capta tries only the absolute paths in it, with or
without the `unix:` prefix. It skips network addresses and returns `Unsupported` if there are
no local paths.

Otherwise Capta tries these sockets in order:

1. `$PULSE_RUNTIME_PATH/native`
2. `$XDG_RUNTIME_DIR/pulse/native`
3. `/run/user/<uid>/pulse/native`
4. `/run/pulse/native`

If none answers but PipeWire's own socket exists, the `NoServer` error suggests installing
pipewire-pulse. Taking control of the device directly would interrupt audio in every other
program using PipeWire.

Capta reads a 256-byte cookie from the first regular file that has at least that many bytes:

1. `$PULSE_COOKIE`
2. `$XDG_CONFIG_HOME/pulse/cookie` (or `~/.config/pulse/cookie`)
3. `~/.pulse-cookie`

Capta reads at most 256 bytes per file, skips pipes and devices, and never writes a cookie.
If it can't read a full cookie, it sends 256 zero bytes. The pipewire-pulse server checks
only the length. PulseAudio uses the socket credentials to admit clients running as the same
user as the server.

### The protocol

Capta uses protocol version 35 (PulseAudio 15) and accepts servers that support version 22
or later. It offers neither shared memory nor memfd, so the server sends audio inline over
the socket.

| Request | When |
|---|---|
| `AUTH`, `SET_CLIENT_NAME` | Every connection. `open()` sets `application.name` to `Options::app_name`. `devices()` uses the program name. |
| `GET_SERVER_INFO` | Every connection to get the name of the default source |
| `GET_SOURCE_INFO_LIST` | `devices()` excludes output monitors from the list |
| `GET_SOURCE_INFO` | `open()` requests the device description |
| `CREATE_RECORD_STREAM` | `open()` starts recording |

Capta requests mono little-endian `f32` samples at `Options::sample_rate`. The server mixes
down and resamples the audio. Capta asks for a 2 s buffer and `Options::piece` of audio per
packet. The stream adjusts the source latency to match the packet size. If you omit the
device name, the stream records from the default source and follows changes to the default.

| Event | Effect |
|---|---|
| `RECORD_STREAM_KILLED` | The capture ends with `Disconnected` |
| `RECORD_STREAM_SUSPENDED` | The stall timer stops while the stream is suspended and resets when it resumes |
| `RECORD_STREAM_MOVED` | Recording moves to the new source. The new source may be suspended. |

Each value starts with a type byte, so Capta can skip fields it doesn't need regardless of
their contents. Capta reads fields added after version 22 only if the negotiated version
includes them. It reports a protocol error for packet bodies over 16 MiB, unsolicited replies,
or audio in shared memory. If a sample spans two packets, Capta saves the first part until
the rest arrives.

## Startup lifecycle

On a desktop, `devices` and `open` usually take tens to hundreds of milliseconds. Keep these
calls off the UI thread and the worker threads of an async runtime.

### Deadline

Each call has a single 3 s deadline for startup. On Linux the clock starts after Capta
looks up the server and cookie paths. The deadline covers reading the cookie, connecting,
and exchanging all requests and replies. It applies even if the server sends one byte at a
time. On Windows and macOS the 3 s cover listing the devices or finding, opening, and
starting the selected device.

### Admission

The standard library can't set a timeout on every operation. Connecting to a Unix socket,
reading a file on an unresponsive filesystem, or calling a stalled audio driver can all block.
Capta runs that work on a separate startup thread.

Each process has four permits for startup threads. Capta must acquire a permit before
starting a thread. If all four are in use, the caller waits for one until the deadline and
returns `Stalled` if none becomes available. The thread holds its permit through startup and
cleanup even if it panics.

### Cancellation

The startup thread checks the deadline before each phase and stops if time has run out.

- On Linux it checks before reading the cookie and before each connection attempt. The
  caller's thread handles the protocol requests. It checks the deadline before each read or
  write and rejects even a buffered reply if the deadline has already passed.
- On Windows and macOS it checks before reading each device in a list, opening the device in
  the requested format, and starting it. If the system rejects the format, the thread also
  checks before querying the device's own sample rate and before retrying at that rate.

### Acceptance

The first decision by the startup thread or the caller is final.

- If the startup thread finishes before the deadline, it commits to sending the result to
  the caller.
- If the thread finishes too late or the caller times out first, the caller returns `Stalled`
  without waiting any longer.

The deadline applies to the decision. If the startup thread pauses between committing to a
result and sending it, the caller still waits for delivery even past the deadline.

The startup thread cleans up a late result before releasing its permit. It closes the socket
or stops the stream before any audio reaches `on_audio`.

## Recording

Each capture has one thread. The `Capture` handle shares only a stop flag and a way to wake
that thread. Capta takes no locks.

| System | The capture thread owns | How `Capture` wakes it |
|---|---|---|
| Linux | Unix socket | Shuts down a clone of the socket |
| Windows | Audio client | Signals an event through a duplicate handle |
| macOS | Audio Queue | Unparks the thread through its handle |

Both `on_audio` and `on_error` run on the capture thread. Pass the samples on and return
promptly from `on_audio`. The system drops audio once its 2 s buffer fills.

Dropping `Capture` sets the stop flag, wakes the thread immediately, and joins it. The drop
waits for at most one callback in progress, so neither callback may wait for the thread
dropping `Capture`. No callback runs after the join. If a callback drops its own `Capture`,
the drop skips the join.

The capture ends with `Stalled` after 5 s without decoded samples. Events and partial packets
don't count as audio. The timer restarts when `on_audio` returns, so time spent in the
callback doesn't count toward the timeout. On Linux the timer stops while the stream is
suspended.

On Windows and macOS the device starts before the startup thread hands the result to the
caller. The capture thread waits for the decision before reading the buffered audio. This
lets `on_audio` receive the recording from the start in pieces of exactly `Options::piece`.

## Errors

`on_error` runs at most once. `on_audio` never runs after it. Each error has a kind and a
lowercase detail for logs.

| Kind | Cause |
|---|---|
| `NoDevice` | No microphone is available or none matches the requested id |
| `NoServer` | No sound server answers or the Windows or macOS audio service isn't running |
| `Busy` | Another program has the device |
| `PermissionDenied` | The server rejected the login, the user can't connect to the socket, or the system denied microphone access |
| `Disconnected` | The server closed the connection or ended the stream, or the device disconnected |
| `Stalled` | Startup took more than 3 s or no audio arrived for 5 s |
| `Overrun` | Lost audio left a gap in the recording (macOS and Windows) |
| `Protocol` | Capta couldn't read a response from the server or the system |
| `Unsupported` | Capta doesn't support the requested rate, piece length, network server, or protocol version |
| `Io` | An operating system call failed |

## Windows

Capta uses WASAPI and calls ole32.dll and kernel32.dll directly. The linker binds both DLLs
by name (`raw-dylib`), so you don't need an import library or the Windows SDK to build Capta.

`devices()` lists capture endpoints that are present and enabled. It marks the default
endpoint for the console role. Each device id consists of `wasapi:` followed by the endpoint
id. The device name is the endpoint's friendly name.

The capture thread enters COM's multithreaded apartment and initializes an `IAudioClient`
on the endpoint in shared mode. It requests mono 32-bit floats at `Options::sample_rate`.
The `AUTOCONVERTPCM` and `SRC_DEFAULT_QUALITY` flags tell the audio engine to mix down and
resample. If the engine rejects the rate, Capta retries with a new client at the engine's
own rate and passes that rate to `on_audio`.

Capta polls the stream instead of using event notifications so the engine keeps the
requested 2 s buffer. The capture thread reads all available packets every 5 ms or as soon
after that as the system timer allows. Between polls it waits on an event. Only the
`Capture` handle signals the event. It does so on drop to end the wait.

| Packet | Effect |
|---|---|
| Marked as following a gap | The capture ends with `Overrun`. Capta ignores the flag on the first packet because Windows leaves it undefined. |
| Marked silent | Capta delivers silence regardless of the packet contents |
| Larger than the engine buffer or over 6,144,000 bytes | The capture ends with `Protocol` |

Capta also reports `Protocol` if the system lists more than 4096 endpoints or the engine
buffer holds more than 4 s of audio at 384 kHz.

If you open the default endpoint, the capture stays on that endpoint even if the default
changes. The capture ends with `Disconnected` if the endpoint disappears.

## macOS

Capta records through Core Audio. It calls the CoreFoundation, CoreAudio, and AudioToolbox
frameworks directly.

`devices()` lists devices with an input stream and marks the default input device. Each id
consists of `coreaudio:` followed by the device UID. The device name comes from Core Audio.
On macOS and Windows, device ids and names are unchanged from Capta 0.1. The prefix is
case-insensitive, but the UID or Windows endpoint id must match exactly.

The capture thread creates an Audio Queue for mono 32-bit floats at `Options::sample_rate`.
The queue converts the device's audio format and sample rate without changing the device's
own rate. If the queue rejects the requested rate, Capta retries at the device's nominal rate
and passes that rate to `on_audio`.

Capta sets each queue buffer's duration to `Options::piece` within a range of 10 to 100 ms.
It allocates enough buffers for 2 s of audio. For each filled buffer the queue runs a
callback on its own thread. The callback copies the samples into a ring buffer and returns
the original buffer to the queue. The ring holds 2 s of audio plus one queue buffer.

The callback takes no locks, allocates nothing, and doesn't wake the capture thread. The
capture thread polls the ring every 5 ms.

The capture ends with `Overrun` if the capture thread falls behind and the ring runs out of
space. Capta also reports `Overrun` if the queue drops audio and leaves a gap between the
end of one buffer and the start of the next. It allows for a drift of 1 ms plus one frame.

Apple's documentation doesn't rule out simultaneous callbacks. If two callbacks try to add
samples at once, Capta can't tell which samples came first and ends the capture with
`Protocol`. Every 250 ms the capture thread checks that the device is still present. If the
device disappears, the capture ends with `Disconnected`.

The first time a program records audio, macOS asks the user for permission to use the
microphone. Capta can't read the user's answer and reports `PermissionDenied` only if Core
Audio does.

## Safety

Capta forbids `unsafe` code on Linux. On Windows and macOS it uses `unsafe` only for system
calls in `src/wasapi/com.rs` and `src/coreaudio/ffi.rs`.
[Why this is safe](why-this-is-safe.md) explains why each block is sound.

## Tests

On Linux, `cargo test` runs the client against a fake server that replays replies recorded
from pipewire-pulse 1.6.2 (`tests/fixtures/`). Run `cargo test -- --ignored` to record from
the machine's default microphone.

CI runs both commands on Linux, macOS, and Windows. It plays a 440 Hz tone through a
loopback device and sets `CAPTA_TEST_TONE=440` to check for that tone in the recording.
