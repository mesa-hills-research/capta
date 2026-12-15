//! Safe wrappers for the parts of Core Foundation, Core Audio, and Audio Toolbox that Capta
//! uses. The declarations come from the macOS SDK headers and are written by hand.
//!
//! The callback for a [`Queue`] runs on an Audio Toolbox thread. It takes no locks, allocates
//! nothing, and calls only the queue. See docs/why-this-is-safe.md for the safety argument
//! for each `unsafe` block.

use std::ffi::{c_char, c_void};
use std::mem::offset_of;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::native::{MAX_DEVICES, Ring, Timeline};

pub(crate) type OsStatus = i32;
pub(crate) type AudioObjectId = u32;
type CfIndex = isize;
type CfStringRef = *const c_void;
type CfRunLoopRef = *mut c_void;
type AudioQueueRef = *mut c_void;

const SYSTEM_OBJECT: AudioObjectId = 1;
const UNKNOWN_OBJECT: AudioObjectId = 0;

/// Converts a four-character code from the headers to its numeric value.
const fn code(text: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*text)
}

const SCOPE_GLOBAL: u32 = code(b"glob");
const SCOPE_INPUT: u32 = code(b"inpt");
const ELEMENT_MAIN: u32 = 0;
const HARDWARE_DEVICES: u32 = code(b"dev#");
const HARDWARE_DEFAULT_INPUT_DEVICE: u32 = code(b"dIn ");
const DEVICE_UID: u32 = code(b"uid ");
const OBJECT_NAME: u32 = code(b"lnam");
const DEVICE_STREAMS: u32 = code(b"stm#");
const DEVICE_IS_ALIVE: u32 = code(b"livn");
const DEVICE_NOMINAL_SAMPLE_RATE: u32 = code(b"nsrt");
const QUEUE_CURRENT_DEVICE: u32 = code(b"aqcd");
const FORMAT_LINEAR_PCM: u32 = code(b"lpcm");
/// Native-endian floats with `kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked`.
const FORMAT_FLAGS_FLOAT_PACKED: u32 = 1 | 8;
/// `kAudioTimeStampSampleTimeValid`.
const SAMPLE_TIME_VALID: u32 = 1;
const STRING_ENCODING_UTF8: u32 = 0x0800_0100;
/// The maximum string buffer size in bytes.
const MAX_STRING_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    Status(OsStatus),
    /// The system returned a value of the wrong size or type.
    Malformed(&'static str),
}

fn check(status: OsStatus) -> Result<(), Failure> {
    if status == 0 {
        Ok(())
    } else {
        Err(Failure::Status(status))
    }
}

#[repr(C)]
struct PropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

/// `AudioStreamBasicDescription`.
#[repr(C)]
struct StreamDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

/// The `SMPTETime` field of a timestamp.
#[repr(C)]
struct SmpteTime {
    subframes: i16,
    subframe_divisor: i16,
    counter: u32,
    kind: u32,
    flags: u32,
    hours: i16,
    minutes: i16,
    seconds: i16,
    frames: i16,
}

/// An `AudioTimeStamp`. [`read_start`] checks the flags before reading the sample time.
/// It reads the sample time only if valid and ignores all other fields.
#[repr(C)]
struct TimeStamp {
    sample_time: f64,
    host_time: u64,
    rate_scalar: f64,
    word_clock_time: u64,
    smpte_time: SmpteTime,
    flags: u32,
    reserved: u32,
}

/// An `AudioQueueBuffer`. [`read_filled`] reads only the fields the queue sets for PCM
/// recording. Capta never reads the whole struct.
#[repr(C)]
struct QueueBuffer {
    capacity: u32,
    data: *mut c_void,
    byte_size: u32,
    user_data: *mut c_void,
    packet_description_capacity: u32,
    packet_descriptions: *mut c_void,
    packet_description_count: u32,
}

