# Why this is safe

Capta uses `unsafe` only to call the operating system on Windows and macOS. All `unsafe` code
lives in `src/wasapi/com.rs` and `src/coreaudio/ffi.rs`. The rest of the crate uses the safe
wrappers in those files. On Linux the crate forbids `unsafe` code.

Each `unsafe` block contains one unsafe operation. A `// SAFETY:` comment above it explains
why the operation is sound. The crate denies `unsafe_op_in_unsafe_fn` and enables Clippy's
`undocumented_unsafe_blocks` and `multiple_unsafe_ops_per_block` lints.

## What every call relies on

- Capta declares functions, interfaces, and structures by hand from the system SDK headers.
  It uses `extern "system"` on Windows (`stdcall` on 32-bit x86) and `extern "C"` on macOS.
  The `layouts_match_the_headers` tests check structure sizes and field offsets against
  the headers for each platform. On Windows they cover selected fields and also check
  method positions in the vtables.
- Capta checks the return status before using any output. On failure it reports an `Error`
  and ignores anything the call may have written through an output pointer.
- Capta checks all data from the system before use. It compares counts and sizes with both
  the available space and limits independent of the system's other responses. String reads
  also have a limit. For malformed responses Capta returns an error instead of panicking or
  allocating memory based on an unchecked size.
- The system can leave fields of an Audio Queue buffer or timestamp uninitialized. Capta uses
  raw pointers to read only the fields the system guarantees it sets. It reads a whole
  structure only if the system fills it in full, as `GetMixFormat` does for `WAVEFORMATEX`.
- The macOS buffer callback is the only callback Capta passes to the system. It has no code
  that can panic. Even if it did panic, `extern "C"` would abort the process rather than let
  the panic unwind into the system.

## Windows, `src/wasapi/com.rs`

### Threads and apartments

The startup thread for `devices()` or the capture thread calls `Apartment::enter` to enter
COM's multithreaded apartment. The same thread then creates and uses each interface pointer.
The audio service exposes free-threaded objects, so the thread that created them can always
call their methods.

The wrappers store `NonNull` pointers and `PhantomData<&Apartment>`. They're neither `Send`
nor `Sync` and can't outlive the `Apartment`. Dropping the `Apartment` calls `CoUninitialize`.

Only `Event` crosses threads. It wraps a kernel event handle in an `OwnedHandle`. Any thread
can signal the event or wait on it. Capta signals it when `Capture` drops to wake the capture
thread. The audio engine never receives the event, so only Capta's threads depend on its
lifetime. Each `OwnedHandle` closes its own handle once.

### Interface pointers and their references

An interface pointer points to a COM object. The first field of the object points to its
vtable. Each Rust vtable struct lists the methods in header order through the last one Capta
calls. The struct therefore matches a prefix of the actual vtable. Each unused method takes
one `usize` slot. A `usize` has the same size as a function pointer.

When a COM method returns an interface through an output pointer, the caller owns one
reference (`AddRef`). On failure the pointer is null. `Object::from_raw` takes ownership of
the reference and `Object` calls `Release` once on drop.

Safe code reads the function pointer from the vtable. The call itself needs one `unsafe`
block. The wrapper keeps `this` alive as an instance of the expected interface. Each pointer
argument is valid for the call because it points to a local variable, a `static`, or memory
owned by the wrapper.

### The blocks

