//! The Windows and macOS backends share startup deadlines, error handling, and limits on
//! values reported by the system. Both use `Pieces` to group samples for `on_audio`.

use std::time::Duration;

use crate::startup::Late;
use crate::{Error, ErrorKind};

/// The timeout for listing devices or opening one. It applies to the entire operation.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(3);

/// The time without audio before a running capture fails with `Stalled`.
pub(crate) const STALL: Duration = Duration::from_secs(5);

/// Converts a startup failure into an error for the operation in `doing`.
pub(crate) fn late_error(late: Late, doing: &str) -> Error {
    let allowed = TIMEOUT.as_secs_f32();
    match late {
        Late::Deadline => Error::new(
            ErrorKind::Stalled,
            format!("{doing} took more than the {allowed:.1} s allowed"),
        ),
        Late::Crowded => Error::new(
            ErrorKind::Stalled,
            format!("earlier starts were still waiting on the audio system after {allowed:.1} s"),
        ),
        Late::Failed => Error::new(ErrorKind::Io, format!("the thread {doing} failed")),
    }
}

/// Returns an error for a startup that timed out between phases.
pub(crate) fn too_slow() -> Error {
    Error::new(ErrorKind::Stalled, "opening the device took too long")
}

/// Returns an error for a capture that received no audio for [`STALL`].
pub(crate) fn stalled() -> Error {
    Error::new(
        ErrorKind::Stalled,
        format!("the device sent no audio for {:.1} s", STALL.as_secs_f32()),
    )
}

pub(crate) fn overrun() -> Error {
    Error::new(
        ErrorKind::Overrun,
        "audio was lost, so the recording has a gap",
    )
}

/// Returns the device id after the system prefix in a public id. For example, `wasapi` is
/// the prefix in `wasapi:{0.0.1.00000000}.{…}`.
pub(crate) fn parse_id<'a>(id: &'a str, prefix: &str) -> Option<&'a str> {
    let (host, device) = id.split_once(':')?;
    (host.eq_ignore_ascii_case(prefix) && !device.is_empty()).then_some(device)
}

/// Checks whether the public id identifies `device`. The prefix is case-insensitive but the
/// device id must match exactly.
pub(crate) fn names_device(id: &str, prefix: &str, device: &str) -> bool {
    parse_id(id, prefix) == Some(device)
}

/// Returns the frame count for `time` at `rate` with a minimum of one frame.
pub(crate) fn frames_in(rate: u32, time: Duration) -> usize {
    let frames = (u128::from(rate) * time.as_nanos() / 1_000_000_000).max(1);
    usize::try_from(frames).unwrap_or(usize::MAX)
}

/// The maximum number of devices in a list from the system.
pub(crate) const MAX_DEVICES: usize = 4096;

/// The maximum recording rate in Hz.
pub(crate) const MAX_RATE: u32 = 384_000;

#[cfg(any(test, target_os = "windows"))]
pub(crate) fn bounded(count: u32, max: usize) -> Option<usize> {
    usize::try_from(count).ok().filter(|&count| count <= max)
}

/// Returns the size of `frames` frames at `frame_bytes` bytes per frame. Returns `None` if
/// the size exceeds `limit` or the maximum byte length of a slice (`isize::MAX`).
#[cfg(any(test, target_os = "windows"))]
pub(crate) fn byte_length(frames: u32, frame_bytes: usize, limit: usize) -> Option<usize> {
    usize::try_from(frames)
        .ok()?
        .checked_mul(frame_bytes)
        .filter(|&length| length <= limit && length <= isize::MAX.unsigned_abs())
}

/// Calls `visit` for each index in `0..count` until it returns false. Checks before each
/// call and returns an error if startup has ended.
pub(crate) fn visit(
    count: usize,
    is_over: &dyn Fn() -> bool,
    mut visit: impl FnMut(usize) -> Result<bool, Error>,
) -> Result<(), Error> {
    for index in 0..count {
        if is_over() {
            return Err(too_slow());
        }
        if !visit(index)? {
            break;
        }
    }
    Ok(())
}