/// `AudioQueueInputCallback`.
type InputCallback = extern "C" fn(
    *mut c_void,
    AudioQueueRef,
    *mut QueueBuffer,
    *const TimeStamp,
    u32,
    *const c_void,
);

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(object: *const c_void);
    fn CFStringCreateWithBytes(
        allocator: *const c_void,
        bytes: *const u8,
        length: CfIndex,
        encoding: u32,
        is_external_representation: u8,
    ) -> CfStringRef;
    fn CFStringGetLength(string: CfStringRef) -> CfIndex;
    fn CFStringGetMaximumSizeForEncoding(length: CfIndex, encoding: u32) -> CfIndex;
    fn CFStringGetCString(
        string: CfStringRef,
        buffer: *mut c_char,
        size: CfIndex,
        encoding: u32,
    ) -> u8;
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(
        object: AudioObjectId,
        address: *const PropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
    ) -> OsStatus;
    fn AudioObjectGetPropertyData(
        object: AudioObjectId,
        address: *const PropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> OsStatus;
}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioQueueNewInput(
        format: *const StreamDescription,
        callback: InputCallback,
        user_data: *mut c_void,
        run_loop: CfRunLoopRef,
        run_loop_mode: CfStringRef,
        flags: u32,
        queue: *mut AudioQueueRef,
    ) -> OsStatus;
    fn AudioQueueSetProperty(
        queue: AudioQueueRef,
        property: u32,
        data: *const c_void,
        size: u32,
    ) -> OsStatus;
    fn AudioQueueAllocateBuffer(
        queue: AudioQueueRef,
        size: u32,
        buffer: *mut *mut QueueBuffer,
    ) -> OsStatus;
    fn AudioQueueEnqueueBuffer(
        queue: AudioQueueRef,
        buffer: *mut QueueBuffer,
        descriptions: u32,
        description: *const c_void,
    ) -> OsStatus;
    fn AudioQueueStart(queue: AudioQueueRef, start_time: *const TimeStamp) -> OsStatus;
    fn AudioQueueDispose(queue: AudioQueueRef, immediate: u8) -> OsStatus;
}

/// A property type that accepts every bit pattern of its size.
trait Plain: Copy {
    const ZERO: Self;
}

impl Plain for u32 {
    const ZERO: u32 = 0;
}

impl Plain for f64 {
    const ZERO: f64 = 0.0;
}

impl Plain for CfStringRef {
    const ZERO: CfStringRef = ptr::null();
}

fn address(selector: u32, scope: u32) -> PropertyAddress {
    PropertyAddress {
        selector,
        scope,
        element: ELEMENT_MAIN,
    }
}

fn property<T: Plain>(object: AudioObjectId, selector: u32, scope: u32) -> Result<T, Failure> {
    let address = address(selector, scope);
    let mut value = T::ZERO;
    let expected = size_of::<T>() as u32;
    let mut size = expected;
    // SAFETY: `address` is a valid property address without a qualifier. The `T` in `value`
    // has room for `size` bytes. The call writes at most that many and updates `size` with
    // the number of bytes written.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            &address,
            0,
            ptr::null(),
            &mut size,
            (&raw mut value).cast(),
        )
    };
    check(status)?;
    if size != expected {
        return Err(Failure::Malformed("a property of an unexpected size"));
    }
    Ok(value)
}

fn property_size(object: AudioObjectId, selector: u32, scope: u32) -> Result<u32, Failure> {
    let address = address(selector, scope);
    let mut size = 0;
    // SAFETY: `address` is a valid property address without a qualifier. `size` can hold
    // the result.
    let status =
        unsafe { AudioObjectGetPropertyDataSize(object, &address, 0, ptr::null(), &mut size) };
    check(status)?;
    Ok(size)
}

pub(crate) fn devices() -> Result<Vec<AudioObjectId>, Failure> {
    let item = size_of::<AudioObjectId>();
    let size = property_size(SYSTEM_OBJECT, HARDWARE_DEVICES, SCOPE_GLOBAL)?;
    let count = size as usize / item;
    if !(size as usize).is_multiple_of(item) || count > MAX_DEVICES {
        return Err(Failure::Malformed("a device list of an unexpected size"));
    }
    let mut devices = vec![UNKNOWN_OBJECT; count];
    let mut size = (count * item) as u32;
    let address = address(HARDWARE_DEVICES, SCOPE_GLOBAL);
    // SAFETY: `address` is a valid property address without a qualifier. `devices` has room
    // for `size` bytes of device ids. The call writes at most that many bytes and reports
    // how many it wrote.
    let status = unsafe {
        AudioObjectGetPropertyData(
            SYSTEM_OBJECT,
            &address,
            0,
            ptr::null(),
            &mut size,
            devices.as_mut_ptr().cast(),
        )
    };
    check(status)?;
    if !(size as usize).is_multiple_of(item) || size as usize > count * item {
        return Err(Failure::Malformed("a device list of an unexpected size"));
    }
    devices.truncate(size as usize / item);
    Ok(devices)
}