| Function | Call | Why it's sound |
|---|---|---|
| `Apartment::enter` | `CoInitializeEx(NULL, COINIT_MULTITHREADED)` | Any thread can pass the reserved null pointer and a flag. On success (`S_OK` or `S_FALSE`), dropping the apartment calls `CoUninitialize`. On failure (for example `RPC_E_CHANGED_MODE`), Capta creates no `Apartment` and skips `CoUninitialize`. |
| `Apartment::enumerator` | `CoCreateInstance(CLSID_MMDeviceEnumerator, …, IID_IMMDeviceEnumerator)` | The class and interface ids are `static`s. There is no outer object. The output pointer points to a local variable. The thread stays in the apartment while `self` lives. |
| `Apartment::enumerator` | `Object::from_raw` | On success `from_raw` takes ownership of the caller's reference to the `IMMDeviceEnumerator`. |
| `Drop for Apartment` | `CoUninitialize()` | This balances the successful `CoInitializeEx` on the same thread because `Apartment` isn't `Send`. Every interface wrapper borrows the apartment, so all interfaces have already been released. |
| `Object::from_raw` (an `unsafe fn`) | Reads the vtable pointer, `this.cast::<*mut V>().read()` | A null `this` returns an error before the read. Otherwise the caller guarantees a live COM object of interface `V`. The first field holds an aligned, readable vtable pointer. |
| `Object::vtbl` | `self.vtbl.as_ref()` | A COM object's vtable stays valid and unchanged while the object lives. The wrapper holds a reference until drop. The returned reference borrows the wrapper. |
| `Drop for Object` | `Release(this)` | The wrapper releases its one reference exactly once. |
| `Enumerator::default_capture` | `IMMDeviceEnumerator::GetDefaultAudioEndpoint(eCapture, eConsole, &device)` | The flow and role are valid. The call writes to a local variable. Capta treats `E_NOTFOUND` as the absence of a capture device rather than an error. |
| `Enumerator::default_capture` | `Object::from_raw` | On success the caller owns one reference to an `IMMDevice`. |
| `Enumerator::active_captures` | `IMMDeviceEnumerator::EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE, &collection)` | The flow and state mask are valid. The call writes to a local variable. |
| `Enumerator::active_captures` | `Object::from_raw` | On success the caller owns one reference to an `IMMDeviceCollection`. |
| `Captures::count` | `IMMDeviceCollection::GetCount(&count)` | The call writes to a local variable. The caller rejects counts above 4096 before reading any items. No unchecked count determines an allocation size or loop bound. |
| `Captures::get` | `IMMDeviceCollection::Item(index, &device)` | The call writes to a local variable. The caller passes indices below the checked count. An out-of-range index returns an error rather than causing undefined behaviour. If `Item` fails, the listing fails without reading the result. |
| `Captures::get` | `Object::from_raw` | On success the caller owns one reference to an `IMMDevice`. |
| `Endpoint::id` | `IMMDevice::GetId(&text)` | On success the local pointer holds the address of a null-terminated string allocated with `CoTaskMemAlloc`. `TaskMemory` frees it after the read. |
| `Endpoint::id` | `read_wide(text)` | The null-terminated string from `GetId` stays allocated until `TaskMemory` drops after the read. |
| `Endpoint::name` | `IMMDevice::OpenPropertyStore(STGM_READ, &store)` | The access mode is valid and the call writes to a local variable. |
| `Endpoint::name` | `Object::from_raw` | On success the caller owns one reference to an `IPropertyStore`. |
| `Endpoint::activate_client` | `IMMDevice::Activate(IID_IAudioClient, CLSCTX_ALL, NULL, &client)` | The interface id is a `static`. `IAudioClient` takes no activation parameters, so a null pointer is valid. |
| `Endpoint::activate_client` | `Object::from_raw` | On success the caller owns one reference to an `IAudioClient`. |
| `text_property` | `IPropertyStore::GetValue(key, &value)` | The key is a `static`. The store receives an empty `PROPVARIANT` to fill. Dropping `PropVariant` clears the contents. |
| `PropVariant::text` | Reads the union field `value.text` | Capta reads the pointer only when `vt` is `VT_LPWSTR` and the union holds a string pointer. |
| `PropVariant::text` | `read_wide(text)` | A `VT_LPWSTR` value owns its null-terminated string until `self` drops and clears the value after the read. |
| `Drop for PropVariant` | `PropVariantClear(self)` | `self` is a valid `PROPVARIANT`. Clearing it frees any contents the system supplied and leaves it empty. An empty value needs no cleanup. |
| `Drop for TaskMemory` | `CoTaskMemFree(memory)` | `GetId` and `GetMixFormat` require the caller to free the returned memory with `CoTaskMemFree`. The wrapper does this once. |
| `read_wide` (an `unsafe fn`) | `unit.read_unaligned()` | The caller guarantees a null-terminated UTF-16 string. The loop stops at the terminator or after 32 Ki code units, so every read stays within the string. `wrapping_add` makes the pointer arithmetic well-defined. The read requires no alignment. |
| `AudioClient::initialize` | `IAudioClient::Initialize(SHARED, AUTOCONVERTPCM \| SRC_DEFAULT_QUALITY, 2 s, 0, &format, NULL)` | `SharedCapture` supplies the arguments so every attempt uses the same mode. The packed `WAVEFORMATEX` describes mono floats and stays valid throughout the call. The client polls a shared stream without `EVENTCALLBACK`, as in [Microsoft's capture example](https://learn.microsoft.com/en-us/windows/win32/coreaudio/capturing-a-stream). In this mode `Initialize` lets the client choose the buffer duration and requires a periodicity of 0. A null session selects the default session. If the system rejects the format, the caller retries with a new client. |
| `AudioClient::mix_rate` | `IAudioClient::GetMixFormat(&format)` | On success the local pointer points to memory allocated with `CoTaskMemAlloc`. It holds a `WAVEFORMATEX` or a larger structure that starts with one. |
| `AudioClient::mix_rate` | `format.read()` | The allocation holds at least a `WAVEFORMATEX`. The struct is packed, so any address satisfies its alignment. `TaskMemory` frees the memory after the read. |
| `AudioClient::buffer_frames` | `IAudioClient::GetBufferSize(&frames)` | The initialized client writes to a local variable. The caller rejects 0 and counts above 1,536,000 frames (4 s at the highest rate). |
| `AudioClient::capture_client` | `IAudioClient::GetService(IID_IAudioCaptureClient, &capture)` | The initialized client receives a `static` interface id and writes to a local variable. |
| `AudioClient::capture_client` | `Object::from_raw` | On success the caller owns one reference to an `IAudioCaptureClient`. |
| `AudioClient::start` | `IAudioClient::Start()` | The client is initialized. |
| `AudioClient::stop` | `IAudioClient::Stop()` | The client is live. Stopping a stopped client is valid and returns `S_FALSE`. |
| `CaptureClient::next_packet_frames` | `IAudioCaptureClient::GetNextPacketSize(&frames)` | The call writes to a local variable. |
| `CaptureClient::read_packet` | `IAudioCaptureClient::GetBuffer(&data, &frames, &flags, NULL, NULL)` | The call writes to three local variables. Both positions are optional. If the call returns `AUDCLNT_S_BUFFER_EMPTY`, there's no packet to read. |
| `CaptureClient::read_packet` | `slice::from_raw_parts(data, length)` | Capta checks that `data` is non-null and `frames` fits in the bounded engine buffer. `byte_length` checks `frames × 4` for overflow and limits the result to both 6,144,000 bytes and `isize::MAX`. The latter bound applies to slices even on 32-bit systems. The engine keeps the client's mono float samples unchanged until `ReleaseBuffer`. The slice lives only for the closure call, so the closure can't retain it. Capta calls `ReleaseBuffer` after the closure returns. |
| `CaptureClient::read_packet` | `IAudioCaptureClient::ReleaseBuffer(released)` | Capta releases all frames in the packet or passes 0 if it couldn't read the packet. The API allows both. |
| `Event::new` | `CreateEventW(NULL, FALSE, FALSE, NULL)` | The unnamed auto-reset event starts unsignalled and uses default security. A null result indicates failure. `GetLastError` supplies the error code. |
| `Event::new` | `OwnedHandle::from_raw_handle(handle)` | The handle is new and open. Nothing else owns it. Dropping `OwnedHandle` calls `CloseHandle`. The event needs no other cleanup. |
| `Event::set` | `SetEvent(handle)` | The handle stays open while `self` lives. Any thread may signal the event. |
| `Event::wait` | `WaitForSingleObject(handle, milliseconds)` | The handle stays open while `self` lives. The timeout is finite and below `INFINITE`. |

The two `unsafe extern "system"` blocks declare functions from ole32.dll and kernel32.dll.
The linker binds them by name through `raw-dylib` without an import library.

## macOS, `src/coreaudio/ffi.rs`

### Threads

Any thread may call the HAL property functions. Capta calls them on the startup thread for
`devices()` or on the capture thread. All Audio Queue calls except the buffer callback run
on these threads too. The capture thread creates, starts, and disposes of the `Queue`. A
`Queue` isn't `Send`, so it can't move to another thread.

Capta passes a null run loop when creating the queue. Audio Toolbox then calls `on_buffer`
on its own thread. This callback is the only Capta code that runs on a Core Audio thread.
It takes no locks, allocates nothing, and calls only `AudioQueueEnqueueBuffer` to return
the buffer. The [callback in Apple's guide][recording] returns buffers the same way.

[recording]: https://developer.apple.com/library/archive/documentation/MusicAudio/Conceptual/AudioQueueProgrammingGuide/AQRecord/RecordingAudio.html

The callback and the capture thread share an `Inbox`. All updates use atomics. The capture
thread polls the ring every 5 ms instead of waiting for the callback, so the callback never
needs to wake it.

The ring uses safe Rust and has one consumer (the capture thread). It requires a single
producer at a time. Apple's documentation says the queue calls back on "one of the audio
queue's internal threads" but doesn't rule out overlapping callbacks.

Before pushing samples, a callback sets the `taking` flag with an atomic swap. If the flag
was already set, the callback pushes nothing and the capture ends with `Protocol`. This
prevents overlapping callbacks from silently interleaving samples. The swap uses acquire
ordering and the callback clears the flag with release ordering after the push. Each
callback therefore sees earlier pushes even if it runs on a different thread.

### The inbox's lifetime

`Queue` holds the inbox in an `Arc` and passes `Arc::as_ptr` to `AudioQueueNewInput` as the
callback's user data. Using an `Arc` keeps the pointer valid when the `Queue` moves. Moving
a `Box` instead would claim exclusive access to memory the callback reads.

Rust drops the `Arc` field after `Drop::drop` returns, so the inbox outlives the call to
`AudioQueueDispose(queue, true)`. According to AudioQueue.h, no callbacks run after that
call returns unless it was made from a callback. Capta disposes of the queue on the capture
thread, never in a callback. No callback can use the inbox after it's freed.

### The blocks

| Function | Call | Why it's sound |
|---|---|---|
| `property` | `AudioObjectGetPropertyData(object, &address, 0, NULL, &size, &value)` | The local `address` has a valid selector, scope, and element. There is no qualifier. The local `value` has room for `size` bytes. The call writes at most that many and updates `size` with the byte count. Each possible `T` (`u32`, `f64`, or a pointer) accepts any bit pattern. Capta rejects sizes other than `size_of::<T>()`. An invalid object id returns an error rather than causing undefined behaviour. |
| `property_size` | `AudioObjectGetPropertyDataSize(object, &address, 0, NULL, &size)` | The address and output size are local variables. There is no qualifier. |
| `devices` | `AudioObjectGetPropertyData(system, devices, …, &size, devices.as_mut_ptr())` | Before allocation Capta checks that `AudioObjectGetPropertyDataSize` returned space for a whole number of ids up to 4096. The vector holds `count` ids in `size` bytes. The call writes at most `size` bytes. Capta checks that the reported byte count fits the allocation. |
| `copied_string` | `CfString::from_owned(string)` | AudioHardware.h requires the caller to release the CFString returned by the UID and name properties. The caller therefore owns the reference. A null result is an error. |
| `CfString::new` | `CFStringCreateWithBytes(NULL, text, length, UTF8, false)` | The call copies `length` bytes of UTF-8 from `text`. A null allocator selects the default allocator. A null result is an error. |
| `CfString::new` | `CfString::from_owned(string)` | `CFStringCreateWithBytes` follows Core Foundation's create rule, so the caller owns the reference. |
| `CfString::text` | `CFStringGetLength(string)` | `self` holds a reference to a live CFString. |
| `CfString::text` | `CFStringGetMaximumSizeForEncoding(length, UTF8)` | The calculation uses only the length and accesses no memory. On overflow it returns `kCFNotFound`. Conversion to `usize` rejects that value. |
| `CfString::text` | `CFStringGetCString(string, bytes, size, UTF8)` | The buffer `bytes` has room for `size` bytes (at most 64 KiB). The call writes the string and a terminating NUL within that space or fails. Capta reads up to the first NUL and requires valid UTF-8. |
| `Drop for CfString` | `CFRelease(string)` | `self` releases its one reference exactly once. |
| `on_buffer` | `&*user.cast::<Inbox>()` | `user` comes from `Arc::as_ptr` and the inbox outlives queue disposal. The inbox is `Sync`. All references are shared and no code creates a `&mut` reference. |
| `on_buffer` | `read_filled(buffer)` | The callback returns early for a null buffer. Otherwise the queue supplies one of its own buffers. `AudioQueueAllocateBuffer` sets the capacity and data pointer. The queue sets the byte count when it fills the buffer. These fields stay unchanged until the callback enqueues the buffer again at the end. |
| `read_filled` (an `unsafe fn`) | Reads `mAudioDataBytesCapacity` through a raw pointer | The caller guarantees initialization. Adding the `offset_of!` field offset in the `repr(C)` struct to the buffer address gives an in-bounds pointer aligned for `u32`. Capta takes no reference to the struct and skips the packet-description fields and `mUserData`. Apple documents the former only for buffers with packet descriptions and reserves the latter for the caller. |
| `read_filled` | Reads `mAudioData` | The same conditions hold for the data pointer field. The address meets the alignment requirement for a pointer. |
| `read_filled` | Reads `mAudioDataByteSize` | The same conditions hold for the byte count. |
| `on_buffer` | `read_start(start)` | A non-null `start` points to the buffer's timestamp and stays valid throughout the callback. The `mFlags` field of `AudioTimeStamp` identifies the initialized fields. |
| `read_start` (an `unsafe fn`) | Reads `mFlags` through a raw pointer | The caller guarantees the flags are initialized. The field offset in the `repr(C)` struct gives a pointer aligned for `u32`. |
| `read_start` | Reads `mSampleTime` | Capta reads this field only if `kAudioTimeStampSampleTimeValid` indicates it's initialized. Its offset meets the alignment requirement for `f64`. |
| `on_buffer` | `slice::from_raw_parts(data, byte_size)` | Capta requires a non-null `data` pointer and a `byte_size` no greater than `capacity`. The buffer holds `capacity` bytes. The queue has filled the first `byte_size` bytes and leaves them unchanged until the callback enqueues the buffer after the slice's last use. Capta rejects partial samples. |
| `on_buffer` | `AudioQueueEnqueueBuffer(queue, buffer, 0, NULL)` | The queue supplied both `queue` and `buffer`. An input queue takes no packet descriptions. Capta records any failure and ends the capture. |
| `Queue::new_input` | `AudioQueueNewInput(&format, on_buffer, user, NULL, NULL, 0, &queue)` | The local `format` describes linear PCM with one channel of native-endian floats. `on_buffer` matches the callback signature and `user` points to the inbox that outlives the queue. A null run loop selects the queue's own thread. The reserved flags are 0. The call writes to a local variable. A null queue is an error even if the call reports success. |
| `Queue::set_device` | `AudioQueueSetProperty(queue, kAudioQueueProperty_CurrentDevice, &uid, size)` | The queue is live. Capta passes the address and size of a local `CFStringRef` for the property value. The queue retains the string and the caller's `CfString` outlives the call. |
| `Queue::add_buffers` | `AudioQueueAllocateBuffer(queue, bytes, &buffer)` | The queue is live and the call writes to a local variable. The queue owns the buffer and frees it on disposal. A null buffer is an error. |
| `Queue::add_buffers` | `AudioQueueEnqueueBuffer(queue, buffer, 0, NULL)` | The queue owns the buffer and hasn't enqueued it yet. |
| `Queue::start` | `AudioQueueStart(queue, NULL)` | The queue is live. A null start time means to start as soon as possible. |
| `Drop for Queue` | `AudioQueueDispose(queue, true)` | The capture thread disposes of the live queue exactly once. The callback runs on a different thread. Capta sets `closing` first so a callback that starts during disposal returns immediately. Immediate disposal guarantees that no callback runs after the call returns, so it's safe to free the inbox then. |

The three `unsafe extern "C"` blocks declare functions from CoreFoundation, CoreAudio, and
AudioToolbox. Capta links all three as system frameworks.

On macOS, Miri runs two tests that contain nine more blocks.
`a_filled_buffer_is_read_without_its_unset_fields` initializes only the three fields Capta
reads. `a_time_stamp_is_read_only_as_far_as_its_flags_say` checks the timestamp flags.
Both use `MaybeUninit` structures. Each block either writes one field through a pointer
computed as in `read_filled` or `read_start`, or calls one of those functions after
initializing the required fields.

## What the code relies on that a test can't show

The layout tests and CI recordings exercise the calling conventions, layouts, and constants
from the SDK headers on the target systems. One guarantee comes from AudioQueue.h alone.
If you call `AudioQueueDispose` outside a callback, no callbacks run after it returns.