/// The reason an attempt to open a device at a given rate failed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Attempt<E> {
    /// Startup ended before the next phase could begin.
    Late,
    Failed(E),
}

/// Calls `attempt` at `rate`. If the system rejects the rate, calls `own_rate` and retries
/// at the device's rate if it's different and in range. Checks that startup is still in
/// progress before each attempt and before the query. Returns the result and its rate.
pub(crate) fn open_at_rate<T, E>(
    rate: u32,
    is_over: &dyn Fn() -> bool,
    mut attempt: impl FnMut(u32) -> Result<T, Attempt<E>>,
    refuses_rate: impl Fn(&E) -> bool,
    own_rate: impl FnOnce() -> Result<u32, E>,
) -> Result<(T, u32), Attempt<E>> {
    if is_over() {
        return Err(Attempt::Late);
    }
    let refusal = match attempt(rate) {
        Ok(opened) => return Ok((opened, rate)),
        Err(Attempt::Failed(error)) if refuses_rate(&error) => error,
        Err(other) => return Err(other),
    };
    if is_over() {
        return Err(Attempt::Late);
    }
    let own = own_rate().map_err(Attempt::Failed)?;
    if own == rate || !(1..=MAX_RATE).contains(&own) {
        return Err(Attempt::Failed(refusal));
    }
    if is_over() {
        return Err(Attempt::Late);
    }
    attempt(own).map(|opened| (opened, own))
}

/// A timeline that uses the start time of each buffer to detect missing samples.
#[cfg(any(test, target_os = "macos"))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Timeline {
    next: Option<f64>,
    tolerance: f64,
}

#[cfg(any(test, target_os = "macos"))]
impl Timeline {
    /// Resumes the timeline with `next` as the expected start of the next buffer if known.
    /// Allows up to `tolerance` frames of drift from the end of the previous buffer.
    pub(crate) fn resume(next: Option<f64>, tolerance: f64) -> Timeline {
        Timeline { next, tolerance }
    }

    pub(crate) fn next(&self) -> Option<f64> {
        self.next
    }

    /// Updates the timeline for a buffer of `frames` starting at sample time `start`.
    /// Returns false if there's a gap after the last buffer. A backward jump in time
    /// restarts the timeline.
    pub(crate) fn follows(&mut self, start: f64, frames: usize) -> bool {
        let follows = self.next.is_none_or(|next| start <= next + self.tolerance);
        self.next = Some(start + frames as f64);
        follows
    }
}

/// A sample queue with one producer thread and one consumer thread. It takes no locks and
/// allocates nothing after construction.
#[cfg(any(test, target_os = "macos"))]
pub(crate) struct Ring {
    slots: Box<[std::sync::atomic::AtomicU32]>,
    /// The running totals of samples pushed and popped.
    pushed: std::sync::atomic::AtomicUsize,
    popped: std::sync::atomic::AtomicUsize,
}

#[cfg(any(test, target_os = "macos"))]
impl Ring {
    pub(crate) fn new(capacity: usize) -> Ring {
        use std::sync::atomic::{AtomicU32, AtomicUsize};
        Ring {
            slots: (0..capacity.max(1)).map(|_| AtomicU32::new(0)).collect(),
            pushed: AtomicUsize::new(0),
            popped: AtomicUsize::new(0),
        }
    }

    /// Adds all of `samples` and returns true if they fit. Otherwise returns false without
    /// adding any samples.
    pub(crate) fn push(&self, samples: impl ExactSizeIterator<Item = f32>) -> bool {
        use std::sync::atomic::Ordering;
        let pushed = self.pushed.load(Ordering::Relaxed);
        let popped = self.popped.load(Ordering::Acquire);
        let free = self.slots.len().saturating_sub(pushed.wrapping_sub(popped));
        let count = samples.len();
        if count > free {
            return false;
        }
        for (offset, sample) in samples.enumerate() {
            let slot = pushed.wrapping_add(offset) % self.slots.len();
            self.slots[slot].store(sample.to_bits(), Ordering::Relaxed);
        }
        self.pushed
            .store(pushed.wrapping_add(count), Ordering::Release);
        true
    }