/// Returns the default input device or `None` if the system has none.
pub(crate) fn default_input() -> Result<Option<AudioObjectId>, Failure> {
    let device: u32 = property(SYSTEM_OBJECT, HARDWARE_DEFAULT_INPUT_DEVICE, SCOPE_GLOBAL)?;
    Ok((device != UNKNOWN_OBJECT).then_some(device))
}

pub(crate) fn has_input(device: AudioObjectId) -> Result<bool, Failure> {
    Ok(property_size(device, DEVICE_STREAMS, SCOPE_INPUT)? > 0)
}

/// Returns the device's persistent unique id.
pub(crate) fn uid(device: AudioObjectId) -> Result<String, Failure> {
    let uid = copied_string(device, DEVICE_UID)?;
    uid.text()
        .ok_or(Failure::Malformed("a device UID that isn't valid UTF-8"))
}

pub(crate) fn name(device: AudioObjectId) -> Result<Option<String>, Failure> {
    Ok(copied_string(device, OBJECT_NAME)?.text())
}

pub(crate) fn nominal_rate(device: AudioObjectId) -> Result<f64, Failure> {
    property(device, DEVICE_NOMINAL_SAMPLE_RATE, SCOPE_GLOBAL)
}

pub(crate) fn is_alive(device: AudioObjectId) -> Result<bool, Failure> {
    Ok(property::<u32>(device, DEVICE_IS_ALIVE, SCOPE_GLOBAL)? != 0)
}

/// Reads a string property that the caller must release.
fn copied_string(device: AudioObjectId, selector: u32) -> Result<CfString, Failure> {
    let string: CfStringRef = property(device, selector, SCOPE_GLOBAL)?;
    let string = NonNull::new(string.cast_mut()).ok_or(Failure::Malformed("a null string"))?;
    // SAFETY: AudioHardware.h requires the caller to release every CFType property value.
    // This includes the CFString returned for the UID or name.
    Ok(unsafe { CfString::from_owned(string) })
}

/// An owned reference to a CFString. Dropping the wrapper releases it.
pub(crate) struct CfString(NonNull<c_void>);

impl CfString {
    pub(crate) fn new(text: &str) -> Result<CfString, Failure> {
        let length =
            CfIndex::try_from(text.len()).map_err(|_| Failure::Malformed("a string too long"))?;
        // SAFETY: The call copies `length` bytes of UTF-8 from `text`. A null allocator
        // selects the default allocator.
        let string = unsafe {
            CFStringCreateWithBytes(ptr::null(), text.as_ptr(), length, STRING_ENCODING_UTF8, 0)
        };
        let string = NonNull::new(string.cast_mut())
            .ok_or(Failure::Malformed("a string the system couldn't make"))?;
        // SAFETY: CFStringCreateWithBytes follows the create rule, so the caller owns the
        // string it returns.
        Ok(unsafe { CfString::from_owned(string) })
    }

    /// Takes ownership of a CFString reference.
    ///
    /// # Safety
    ///
    /// The caller must own and transfer one reference to the CFString at `string`.
    unsafe fn from_owned(string: NonNull<c_void>) -> CfString {
        CfString(string)
    }

    fn as_ptr(&self) -> CfStringRef {
        self.0.as_ptr().cast_const()
    }

    /// Returns the string as UTF-8. Returns `None` if the maximum encoded size plus the
    /// terminating NUL exceeds [`MAX_STRING_BYTES`].
    pub(crate) fn text(&self) -> Option<String> {
        // SAFETY: `self` holds a reference to a live CFString.
        let length = unsafe { CFStringGetLength(self.as_ptr()) };
        // SAFETY: The calculation uses only the length and returns kCFNotFound on overflow.
        let most = unsafe { CFStringGetMaximumSizeForEncoding(length, STRING_ENCODING_UTF8) };
        let size = usize::try_from(most).ok()?.checked_add(1)?;
        if size > MAX_STRING_BYTES {
            return None;
        }
        let mut bytes = vec![0u8; size];
        // SAFETY: `self` holds a live CFString. The call writes the string and a terminating
        // NUL within the `size` bytes available in `bytes` or fails.
        let copied = unsafe {
            CFStringGetCString(
                self.as_ptr(),
                bytes.as_mut_ptr().cast(),
                size as CfIndex,
                STRING_ENCODING_UTF8,
            )
        };
        if copied == 0 {
            return None;
        }
        let end = bytes.iter().position(|&byte| byte == 0)?;
        bytes.truncate(end);
        String::from_utf8(bytes).ok()
    }
}

