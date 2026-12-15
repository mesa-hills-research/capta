<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/mesa-hills-research/capta/main/assets/readme-header-dark.svg">
    <img src="https://raw.githubusercontent.com/mesa-hills-research/capta/main/assets/readme-header-light.svg" alt="Capta" width="293">
  </picture>
</h1>

Capta records audio from a microphone in pure Rust with no dependencies. The system mixes
input channels down to mono and resamples the audio to the rate you request. If Windows or
macOS rejects that rate, Capta tries the device's own rate instead.

On Linux, Capta uses the PulseAudio native protocol over a Unix socket. You can build it
without a C library or a system development package like `libasound2-dev`. Capta calls the
system libraries directly on Windows (WASAPI) and macOS (Core Audio).

<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="https://raw.githubusercontent.com/mesa-hills-research/capta/main/docs/images/capta-demo.png">
  <img src="https://raw.githubusercontent.com/mesa-hills-research/capta/main/docs/images/capta-demo.gif" alt="A level meter in the terminal draws bars to show the volume as Capta records a spoken sentence." width="830">
</picture>

## Install

```text
cargo add capta
```

On Linux you need PulseAudio or PipeWire with pipewire-pulse. The desktop editions of
Ubuntu, Fedora, and Debian run one of these by default. Flatpak apps need `--socket=pulseaudio`.

## Record

```rust
let capture = capta::open(
    &capta::Options::default(),
    |samples, rate| {
        // Mono f32 samples at `rate` Hz, 20 ms at a time. Hand them on and return.
    },
    |error| eprintln!("The microphone stopped ({error})."),
)?;
// It records until `capture` is dropped.
```

This records from the system's default input device at 16 kHz. To choose another microphone,
call `capta::devices()` to list the inputs and set `Options::device` to the microphone's id.

Call `open` off the UI thread. It blocks until recording starts or fails. This usually takes
tens to hundreds of milliseconds. The timeout is 3 s.

To record five seconds of audio to a WAV file, run the example:

```text
cargo run --example capta-record -- speech.wav 5
```

[How it works](docs/how-it-works.md) covers the protocol, threads, errors, and platform
backends. [Why this is safe](docs/why-this-is-safe.md) explains each `unsafe` block.

## Licence

MIT or Apache-2.0, at your option.