    /// Moves all queued samples into `out`.
    pub(crate) fn pop_into(&self, out: &mut Vec<f32>) {
        use std::sync::atomic::Ordering;
        let popped = self.popped.load(Ordering::Relaxed);
        let pushed = self.pushed.load(Ordering::Acquire);
        let count = pushed.wrapping_sub(popped);
        out.extend((0..count).map(|offset| {
            let slot = popped.wrapping_add(offset) % self.slots.len();
            f32::from_bits(self.slots[slot].load(Ordering::Relaxed))
        }));
        self.popped.store(pushed, Ordering::Release);
    }
}

/// A buffer that groups samples into fixed-length pieces for `on_audio`.
pub(crate) struct Pieces {
    length: usize,
    samples: Vec<f32>,
}

impl Pieces {
    pub(crate) fn new(length: usize) -> Pieces {
        let length = length.max(1);
        Pieces {
            length,
            samples: Vec::with_capacity(length.saturating_mul(2)),
        }
    }

    pub(crate) fn extend(&mut self, samples: impl IntoIterator<Item = f32>) {
        self.samples.extend(samples);
    }

    /// Calls `deliver` for each complete piece until it returns false. Keeps the rest.
    pub(crate) fn deliver(&mut self, mut deliver: impl FnMut(&[f32]) -> bool) {
        let mut used = 0;
        for piece in self.samples.chunks_exact(self.length) {
            used += self.length;
            if !deliver(piece) {
                break;
            }
        }
        self.samples.drain(..used);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_have_one_length_and_keep_the_rest() {
        let mut pieces = Pieces::new(3);
        let mut heard = Vec::new();
        pieces.extend([1.0, 2.0]);
        pieces.deliver(|piece| {
            heard.push(piece.to_vec());
            true
        });
        assert!(heard.is_empty());
        pieces.extend([3.0, 4.0, 5.0, 6.0, 7.0]);
        pieces.deliver(|piece| {
            heard.push(piece.to_vec());
            true
        });
        assert_eq!(heard, [[1.0, 2.0, 3.0], [4.0, 5.0, 6.0]]);
        pieces.extend([8.0, 9.0]);
        pieces.deliver(|piece| {
            heard.push(piece.to_vec());
            true
        });
        assert_eq!(heard[2], [7.0, 8.0, 9.0]);
    }

    #[test]
    fn delivery_stops_when_asked_and_resumes_later() {
        let mut pieces = Pieces::new(2);
        pieces.extend([1.0, 2.0, 3.0, 4.0, 5.0]);
        let mut heard = Vec::new();
        pieces.deliver(|piece| {
            heard.push(piece.to_vec());
            false
        });
        assert_eq!(heard, [[1.0, 2.0]]);
        pieces.deliver(|piece| {
            heard.push(piece.to_vec());
            true
        });
        assert_eq!(heard, [[1.0, 2.0], [3.0, 4.0]]);
    }

    #[test]
    fn a_piece_holds_at_least_one_frame() {
        assert_eq!(frames_in(16_000, Duration::from_millis(20)), 320);
        assert_eq!(frames_in(48_000, Duration::from_millis(20)), 960);
        assert_eq!(frames_in(10, Duration::from_millis(1)), 1);
        let mut pieces = Pieces::new(0);
        pieces.extend([1.0]);
        let mut count = 0;
        pieces.deliver(|_| {
            count += 1;
            true
        });
        assert_eq!(count, 1);
    }

    #[test]
    fn a_timeline_notices_missing_frames() {
        let mut timeline = Timeline::resume(None, 2.0);
        assert!(timeline.follows(1_000.0, 320));
        assert!(timeline.follows(1_320.0, 320));
        // Resampling can cause this much drift.
        assert!(timeline.follows(1_641.5, 320));
        assert!(!timeline.follows(2_600.0, 320), "a gap of 640 frames");
        assert!(timeline.follows(2_920.0, 320));
        assert!(timeline.follows(10.0, 320), "a timeline that starts over");
        assert_eq!(timeline.next(), Some(330.0));
        let mut resumed = Timeline::resume(timeline.next(), 2.0);
        assert!(!resumed.follows(400.0, 320));
    }

    #[test]
    fn a_ring_keeps_order_and_refuses_what_doesnt_fit() {
        let ring = Ring::new(4);
        let mut out = Vec::new();
        assert!(ring.push([1.0, 2.0, 3.0].into_iter()));
        assert!(
            !ring.push([4.0, 5.0].into_iter()),
            "five samples in four slots"
        );
        ring.pop_into(&mut out);
        assert_eq!(out, [1.0, 2.0, 3.0]);
        // Wrap around the end of the ring.
        assert!(ring.push([4.0, 5.0, 6.0, 7.0].into_iter()));
        ring.pop_into(&mut out);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0]);
        ring.pop_into(&mut out);
        assert_eq!(out.len(), 7);
    }

    #[test]
    fn a_ring_carries_samples_between_threads() {
        let ring = std::sync::Arc::new(Ring::new(64));
        let pushing = std::sync::Arc::clone(&ring);
        let pusher = std::thread::spawn(move || {
            let mut next = 0u32;
            while next < 10_000 {
                if pushing.push((next..next + 7).map(|n| n as f32)) {
                    next += 7;
                } else {
                    std::thread::yield_now();
                }
            }
        });
        let mut out = Vec::new();
        while out.len() < 10_003 {
            ring.pop_into(&mut out);
            std::thread::yield_now();
        }
        pusher.join().unwrap();
        assert!(
            out.iter()
                .enumerate()
                .all(|(n, &sample)| sample == n as f32)
        );
    }

    #[test]
    fn counts_from_the_system_have_a_limit() {
        assert_eq!(bounded(0, MAX_DEVICES), Some(0));
        assert_eq!(bounded(4096, MAX_DEVICES), Some(4096));
        assert_eq!(bounded(4097, MAX_DEVICES), None);
        assert_eq!(bounded(u32::MAX, MAX_DEVICES), None);
    }

    #[test]
    fn packet_lengths_stay_within_their_limit_and_fit_a_slice() {
        assert_eq!(byte_length(320, 4, 1 << 20), Some(1280));
        assert_eq!(byte_length(0, 4, 1 << 20), Some(0));
        assert_eq!(byte_length(262_144, 4, 1 << 20), Some(1 << 20));
        assert_eq!(byte_length(262_145, 4, 1 << 20), None);
        assert_eq!(byte_length(u32::MAX, 4, usize::MAX), {
            // The length fits a slice on 64-bit systems but overflows on 32-bit systems.
            (u32::MAX as u64 * 4 <= isize::MAX as u64).then(|| u32::MAX as usize * 4)
        });
        // On a 32-bit system a slice holds at most i32::MAX bytes.
        let limit = i32::MAX as usize;
        assert_eq!(byte_length(0x1FFF_FFFF, 4, limit), Some(0x7FFF_FFFC));
        assert_eq!(byte_length(0x2000_0000, 4, limit), None);
    }

    #[test]
    fn a_visit_stops_once_the_startup_is_over() {
        let over = std::cell::Cell::new(false);
        let mut visited = Vec::new();
        let result = visit(3, &|| over.get(), |index| {
            visited.push(index);
            // Reading the first device took longer than the deadline allowed.
            over.set(true);
            Ok(true)
        });
        assert_eq!(visited, [0]);
        assert_eq!(result.unwrap_err().kind(), ErrorKind::Stalled);

        let mut visited = Vec::new();
        visit(5, &|| false, |index| {
            visited.push(index);
            Ok(index < 1)
        })
        .unwrap();
        assert_eq!(visited, [0, 1], "a visit that found what it wanted stops");
    }

    type Opening = Result<(u32, u32), Attempt<&'static str>>;

    /// Simulates opening a device and records the calls. The device rejects the rates in
    /// `refused` and reports `own_rate` as its sample rate.
    fn open_with(
        rate: u32,
        refused: &[u32],
        own_rate: Result<u32, &'static str>,
        over_after: usize,
    ) -> (Opening, Vec<String>) {
        let calls = std::cell::RefCell::new(Vec::new());
        let checks = std::cell::Cell::new(0);
        let is_over = || {
            checks.set(checks.get() + 1);
            checks.get() > over_after
        };
        let result = open_at_rate(
            rate,
            &is_over,
            |rate| {
                calls.borrow_mut().push(format!("open at {rate}"));
                if refused.contains(&rate) {
                    Err(Attempt::Failed("refused"))
                } else {
                    Ok(rate)
                }
            },
            |error| *error == "refused",
            || {
                calls.borrow_mut().push("ask for the rate".into());
                own_rate
            },
        );
        (result, calls.into_inner())
    }

    #[test]
    fn a_refused_rate_falls_back_to_the_devices_own() {
        let (result, calls) = open_with(16_000, &[16_000], Ok(48_000), usize::MAX);
        assert_eq!(result, Ok((48_000, 48_000)));
        assert_eq!(
            calls,
            ["open at 16000", "ask for the rate", "open at 48000"]
        );
        let (result, _) = open_with(16_000, &[], Ok(48_000), usize::MAX);
        assert_eq!(result, Ok((16_000, 16_000)));
    }

    #[test]
    fn a_refusal_that_comes_late_starts_no_fallback() {
        let (result, calls) = open_with(16_000, &[16_000], Ok(48_000), 1);
        assert_eq!(result, Err(Attempt::Late));
        assert_eq!(calls, ["open at 16000"]);
        let (result, calls) = open_with(16_000, &[16_000], Ok(48_000), 2);
        assert_eq!(result, Err(Attempt::Late));
        assert_eq!(calls, ["open at 16000", "ask for the rate"]);
        let (result, calls) = open_with(16_000, &[16_000], Ok(48_000), 0);
        assert_eq!(result, Err(Attempt::Late));
        assert!(calls.is_empty());
    }

    #[test]
    fn a_fallback_that_cant_help_keeps_the_first_refusal() {
        for own in [Ok(16_000), Ok(0), Ok(MAX_RATE + 1)] {
            let (result, calls) = open_with(16_000, &[16_000], own, usize::MAX);
            assert_eq!(result, Err(Attempt::Failed("refused")));
            assert_eq!(calls, ["open at 16000", "ask for the rate"]);
        }
        let (result, _) = open_with(16_000, &[16_000], Err("no rate"), usize::MAX);
        assert_eq!(result, Err(Attempt::Failed("no rate")));
        let (result, _) = open_with(16_000, &[16_000, 48_000], Ok(48_000), usize::MAX);
        assert_eq!(result, Err(Attempt::Failed("refused")));
    }

    #[test]
    fn a_device_is_named_by_its_own_id_in_any_prefix_case() {
        assert!(names_device(
            "coreaudio:Fixture-UID",
            "coreaudio",
            "Fixture-UID"
        ));
        assert!(names_device(
            "COREAUDIO:Fixture-UID",
            "coreaudio",
            "Fixture-UID"
        ));
        assert!(names_device(
            "CoreAudio:Fixture-UID",
            "coreaudio",
            "Fixture-UID"
        ));
        assert!(!names_device(
            "coreaudio:fixture-uid",
            "coreaudio",
            "Fixture-UID"
        ));
        assert!(!names_device(
            "wasapi:Fixture-UID",
            "coreaudio",
            "Fixture-UID"
        ));
        assert!(!names_device("Fixture-UID", "coreaudio", "Fixture-UID"));
    }

    #[test]
    fn ids_name_their_system() {
        assert_eq!(
            parse_id("wasapi:{0.0.1}.{a}", "wasapi"),
            Some("{0.0.1}.{a}")
        );
        assert_eq!(parse_id("WASAPI:x", "wasapi"), Some("x"));
        assert_eq!(
            parse_id("coreaudio:Fixture:UID", "coreaudio"),
            Some("Fixture:UID")
        );
        assert_eq!(parse_id("coreaudio:x", "wasapi"), None);
        assert_eq!(parse_id("wasapi:", "wasapi"), None);
        assert_eq!(parse_id("no prefix", "wasapi"), None);
    }
}