impl Drop for CfString {
    fn drop(&mut self) {
        // SAFETY: `self` releases its one reference exactly once.
        unsafe { CFRelease(self.as_ptr()) };
    }
}

/// State shared by the queue callback and the capture thread. The callback pushes samples
/// and records failures. The capture thread pops samples. All updates use atomics.
struct Inbox {
    ring: Ring,
    /// The expected start of the next buffer as the bits of an `f64`. It starts at NaN.
    next_start: AtomicU64,
    tolerance: f64,
    /// The first [`Gathered`] status other than `Fine`. [`Gathered::bits`] encodes it for
    /// atomic storage.
    state: AtomicU64,
    closing: AtomicBool,
    /// True while a callback processes a buffer. Only one callback can push at a time.
    taking: AtomicBool,
}

/// The recording status since capture began.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gathered {
    Fine,
    /// The queue lost audio before the last buffer.
    Gap,
    /// The capture thread fell behind and the ring filled.
    Full,
    /// A buffer contained a partial frame.
    Malformed,
    /// Returning a buffer to the queue failed.
    Failed(OsStatus),
    /// Two callbacks ran at once, so the order of their buffers is unknown.
    Overlap,
}

impl Gathered {
    fn bits(self) -> u64 {
        match self {
            Gathered::Fine => 0,
            Gathered::Gap => 1,
            Gathered::Full => 2,
            Gathered::Malformed => 3,
            Gathered::Overlap => 5,
            Gathered::Failed(status) => 4 << 32 | u64::from(status.cast_unsigned()),
        }
    }

    fn from_bits(bits: u64) -> Gathered {
        match bits >> 32 {
            4 => Gathered::Failed((bits as u32).cast_signed()),
            _ => match bits {
                1 => Gathered::Gap,
                2 => Gathered::Full,
                3 => Gathered::Malformed,
                5 => Gathered::Overlap,
                _ => Gathered::Fine,
            },
        }
    }
}

impl Inbox {
    fn state(&self) -> Gathered {
        Gathered::from_bits(self.state.load(Ordering::Acquire))
    }

    /// Records the failure unless an earlier failure is already set.
    fn fail(&self, how: Gathered) {
        let _ = self.state.compare_exchange(
            Gathered::Fine.bits(),
            how.bits(),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// Processes a buffer or ends the recording if another callback is processing one.
    /// Only one producer can write to the ring at a time even when callbacks run on
    /// different threads.
    fn take(&self, bytes: &[u8], start: Option<f64>) {
        if self.taking.swap(true, Ordering::Acquire) {
            self.fail(Gathered::Overlap);
            return;
        }
        self.receive(bytes, start);
        self.taking.store(false, Ordering::Release);
    }

    /// Processes a buffer's bytes and the starting sample time if the queue supplied one.
    fn receive(&self, bytes: &[u8], start: Option<f64>) {
        if self.state() != Gathered::Fine {
            return;
        }
        if !bytes.len().is_multiple_of(4) {
            self.fail(Gathered::Malformed);
            return;
        }
        let (samples, _) = bytes.as_chunks::<4>();
        if let Some(start) = start {
            let next = f64::from_bits(self.next_start.load(Ordering::Relaxed));
            let mut timeline =
                Timeline::resume(Some(next).filter(|next| !next.is_nan()), self.tolerance);
            let follows = timeline.follows(start, samples.len());
            let next = timeline.next().unwrap_or(f64::NAN);
            self.next_start.store(next.to_bits(), Ordering::Relaxed);
            if !follows {
                self.fail(Gathered::Gap);
                return;
            }
        }
        if !self
            .ring
            .push(samples.iter().map(|&sample| f32::from_ne_bytes(sample)))
        {
            self.fail(Gathered::Full);
        }
    }
}

/// The fields of a filled buffer that the queue sets for a PCM recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Filled {
    capacity: u32,
    data: *mut c_void,
    byte_size: u32,
}

/// Reads only the capacity, data pointer, and byte count of `buffer`. The queue may leave
/// other fields uninitialized for buffers without packet descriptions.
///
/// # Safety
///
/// `buffer` must point to an `AudioQueueBuffer`. The fields `mAudioDataBytesCapacity`,
/// `mAudioData`, and `mAudioDataByteSize` must be initialized. Nothing may write to them
/// during the call.
unsafe fn read_filled(buffer: NonNull<QueueBuffer>) -> Filled {
    let base = buffer.as_ptr().cast::<u8>();
    let capacity = base.wrapping_add(offset_of!(QueueBuffer, capacity));
    let data = base.wrapping_add(offset_of!(QueueBuffer, data));
    let byte_size = base.wrapping_add(offset_of!(QueueBuffer, byte_size));
    Filled {
        // SAFETY: The caller guarantees this field is initialized. Its offset in the
        // `repr(C)` struct gives an in-bounds pointer aligned for `u32`.
        capacity: unsafe { capacity.cast::<u32>().read() },
        // SAFETY: as above, for the pointer field.
        data: unsafe { data.cast::<*mut c_void>().read() },
        // SAFETY: as above, for the byte size.
        byte_size: unsafe { byte_size.cast::<u32>().read() },
    }
}

/// Reads only the timestamp flags and the sample time if the flags mark it as valid.
///
/// # Safety
///
/// `start` must point to an `AudioTimeStamp` with initialized `mFlags`. If `mFlags` marks
/// `mSampleTime` as valid, that field must also be initialized. Nothing may write to either
/// field during the call.
unsafe fn read_start(start: NonNull<TimeStamp>) -> Option<f64> {
    let base = start.as_ptr().cast::<u8>();
    let flags = base.wrapping_add(offset_of!(TimeStamp, flags));
    let sample_time = base.wrapping_add(offset_of!(TimeStamp, sample_time));
    // SAFETY: The caller guarantees the flags are initialized. The field offset in the
    // `repr(C)` struct gives an in-bounds pointer aligned for `u32`.
    let flags = unsafe { flags.cast::<u32>().read() };
    (flags & SAMPLE_TIME_VALID != 0).then(|| {
        // SAFETY: The flags indicate the sample time is set. Its offset is aligned for `f64`.
        unsafe { sample_time.cast::<f64>().read() }
    })
}

/// Processes each filled buffer on one of the recording queue's threads. The callback takes
/// no locks, allocates nothing, and calls only `AudioQueueEnqueueBuffer`.
extern "C" fn on_buffer(
    user: *mut c_void,
    queue: AudioQueueRef,
    buffer: *mut QueueBuffer,
    start: *const TimeStamp,
    _descriptions: u32,
    _description: *const c_void,
) {
    // SAFETY: `user` points to the inbox owned by this `Queue`. The inbox outlives the call
    // to AudioQueueDispose on the capture thread. No callback runs after that call returns.
    // The inbox is `Sync` and changes only through atomics, so this thread and the capture
    // thread can hold shared references at the same time.
    let inbox = unsafe { &*user.cast::<Inbox>() };
    if inbox.closing.load(Ordering::Acquire) {
        return;
    }
    let Some(buffer) = NonNull::new(buffer) else {
        return;
    };
    // SAFETY: The queue supplies one of its own buffers. AudioQueueAllocateBuffer sets the
    // capacity and data pointer. The queue sets the byte count when it fills the buffer.
    // These fields stay unchanged until the callback enqueues the buffer again below.
    let filled = unsafe { read_filled(buffer) };
    let start = match NonNull::new(start.cast_mut()) {
        // SAFETY: A non-null `start` points to the buffer's timestamp and stays valid for
        // the callback. The flags identify the initialized fields.
        Some(start) => unsafe { read_start(start) },
        None => None,
    };
    match NonNull::new(filled.data.cast::<u8>()) {
        Some(data) if filled.byte_size <= filled.capacity => {
            // SAFETY: The buffer holds `capacity` bytes. The queue filled the first
            // `byte_size` bytes. They stay unchanged until the buffer is enqueued again.
            let bytes =
                unsafe { std::slice::from_raw_parts(data.as_ptr(), filled.byte_size as usize) };
            inbox.take(bytes, start);
        }
        None if filled.byte_size == 0 => {}
        _ => inbox.fail(Gathered::Malformed),
    }
    // SAFETY: The queue supplied both `queue` and `buffer`. An input queue takes no packet
    // descriptions when the callback returns a buffer.
    let status = unsafe { AudioQueueEnqueueBuffer(queue, buffer.as_ptr(), 0, ptr::null()) };
    if status != 0 {
        inbox.fail(Gathered::Failed(status));
    }
}

/// A recording Audio Queue. Dropping it disposes of the queue.
pub(crate) struct Queue {
    queue: NonNull<c_void>,
    // Fields drop after `drop` returns, so the inbox outlives queue disposal. Use an `Arc`
    // instead of a `Box` because the callback reads the inbox through a shared pointer on
    // another thread while the `Queue` moves.
    inbox: Arc<Inbox>,
}

impl Queue {
    /// Creates a queue for mono floats at `rate`. The queue holds up to `capacity` samples
    /// for the capture thread and allows up to `tolerance` frames of drift in buffer start
    /// times.
    pub(crate) fn new_input(rate: u32, capacity: usize, tolerance: f64) -> Result<Queue, Failure> {
        let inbox = Arc::new(Inbox {
            ring: Ring::new(capacity),
            next_start: AtomicU64::new(f64::NAN.to_bits()),
            tolerance,
            state: AtomicU64::new(Gathered::Fine.bits()),
            closing: AtomicBool::new(false),
            taking: AtomicBool::new(false),
        });
        let format = StreamDescription {
            sample_rate: f64::from(rate),
            format_id: FORMAT_LINEAR_PCM,
            format_flags: FORMAT_FLAGS_FLOAT_PACKED,
            bytes_per_packet: 4,
            frames_per_packet: 1,
            bytes_per_frame: 4,
            channels_per_frame: 1,
            bits_per_channel: 32,
            reserved: 0,
        };
        let user = Arc::as_ptr(&inbox).cast_mut().cast::<c_void>();
        let mut queue = ptr::null_mut();
        // SAFETY: `format` describes valid linear PCM and `on_buffer` matches the callback
        // type. `user` points to the inbox that outlives the queue. A null run loop makes
        // the queue run the callback on its own thread. `queue` can hold the result.
        let status = unsafe {
            AudioQueueNewInput(
                &format,
                on_buffer,
                user,
                ptr::null_mut(),
                ptr::null(),
                0,
                &mut queue,
            )
        };
        check(status)?;
        let queue = NonNull::new(queue).ok_or(Failure::Malformed("a null queue"))?;
        Ok(Queue { queue, inbox })
    }

    /// Selects the device with UID `uid` instead of the default device.
    pub(crate) fn set_device(&self, uid: &CfString) -> Result<(), Failure> {
        let uid = uid.as_ptr();
        // SAFETY: The queue is live. The property takes the address and size of a CFStringRef.
        // The queue retains the string.
        let status = unsafe {
            AudioQueueSetProperty(
                self.queue.as_ptr(),
                QUEUE_CURRENT_DEVICE,
                (&raw const uid).cast(),
                size_of::<CfStringRef>() as u32,
            )
        };
        check(status)
    }

    /// Adds `count` recording buffers of `bytes` bytes each to the queue.
    pub(crate) fn add_buffers(&self, count: usize, bytes: u32) -> Result<(), Failure> {
        for _ in 0..count {
            let mut buffer = ptr::null_mut();
            // SAFETY: The queue is live and `buffer` can hold the new buffer pointer. The
            // queue owns the buffer and frees it on disposal.
            check(unsafe { AudioQueueAllocateBuffer(self.queue.as_ptr(), bytes, &mut buffer) })?;
            if buffer.is_null() {
                return Err(Failure::Malformed("a null buffer"));
            }
            // SAFETY: The queue owns `buffer` and hasn't enqueued it yet. An input queue
            // takes no packet descriptions.
            let status =
                unsafe { AudioQueueEnqueueBuffer(self.queue.as_ptr(), buffer, 0, ptr::null()) };
            check(status)?;
        }
        Ok(())
    }

    pub(crate) fn start(&self) -> Result<(), Failure> {
        // SAFETY: The queue is live. A null start time requests an immediate start.
        check(unsafe { AudioQueueStart(self.queue.as_ptr(), ptr::null()) })
    }

    /// Moves the samples gathered since the last call into `out` and returns the recording
    /// status. Reading the status first ensures the samples include everything before a gap.
    pub(crate) fn drain(&self, out: &mut Vec<f32>) -> Gathered {
        let state = self.inbox.state();
        self.inbox.ring.pop_into(out);
        state
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        self.inbox.closing.store(true, Ordering::Release);
        // SAFETY: The capture thread disposes of the live queue exactly once. The callback
        // runs on a different thread. Immediate disposal guarantees that no callback runs
        // after this call returns, so it's safe to free the inbox then.
        unsafe { AudioQueueDispose(self.queue.as_ptr(), 1) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_match_the_headers() {
        use std::mem::offset_of as at;
        assert_eq!(size_of::<PropertyAddress>(), 12);
        assert_eq!(
            [
                at!(PropertyAddress, selector),
                at!(PropertyAddress, scope),
                at!(PropertyAddress, element)
            ],
            [0, 4, 8]
        );
        assert_eq!(size_of::<StreamDescription>(), 40);
        assert_eq!(
            [
                at!(StreamDescription, sample_rate),
                at!(StreamDescription, format_id),
                at!(StreamDescription, format_flags),
                at!(StreamDescription, bytes_per_packet),
                at!(StreamDescription, frames_per_packet),
                at!(StreamDescription, bytes_per_frame),
                at!(StreamDescription, channels_per_frame),
                at!(StreamDescription, bits_per_channel),
                at!(StreamDescription, reserved),
            ],
            [0, 8, 12, 16, 20, 24, 28, 32, 36]
        );
        assert_eq!(size_of::<SmpteTime>(), 24);
        assert_eq!(
            [
                at!(SmpteTime, subframes),
                at!(SmpteTime, subframe_divisor),
                at!(SmpteTime, counter),
                at!(SmpteTime, kind),
                at!(SmpteTime, flags),
                at!(SmpteTime, hours),
                at!(SmpteTime, minutes),
                at!(SmpteTime, seconds),
                at!(SmpteTime, frames),
            ],
            [0, 2, 4, 8, 12, 16, 18, 20, 22]
        );
        assert_eq!(size_of::<TimeStamp>(), 64);
        assert_eq!(
            [
                at!(TimeStamp, sample_time),
                at!(TimeStamp, host_time),
                at!(TimeStamp, rate_scalar),
                at!(TimeStamp, word_clock_time),
                at!(TimeStamp, smpte_time),
                at!(TimeStamp, flags),
                at!(TimeStamp, reserved),
            ],
            [0, 8, 16, 24, 32, 56, 60]
        );
        assert_eq!(size_of::<QueueBuffer>(), 56);
        assert_eq!(
            [
                at!(QueueBuffer, capacity),
                at!(QueueBuffer, data),
                at!(QueueBuffer, byte_size),
                at!(QueueBuffer, user_data),
                at!(QueueBuffer, packet_description_capacity),
                at!(QueueBuffer, packet_descriptions),
                at!(QueueBuffer, packet_description_count),
            ],
            [0, 8, 16, 24, 32, 40, 48]
        );
        assert_eq!(code(b"lpcm"), 0x6c70_636d);
    }

    #[test]
    fn strings_go_there_and_back() {
        let string = CfString::new("Fixture Microphone, 2 µs").unwrap();
        assert_eq!(string.text().unwrap(), "Fixture Microphone, 2 µs");
    }

    fn inbox(capacity: usize) -> Inbox {
        Inbox {
            ring: Ring::new(capacity),
            next_start: AtomicU64::new(f64::NAN.to_bits()),
            tolerance: 1.0,
            state: AtomicU64::new(Gathered::Fine.bits()),
            closing: AtomicBool::new(false),
            taking: AtomicBool::new(false),
        }
    }

    fn bytes(samples: &[f32]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_ne_bytes()).collect()
    }

    #[test]
    fn a_gap_stops_the_gathering() {
        let inbox = inbox(64);
        let pair = bytes(&[0.5, 0.25]);
        inbox.receive(&pair, Some(0.0));
        inbox.receive(&pair, Some(2.0));
        inbox.receive(&pair, Some(40.0));
        inbox.receive(&pair, Some(42.0));
        let mut out = Vec::new();
        inbox.ring.pop_into(&mut out);
        assert_eq!(out, [0.5, 0.25, 0.5, 0.25]);
        assert_eq!(inbox.state(), Gathered::Gap);
    }

    #[test]
    fn a_full_ring_and_a_partial_frame_stop_the_gathering() {
        let full = inbox(3);
        full.receive(&bytes(&[0.5, 0.25]), None);
        full.receive(&bytes(&[0.5, 0.25]), None);
        assert_eq!(full.state(), Gathered::Full);
        let partial = inbox(8);
        partial.receive(&[0, 0, 0], None);
        assert_eq!(partial.state(), Gathered::Malformed);
    }

    #[test]
    fn a_second_callback_at_once_ends_the_recording() {
        let inbox = inbox(64);
        inbox.take(&bytes(&[0.5]), None);
        // Simulate a second callback while the first is still processing its buffer.
        inbox.taking.store(true, Ordering::SeqCst);
        inbox.take(&bytes(&[0.25]), None);
        assert_eq!(inbox.state(), Gathered::Overlap);
        let mut out = Vec::new();
        inbox.ring.pop_into(&mut out);
        assert_eq!(out, [0.5]);
    }

    #[test]
    fn a_filled_buffer_is_read_without_its_unset_fields() {
        // Initialize only the three fields the queue sets. Miri catches reads of any other
        // field, including a read of the whole struct.
        let mut buffer = std::mem::MaybeUninit::<QueueBuffer>::uninit();
        let mut audio = [0u8; 8];
        // Derive all pointers from this one so they don't invalidate each other.
        let raw = buffer.as_mut_ptr();
        let base = raw.cast::<u8>();
        let capacity = base.wrapping_add(offset_of!(QueueBuffer, capacity));
        let data = base.wrapping_add(offset_of!(QueueBuffer, data));
        let byte_size = base.wrapping_add(offset_of!(QueueBuffer, byte_size));
        // SAFETY: Each pointer addresses a field in `buffer` and is aligned for its type.
        unsafe { capacity.cast::<u32>().write(8) };
        // SAFETY: as above.
        unsafe { data.cast::<*mut c_void>().write(audio.as_mut_ptr().cast()) };
        // SAFETY: as above.
        unsafe { byte_size.cast::<u32>().write(4) };
        let buffer = NonNull::new(raw).unwrap();
        // SAFETY: the three fields are initialized and nothing writes them during the read.
        let filled = unsafe { read_filled(buffer) };
        assert_eq!(
            filled,
            Filled {
                capacity: 8,
                data: audio.as_mut_ptr().cast(),
                byte_size: 4,
            }
        );
    }

    #[test]
    fn a_time_stamp_is_read_only_as_far_as_its_flags_say() {
        let mut stamp = std::mem::MaybeUninit::<TimeStamp>::uninit();
        // Derive all pointers from this one so they don't invalidate each other.
        let raw = stamp.as_mut_ptr();
        let base = raw.cast::<u8>();
        let flags = base.wrapping_add(offset_of!(TimeStamp, flags));
        let sample_time = base.wrapping_add(offset_of!(TimeStamp, sample_time));
        // SAFETY: The pointer addresses the flags field in `stamp` and is aligned for `u32`.
        unsafe { flags.cast::<u32>().write(0) };
        let start = NonNull::new(raw).unwrap();
        // SAFETY: The flags are initialized and mark all other fields as invalid.
        assert_eq!(unsafe { read_start(start) }, None);
        // SAFETY: as above.
        unsafe { flags.cast::<u32>().write(SAMPLE_TIME_VALID | 2) };
        // SAFETY: The pointer addresses the sample time field and is aligned for `f64`.
        unsafe { sample_time.cast::<f64>().write(320.0) };
        // SAFETY: The flags and sample time are initialized. The flags mark the time as valid.
        assert_eq!(unsafe { read_start(start) }, Some(320.0));
    }

    #[test]
    fn states_survive_their_encoding() {
        for state in [
            Gathered::Fine,
            Gathered::Gap,
            Gathered::Full,
            Gathered::Malformed,
            Gathered::Overlap,
            Gathered::Failed(-66681),
            Gathered::Failed(0x2168_6f67),
        ] {
            assert_eq!(Gathered::from_bits(state.bits()), state);
        }
    }

    #[test]
    fn the_system_lists_devices() {
        for device in devices().unwrap() {
            if has_input(device).unwrap_or(false) {
                assert!(!uid(device).unwrap().is_empty());
            }
        }
    }
}
