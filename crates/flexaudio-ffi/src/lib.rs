//! flexaudio-ffi -- C ABI public layer (cbindgen -> flexaudio.h). Pull-based API.
//!
//! The third way for a C app to use flexaudio in-process (the first is the CLI pipe, the
//! second is the N-API addon). Unlike napi, this uses no bridge thread or callbacks; the caller
//! periodically invokes `flexaudio_poll_chunk` / `flexaudio_poll_event` to retrieve chunks and
//! events.
//!
//! The design (config construction, chunk / event / device conversion, and error handling)
//! follows `flexaudio-napi`. The only difference is polling instead of callbacks.
//!
//! Guarantees:
//! - No function unwinds a panic across the FFI boundary (`catch_unwind` catches it and
//!   returns an error code, NULL, or false).
//! - Pointer arguments are checked for NULL.
//! - On failure, a negative `i32` is returned and a message is stored in thread-local
//!   last_error, available through `flexaudio_last_error`.
//! - Memory passed to C (chunk `data`, device strings and arrays) must be freed by Rust through
//!   the corresponding free function; do not use C's `free`.
//!
//! Regenerate the `include/flexaudio.h` header with cbindgen (using `cbindgen.toml`).

#![deny(clippy::let_underscore_must_use)]

mod boundary;
mod capabilities;
mod capability_records;
mod capability_storage;
mod chunk_storage;
mod convert;
mod denoise;
mod error;
mod flac;
mod integration;
mod legacy_codes;
pub use legacy_codes::*;
mod discovery_v4;
mod lifecycle_v4;
pub use lifecycle_v4::FLEX_LIFECYCLE_UNKNOWN;
mod secondary;
mod settings_request;
mod settings_v4;
mod shutdown;
mod types;
mod v2;
mod v2_records;
mod v2_storage;
mod v3;
mod v3_types;
mod v3_validation;
mod v4;
mod v4_types;
mod v5;
mod v5_types;
mod vad;
mod vad_integration;
mod vad_types;
mod watch;

// This crate builds C libraries rather than an rlib, so compile the FFI regression tests
// as a unit-test module while keeping their source under tests/.
#[cfg(test)]
#[path = "../tests/ffi/exclude_pids.rs"]
mod exclude_pids_tests;

use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};

use error::{clear_last_error, code, last_error_ptr, set_last_error};
use types::{
    FlexChunk, FlexConfig, FlexDeviceInfo, FlexEvent, FlexLevel, FlexProcessInfo, FlexStream,
};

// ---------------------------------------------------------------------------
// Panic guards
//
// Unwinding a Rust panic across the FFI boundary is undefined behavior. Wrap each function
// body in catch_unwind and return a value to the caller when a panic is caught. The failure
// value depends on the return type (PANIC code for i32, NULL for pointers, false for bool).
// ---------------------------------------------------------------------------

/// Wrap an i32-returning function in a panic guard. On panic, set last_error and return PANIC.
pub(crate) fn guard_i32(f: impl FnOnce() -> i32) -> i32 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(_) => {
            error::set_audio_error(flexaudio::Error::Backend(
                "panic caught at FFI boundary".into(),
            ));
            code::FLEX_PANIC
        }
    }
}

/// Wrap a pointer-returning function in a panic guard. On panic, set last_error and return NULL.
pub(crate) fn guard_ptr<T>(f: impl FnOnce() -> *mut T) -> *mut T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(_) => {
            error::set_audio_error(flexaudio::Error::Backend(
                "panic caught at FFI boundary".into(),
            ));
            std::ptr::null_mut()
        }
    }
}

/// Guard a borrowed pointer without converting shared storage to a mutable pointer.
pub(crate) fn guard_const_ptr<T>(f: impl FnOnce() -> *const T) -> *const T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(_) => {
            error::set_audio_error(flexaudio::Error::Backend(
                "panic caught at FFI boundary".into(),
            ));
            std::ptr::null()
        }
    }
}

/// Guard a scalar or record value, retaining a safe typed diagnostic on panic.
pub(crate) fn guard_value<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(_) => {
            error::set_audio_error(flexaudio::Error::Backend(
                "panic caught at FFI boundary".into(),
            ));
            fallback
        }
    }
}

/// Wrap a bool-returning function in a panic guard. On panic, return false.
fn guard_bool(f: impl FnOnce() -> bool) -> bool {
    guard_value(false, f)
}

/// Small helper that records a `flexaudio::Error` in last_error and returns FAILURE.
fn fail(err: flexaudio::Error) -> i32 {
    error::set_audio_error(err)
}

// ---------------------------------------------------------------------------
// Stream lifecycle
// ---------------------------------------------------------------------------

/// Open a stream from the configuration (without starting it). On failure, return NULL and
/// set last_error.
/// For macOS microphone/Mix, consent is checked before any HAL/device-format query.
/// An undecided bundled prompt waits at most 30 seconds; an unanswered prompt returns
/// NULL with a typed Backend error without querying HAL or starting capture. Answer
/// the prompt and retry. Undecided consent without microphone usage metadata fails
/// immediately; configure the bundle or grant the responsible host access first.
/// The bound covers the undecided consent wait, not authorized native queries.
/// Opening is synchronous; GUI hosts should use a worker thread.
///
/// `config.denoise` enables noise suppression on delivered PCM. Use `flexaudio_open_v2`
/// with `FlexStreamVadOptions` to attach VAD on the canonical capture branch.
/// Denoise runs on canonical 48 kHz capture before conversion to any supported output rate.
/// Free the returned handle with `flexaudio_free`.
/// This is equivalent to `flexaudio_open_with_exclude_pids(config, NULL, 0)`.
/// Opens strict by default: ignored non-default settings fail with FLEX_IGNORED_SETTINGS.
/// Zero-initialized microphone settings use defaults. To opt out, use v4 strict = 2.
///
/// # Safety
/// `config` must point to a valid `FlexConfig` (NULL is treated as a failure).
#[no_mangle]
pub unsafe extern "C" fn flexaudio_open(config: *const FlexConfig) -> *mut FlexStream {
    open_with_exclude_pids(config, std::ptr::null(), 0)
}

/// Open a stream with additional PIDs excluded from system capture (or the system side of
/// mix), combined with `config.exclude_self`. Mic and process sources ignore valid lists.
/// The stream is not started; free the returned handle with `flexaudio_free`.
///
/// Every PID must be in 1..=4294967295, even for sources that ignore the list. At most 4096
/// entries are accepted. Order and duplicates are preserved. The list is copied before
/// returning; the caller may release or change the array after this call.
/// On Windows, all listed PIDs must equal the process tree root (this process when
/// `exclude_self` is true, otherwise the first listed PID). macOS resolves PIDs once at
/// start; Linux matches exact PIDs without their child processes.
///
/// Returns NULL and sets `flexaudio_last_error` on failure, including a NULL pointer with
/// nonzero length, a misaligned PID pointer, an excessive length, or a zero PID (the message
/// names its index). A zero length never dereferences `exclude_pids` and permits NULL.
/// Add-on settings and output defaults follow `flexaudio_open`.
///
/// # Safety
/// `config` must point to a valid `FlexConfig` with valid NUL-terminated string fields or NULL.
/// For a nonempty list of at most 4096 entries, `exclude_pids` must point to that many
/// initialized uint32_t values in one allocation, readable and unchanged during this call.
/// NULL and misaligned pointers are rejected before dereferencing.
#[no_mangle]
pub unsafe extern "C" fn flexaudio_open_with_exclude_pids(
    config: *const FlexConfig,
    exclude_pids: *const u32,
    exclude_pids_len: usize,
) -> *mut FlexStream {
    open_with_exclude_pids(config, exclude_pids, exclude_pids_len)
}

/// Shared implementation for both open entry points, including validation and panic handling.
unsafe fn open_with_exclude_pids(
    config: *const FlexConfig,
    exclude_pids: *const u32,
    exclude_pids_len: usize,
) -> *mut FlexStream {
    open_with_exclude_pids_options(
        config,
        exclude_pids,
        exclude_pids_len,
        flexaudio::open_with_options,
    )
}

unsafe fn open_with_exclude_pids_options(
    config: *const FlexConfig,
    exclude_pids: *const u32,
    exclude_pids_len: usize,
    open: impl FnOnce(
        flexaudio::StreamConfig,
        flexaudio::OpenOptions,
    ) -> flexaudio::Result<flexaudio::Stream>,
) -> *mut FlexStream {
    open_with_exclude_pids_using(config, exclude_pids, exclude_pids_len, |decoded| {
        let options = flexaudio::OpenOptions::default()
            .settings_attachments(settings_request::attachments(&*config, 0).vad(false));
        open(decoded, options)
    })
}

unsafe fn open_with_exclude_pids_using(
    config: *const FlexConfig,
    exclude_pids: *const u32,
    exclude_pids_len: usize,
    open: impl FnOnce(flexaudio::StreamConfig) -> flexaudio::Result<flexaudio::Stream>,
) -> *mut FlexStream {
    guard_ptr(|| {
        clear_last_error();
        if !config.is_null() && !config.is_aligned() {
            set_last_error("flexaudio_open: config pointer is not aligned");
            return std::ptr::null_mut();
        }
        let Some(config) = config.as_ref() else {
            set_last_error("flexaudio_open: config pointer is null");
            return std::ptr::null_mut();
        };
        let exclude_pids = match convert::copy_exclude_pids(exclude_pids, exclude_pids_len) {
            Ok(pids) => pids,
            Err(e) => {
                error::set_audio_error(e);
                return std::ptr::null_mut();
            }
        };
        let stream_config = match convert::build_config(config, exclude_pids) {
            Ok(c) => c,
            // build_config has already set last_error.
            Err(()) => return std::ptr::null_mut(),
        };
        if integration::validate_denoise_channels(config).is_err() {
            return std::ptr::null_mut();
        }
        match open(stream_config) {
            Ok(inner) => {
                inner.set_denoise(config.denoise != 0);
                Box::into_raw(Box::new(FlexStream {
                    events: Default::default(),
                    secondary: None,
                    shutdown: None,
                    shutdown_event_index: 0,
                    vad_tap: None,
                    vad_events: Vec::new(),
                    vad_origin: (0, 0),
                    vad_state: Default::default(),
                    ready_chunks: std::collections::VecDeque::new(),
                    inner,
                }))
            }
            Err(e) => {
                #[cfg(test)]
                error::record_open_failure(e.clone());
                error::set_audio_error(e);
                std::ptr::null_mut()
            }
        }
    })
}

/// Run checked stop, then free the stream. NULL-safe. Cleanup failure remains in last_error.
/// Unread PCM and VAD events are dropped. Stop and drain first to retain final outputs.
///
/// # Safety
/// `s` must be a handle returned by `flexaudio_open` (or NULL). Do not use `s` after freeing it.
#[no_mangle]
pub unsafe extern "C" fn flexaudio_free(s: *mut FlexStream) {
    // Use the i32 guard to catch panics; discard its return value.
    guard_i32(|| {
        clear_last_error();
        if s.is_null() {
            return code::FLEX_OK;
        }
        if !s.is_aligned() {
            return v2::invalid();
        }
        let mut stream = Box::from_raw(s);
        let result = stream.stop_binding().and_then(|()| {
            let report = stream.shutdown.as_ref().expect("completed C shutdown");
            match report.cleanup().split_first() {
                Some((first, rest)) => {
                    flexaudio::ShutdownReport::new(Some(first.clone()), rest.to_vec()).result()
                }
                None => Ok(()),
            }
        });
        drop(stream);
        match result {
            Ok(()) => code::FLEX_OK,
            Err(error) => fail(error),
        }
    });
}

/// Start capture. Repeated calls while running succeed without starting again.
/// After stop, the stream is spent: start returns FLEX_INVALID_STATE; open a new stream.
///
/// # Safety
/// `s` must be a valid handle (NULL is InvalidArg).
#[no_mangle]
pub unsafe extern "C" fn flexaudio_start(s: *mut FlexStream) -> i32 {
    guard_i32(|| {
        clear_last_error();
        if !s.is_null() && !s.is_aligned() {
            return v2::invalid();
        }
        let Some(stream) = s.as_mut() else {
            set_last_error("flexaudio_start: stream pointer is null");
            return code::FLEX_INVALID_ARG;
        };
        match stream.inner.start() {
            Ok(()) => {
                for mut chunk in stream.ready_chunks.drain(..) {
                    crate::vad_integration::flexaudio_chunk_free_v2(&mut chunk);
                }
                stream.shutdown = None;
                stream.shutdown_event_index = 0;
                code::FLEX_OK
            }
            Err(flexaudio::Error::InvalidState(_)) if stream.shutdown.is_some() => {
                fail(flexaudio::Error::InvalidState(
                    "stream already stopped and spent; open a new stream".into(),
                ))
            }
            Err(e) => fail(e),
        }
    })
}

/// Stop capture and finish denoise/VAD once. Graceful PCM tails remain pollable.
/// Return the primary root error code for capture or cleanup failure. Repeated stop
/// returns the retained outcome without duplicate tails or cleanup events.
/// Inspect shutdown_report_v2 for the separate capture primary and cleanup errors.
///
/// # Safety
/// `s` must be a valid handle (NULL is InvalidArg).
#[no_mangle]
pub unsafe extern "C" fn flexaudio_stop(s: *mut FlexStream) -> i32 {
    guard_i32(|| {
        clear_last_error();
        if !s.is_null() && !s.is_aligned() {
            return v2::invalid();
        }
        let Some(stream) = s.as_mut() else {
            set_last_error("flexaudio_stop: stream pointer is null");
            return code::FLEX_INVALID_ARG;
        };
        match stream.stop_binding() {
            Ok(()) => code::FLEX_OK,
            Err(error) => fail(error),
        }
    })
}

/// Pause delivery while leaving the device running.
///
/// # Safety
/// `s` must be a valid handle (NULL is InvalidArg).
#[no_mangle]
pub unsafe extern "C" fn flexaudio_pause(s: *mut FlexStream) -> i32 {
    guard_i32(|| {
        clear_last_error();
        if !s.is_null() && !s.is_aligned() {
            return v2::invalid();
        }
        let Some(stream) = s.as_mut() else {
            set_last_error("flexaudio_pause: stream pointer is null");
            return code::FLEX_INVALID_ARG;
        };
        stream.inner.pause();
        code::FLEX_OK
    })
}

/// Resume delivery after a pause.
///
/// # Safety
/// `s` must be a valid handle (NULL is InvalidArg).
#[no_mangle]
pub unsafe extern "C" fn flexaudio_resume(s: *mut FlexStream) -> i32 {
    guard_i32(|| {
        clear_last_error();
        if !s.is_null() && !s.is_aligned() {
            return v2::invalid();
        }
        let Some(stream) = s.as_mut() else {
            set_last_error("flexaudio_resume: stream pointer is null");
            return code::FLEX_INVALID_ARG;
        };
        match stream.inner.resume() {
            Ok(()) => code::FLEX_OK,
            Err(error) => fail(error),
        }
    })
}

/// Return true if paused. Return false for NULL or on panic.
///
/// # Safety
/// `s` must be a valid handle (or NULL).
#[no_mangle]
pub unsafe extern "C" fn flexaudio_is_paused(s: *const FlexStream) -> bool {
    guard_bool(|| match if v2::valid(s) { s.as_ref() } else { None } {
        Some(stream) => stream.inner.is_paused(),
        None => false,
    })
}

/// Change the input gain (linear multiplier): 1.0 leaves it unchanged, 2.0 is about +6 dB,
/// and 0.0 is silent. Can be called during recording; it takes effect on the next chunk (20 ms
/// granularity). Samples are clamped to +/-1.0 after multiplication. Must be finite and at least
/// 0, or FLEX_INVALID_ARG is returned.
///
/// # Safety
/// `s` must be a valid handle (NULL is InvalidArg).
#[no_mangle]
pub unsafe extern "C" fn flexaudio_set_gain(s: *mut FlexStream, gain: f32) -> i32 {
    guard_i32(|| {
        clear_last_error();
        if !s.is_null() && !s.is_aligned() {
            return v2::invalid();
        }
        let Some(stream) = s.as_mut() else {
            set_last_error("flexaudio_set_gain: stream pointer is null");
            return code::FLEX_INVALID_ARG;
        };
        match stream.inner.set_gain(gain) {
            Ok(()) => code::FLEX_OK,
            Err(e) => {
                error::set_audio_error(e);
                code::FLEX_INVALID_ARG
            }
        }
    })
}

/// Return the current input gain (linear multiplier). Return 1.0 for NULL or on panic.
///
/// # Safety
/// `s` must be a valid handle (or NULL).
#[no_mangle]
pub unsafe extern "C" fn flexaudio_gain(s: *const FlexStream) -> f32 {
    catch_unwind(AssertUnwindSafe(|| {
        match if v2::valid(s) { s.as_ref() } else { None } {
            Some(stream) => stream.inner.gain(),
            None => 1.0,
        }
    }))
    .unwrap_or(1.0)
}

/// Write the current backend's native format `(sample_rate, channels)` to `sr` / `ch`.
///
/// These values come from the backend at open and are refreshed whenever capture starts or
/// restarts, including watchdog recovery and `flexaudio_switch_source`.
/// They are for display / diagnostics; the output format is set in `config`. Return 0 on
/// success and a negative value on error.
///
/// # Safety
/// `s` must be a valid handle, and `sr` / `ch` must be valid output pointers (NULL is InvalidArg).
#[no_mangle]
pub unsafe extern "C" fn flexaudio_native_format(
    s: *const FlexStream,
    sr: *mut u32,
    ch: *mut u16,
) -> i32 {
    guard_i32(|| {
        clear_last_error();
        if !s.is_null() && !s.is_aligned() {
            return v2::invalid();
        }
        let Some(stream) = s.as_ref() else {
            set_last_error("flexaudio_native_format: stream pointer is null");
            return code::FLEX_INVALID_ARG;
        };
        if sr.is_null() || !sr.is_aligned() || ch.is_null() || !ch.is_aligned() {
            set_last_error("flexaudio_native_format: output pointer is null");
            return code::FLEX_INVALID_ARG;
        }
        let (rate, channels) = stream.inner.native_format();
        sr.write(rate);
        ch.write(channels);
        code::FLEX_OK
    })
}

/// Return the total number of chunks dropped by the chunk ring using DROP_OLDEST. Return 0 for
/// NULL or on panic.
///
/// # Safety
/// `s` must be a valid handle (or NULL).
#[no_mangle]
pub unsafe extern "C" fn flexaudio_dropped_chunks(s: *const FlexStream) -> u64 {
    catch_unwind(AssertUnwindSafe(|| {
        match if v2::valid(s) { s.as_ref() } else { None } {
            Some(stream) => stream.inner.dropped_chunks(),
            None => 0,
        }
    }))
    .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Polling (the core of the pull-based API)
// ---------------------------------------------------------------------------

/// Retrieve one chunk and fill `out`.
///
/// Return 1 when a chunk is retrieved and `out` is filled, 0 when none is available, or a
/// negative value on error. A terminal permission denial returns FLEX_FAILURE (-2)
/// with actionable guidance in flexaudio_last_error, including after stop.
/// `out.data` is owned by flexaudio; free it with
/// `flexaudio_chunk_free` when done.
/// PCM polling does not wait for event polling, including after stop. Startup notices
/// enter the ordinary FIFO event queue before the generation's first chunk is published;
/// event-first callers can observe them before polling that PCM.
///
/// Optional noise suppression updates the returned PCM. Attached VAD streams require
/// `flexaudio_poll_chunk_v2`, which also delivers ordered VAD events and epoch origins.
///
/// # Safety
/// `s` must be a valid handle, and `out` must point to a valid `FlexChunk` destination.
#[no_mangle]
pub unsafe extern "C" fn flexaudio_poll_chunk(s: *mut FlexStream, out: *mut FlexChunk) -> i32 {
    guard_i32(|| {
        clear_last_error();
        if !s.is_null() && !s.is_aligned() {
            return v2::invalid();
        }
        let Some(stream) = s.as_mut() else {
            set_last_error("flexaudio_poll_chunk: stream pointer is null");
            return code::FLEX_INVALID_ARG;
        };
        if out.is_null() || !out.is_aligned() {
            set_last_error("flexaudio_poll_chunk: out pointer is null");
            return code::FLEX_INVALID_ARG;
        }
        if stream.vad_tap.is_some() {
            set_last_error("InvalidState: attached streams require flexaudio_poll_chunk_v2");
            return code::FLEX_INVALID_ARG;
        }
        if let Some(error) = stream.inner.terminal_error() {
            // A committed VAD closure survives a later capture failure; queued PCM does not.
            while let Some(mut chunk) = stream.ready_chunks.pop_front() {
                if chunk.chunk.frames == 0 {
                    out.write(chunk.chunk);
                    return 1;
                }
                vad_integration::flexaudio_chunk_free_v2(&mut chunk);
            }
            fail(error);
            return code::FLEX_FAILURE;
        }
        // Apply optional noise suppression before publishing PCM.
        match stream.poll_processed() {
            Ok(Some(chunk)) => {
                out.write(chunk);
                1
            }
            Ok(None) => match stream.inner.terminal_error() {
                Some(error) => {
                    fail(error);
                    code::FLEX_FAILURE
                }
                None => 0,
            },
            Err(error) => {
                error::set_audio_error(error.audio_error());
                code::FLEX_FAILURE
            }
        }
    })
}

/// Copy the latest raw input level without consuming it, including while paused.
/// Returns 1 on success, 0 before measurement/after clean stop (out untouched),
/// or a negative code with last_error set. Terminal failures return FLEX_FAILURE.
/// This does not poll PCM or run VAD. The value is raw normalized input before denoise
/// and gain; gain zero still meters non-silent input.
///
/// # Safety
/// s must be a valid handle and out must point to a writable, aligned FlexLevel.
#[no_mangle]
pub unsafe extern "C" fn flexaudio_poll_level(s: *mut FlexStream, out: *mut FlexLevel) -> i32 {
    guard_i32(|| {
        clear_last_error();
        if s.is_null() || !s.is_aligned() || out.is_null() || !out.is_aligned() {
            set_last_error("flexaudio_poll_level: invalid stream or output pointer");
            return code::FLEX_INVALID_ARG;
        }
        match (*s).inner.level_reader().poll_level() {
            Ok(Some(level)) => {
                out.write(FlexLevel {
                    peak: level.peak,
                    rms: level.rms,
                    age_ns: level.age_ns,
                });
                1
            }
            Ok(None) => 0,
            Err(error) => {
                fail((*s).inner.terminal_error().unwrap_or(error));
                code::FLEX_FAILURE
            }
        }
    })
}

/// Return the producer frame index in canonical 48 kHz units without changing v1 layout.
/// NULL, a freed chunk, or caller-owned PCM returns zero and sets last_error.
/// # Safety
/// Non-NULL must point to an aligned, readable FlexChunk. PCM is never dereferenced.
#[no_mangle]
pub unsafe extern "C" fn flexaudio_chunk_frame_index(chunk: *const FlexChunk) -> u64 {
    guard_value(0, || {
        error::clear_last_error();
        if chunk.is_null() || !chunk.is_aligned() {
            error::set_last_error("InvalidArgument: invalid chunk pointer");
            return 0;
        }
        let chunk = &*chunk;
        match chunk_storage::frame_index(chunk.data, chunk.len) {
            Some(index) => index,
            None => {
                error::set_last_error("InvalidArgument: chunk PCM is not owned by flexaudio");
                0
            }
        }
    })
}

/// Free the `data` filled by `flexaudio_poll_chunk` and set `data=NULL` / `len=0`.
/// Safe for NULL and repeated calls.
///
/// # Safety
/// `chunk` must point to a `FlexChunk` filled by `flexaudio_poll_chunk` (or be NULL).
#[no_mangle]
pub unsafe extern "C" fn flexaudio_chunk_free(chunk: *mut FlexChunk) {
    guard_i32(|| {
        if !chunk.is_null() && !chunk.is_aligned() {
            return v2::invalid();
        }
        if let Some(chunk) = chunk.as_mut() {
            convert::free_chunk_data(chunk);
        }
        code::FLEX_OK
    });
}

/// Retrieve one event and fill `out`.
///
/// Return 1 when an event is retrieved, 0 when none is available, or a negative value on error.
/// Error, PermissionDenied (kind 3), SilenceWhileSourceActive (kind 7), and
/// PermissionPending (kind 8, advisory only: capture continues)
/// store safe explanations in last_error. Typed failures project to Error (5):
/// Pending/granted arms remain for custom Rust backends and compatibility;
/// built-in sources on every OS emit neither notice.
/// v1 cannot distinguish terminal/recoverable/cleanup; inspect terminal_error or use v2.
/// Counts above INT64_MAX saturate with a range-loss diagnostic. PermissionDenied is terminal, including
/// a confirmed macOS self-probe failure. SilenceWhileSourceActive means the
/// permission diagnosis is inconclusive; both advisory kinds continue capture.
///
/// # Safety
/// `s` must be a valid handle, and `out` must point to a valid `FlexEvent` destination.
#[no_mangle]
pub unsafe extern "C" fn flexaudio_poll_event(s: *mut FlexStream, out: *mut FlexEvent) -> i32 {
    guard_i32(|| {
        clear_last_error();
        if !s.is_null() && !s.is_aligned() {
            return v2::invalid();
        }
        if s.is_null() {
            set_last_error("flexaudio_poll_event: stream pointer is null");
            return code::FLEX_INVALID_ARG;
        }
        if out.is_null() || !out.is_aligned() {
            set_last_error("flexaudio_poll_event: out pointer is null");
            return code::FLEX_INVALID_ARG;
        }
        match FlexStream::poll_binding_event(s) {
            // event_to_c stores Error/Unknown messages in last_error.
            Some(ev) => {
                out.write(convert::event_to_c(ev));
                1
            }
            None => 0,
        }
    })
}

/// Hot-swap the input source without stopping capture. `config.gain` is ignored because gain is
/// stream state; change it with `flexaudio_set_gain`. Add-on settings from open remain
/// in use; `config.denoise` is ignored. The output format cannot change on a switch.
/// This is equivalent to `flexaudio_switch_source_with_exclude_pids(s, config, NULL, 0)`.
///
/// # Safety
/// `s` must be a valid handle, and `config` must point to a valid `FlexConfig`.
#[no_mangle]
pub unsafe extern "C" fn flexaudio_switch_source(
    s: *mut FlexStream,
    config: *const FlexConfig,
) -> i32 {
    switch_source_with_exclude_pids(s, config, std::ptr::null(), 0)
}

/// Hot-swap the source with additional PIDs excluded from system capture (or the system
/// side of mix), combined with `config.exclude_self`. Mic and process sources ignore valid
/// lists. Gain, add-ons, and output format follow `flexaudio_switch_source`.
///
/// Every PID must be in 1..=4294967295 and at most 4096 entries are accepted. Order and
/// duplicates are preserved. The list is copied before returning; the caller may release or
/// change the array after this call. Platform exclusion rules follow
/// `flexaudio_open_with_exclude_pids`.
///
/// Returns FLEX_OK on success, FLEX_INVALID_ARG for invalid arguments, or another negative
/// error code on failure, and sets `flexaudio_last_error`. A NULL pointer with nonzero length,
/// a misaligned PID pointer, an excessive length, or a zero PID is invalid; zero-PID messages
/// name the offending index. A zero length never dereferences `exclude_pids` and permits NULL.
/// Invalid lists are rejected before replacing the source or accessing devices.
///
/// # Safety
/// `s` must be a valid stream handle and `config` must point to a valid `FlexConfig` with valid
/// NUL-terminated string fields or NULL. For a nonempty list of at most 4096 entries,
/// `exclude_pids` must point to that many initialized uint32_t values in one allocation,
/// readable and unchanged during this call. NULL and misaligned pointers are rejected before
/// dereferencing.
#[no_mangle]
pub unsafe extern "C" fn flexaudio_switch_source_with_exclude_pids(
    s: *mut FlexStream,
    config: *const FlexConfig,
    exclude_pids: *const u32,
    exclude_pids_len: usize,
) -> i32 {
    switch_source_with_exclude_pids(s, config, exclude_pids, exclude_pids_len)
}

/// Shared implementation for both source-switch entry points.
unsafe fn switch_source_with_exclude_pids(
    s: *mut FlexStream,
    config: *const FlexConfig,
    exclude_pids: *const u32,
    exclude_pids_len: usize,
) -> i32 {
    guard_i32(|| {
        clear_last_error();
        if !s.is_null() && !s.is_aligned() {
            set_last_error("flexaudio_switch_source: stream pointer is not aligned");
            return code::FLEX_INVALID_ARG;
        }
        if !s.is_null() && !s.is_aligned() {
            return v2::invalid();
        }
        let Some(stream) = s.as_mut() else {
            set_last_error("flexaudio_switch_source: stream pointer is null");
            return code::FLEX_INVALID_ARG;
        };
        if let Some(error) = stream.inner.terminal_error() {
            return fail(error);
        }
        if !config.is_null() && !config.is_aligned() {
            set_last_error("flexaudio_switch_source: config pointer is not aligned");
            return code::FLEX_INVALID_ARG;
        }
        let Some(config) = config.as_ref() else {
            set_last_error("flexaudio_switch_source: config pointer is null");
            return code::FLEX_INVALID_ARG;
        };
        let exclude_pids = match convert::copy_exclude_pids(exclude_pids, exclude_pids_len) {
            Ok(pids) => pids,
            Err(e) => {
                error::set_audio_error(e);
                return code::FLEX_INVALID_ARG;
            }
        };
        let stream_config = match convert::build_config(config, exclude_pids) {
            Ok(c) => c,
            Err(()) => return code::FLEX_INVALID_ARG,
        };
        let options = stream.inner.open_options().clone().settings_attachments(
            settings_request::attachments(config, 0).omitted_on_switch([
                flexaudio::SettingKey::Vad,
                flexaudio::SettingKey::SecondaryEncoding,
                flexaudio::SettingKey::SecondaryOutput,
            ]),
        );
        match stream
            .inner
            .switch_source_with_options(stream_config, options)
        {
            Ok(()) => code::FLEX_OK,
            Err(e @ flexaudio::Error::InvalidArg(_)) => {
                error::set_audio_error(e);
                code::FLEX_INVALID_ARG
            }
            Err(e) => fail(e),
        }
    })
}

/// Return FLEX_OK when no terminal failure is stored, or FLEX_FAILURE (-2) and
/// set flexaudio_last_error to the terminal reason. Does not consume events and
/// remains available after flexaudio_stop.
///
/// # Safety
/// s must be a valid handle (NULL is InvalidArg).
#[no_mangle]
pub unsafe extern "C" fn flexaudio_terminal_error(s: *const FlexStream) -> i32 {
    guard_i32(|| {
        clear_last_error();
        if !s.is_null() && !s.is_aligned() {
            return v2::invalid();
        }
        // SAFETY: The caller supplies a valid handle or NULL as documented.
        let Some(stream) = (unsafe { s.as_ref() }) else {
            set_last_error("flexaudio_terminal_error: stream pointer is null");
            return code::FLEX_INVALID_ARG;
        };
        match stream.inner.terminal_error() {
            Some(error) => {
                fail(error);
                code::FLEX_FAILURE
            }
            None => code::FLEX_OK,
        }
    })
}

// ---------------------------------------------------------------------------
// Device enumeration
// ---------------------------------------------------------------------------

/// List available devices, allocate an array, and set `out_array` / `out_count`.
///
/// Return 0 only for complete discovery. An empty complete inventory sets
/// `out_array=NULL` / `out_count=0`. Collection/count failure (including an
/// unreachable PipeWire daemon on Linux) returns a typed error code and sets
/// `flexaudio_last_error` / `flexaudio_last_error_info_v2`; it is not an empty success.
/// Free the allocated array with `flexaudio_devices_free`.
/// On macOS, enumeration never prompts. With undecided microphone consent it returns
/// a typed Backend error before any HAL/device/format query. Grant the responsible
/// host access or use the bounded capture-open consent flow, then retry enumeration.
/// Denied/restricted consent returns a permission error. Unreadable mandatory FlexDeviceInfo formats
/// use format_available=false and the 0/0 sentinel; other entries remain usable.
/// Windows enumeration does not preflight microphone permission; native enumeration
/// proceeds. Microphone capture retains its separate existing permission preflight.
///
/// # Safety
/// `out_array` / `out_count` must be valid output pointers (NULL is InvalidArg).
#[no_mangle]
pub unsafe extern "C" fn flexaudio_devices(
    out_array: *mut *mut FlexDeviceInfo,
    out_count: *mut usize,
) -> i32 {
    guard_i32(|| {
        clear_last_error();
        if out_array.is_null()
            || !out_array.is_aligned()
            || out_count.is_null()
            || !out_count.is_aligned()
        {
            set_last_error("flexaudio_devices: output pointer is null");
            return code::FLEX_INVALID_ARG;
        }
        let list = match flexaudio::devices() {
            Ok(list) => list,
            Err(e) => return fail(e),
        };
        write_c_array(
            list.into_iter().map(convert::device_info_to_c).collect(),
            out_array,
            out_count,
        );
        code::FLEX_OK
    })
}

/// Pass a converted array to C (shared by `flexaudio_devices` / `flexaudio_processes`).
///
/// If empty, set `out_array=NULL` / `out_count=0` without allocating. Converting to `Box<[T]>`
/// makes the allocation size exactly match the element count (capacity == len), which matches
/// the free side's `Vec::from_raw_parts(ptr, count, count)`.
///
/// # Safety
/// `out_array` / `out_count` must be valid non-NULL output pointers (checked by the caller).
unsafe fn write_c_array<T>(items: Box<[T]>, out_array: *mut *mut T, out_count: *mut usize) {
    if items.is_empty() {
        out_array.write(std::ptr::null_mut());
        out_count.write(0);
        return;
    }
    let count = items.len();
    out_array.write(Box::into_raw(items) as *mut T);
    out_count.write(count);
}

/// Free the array allocated by `flexaudio_devices` and each `id` / `name`. NULL-safe.
///
/// # Safety
/// `arr` / `count` must be values returned by `flexaudio_devices` (or NULL/0).
#[no_mangle]
pub unsafe extern "C" fn flexaudio_devices_free(arr: *mut FlexDeviceInfo, count: usize) {
    guard_i32(|| {
        convert::free_device_array(arr, count);
        code::FLEX_OK
    });
}

// ---------------------------------------------------------------------------
// Process enumeration
// ---------------------------------------------------------------------------

/// List processes with audio output sessions (streams) that can be captured individually,
/// allocate an array, and set `out_array` / `out_count`. The calling process is excluded.
/// Processes whose audio sessions are stopped or idle are also included. Check `output_activity`
/// to see whether a process is currently producing audio.
///
/// Return 0 on success. If there are no candidates, an empty result (`out_array=NULL` /
/// `out_count=0`) is still successful: per-process capture is available, but there are no
/// matching processes now. Free the allocated array **once only** with
/// `flexaudio_processes_free`. Return a typed negative result code (with the reason in `flexaudio_last_error`)
/// if per-process capture is unavailable in this environment (PipeWire is unreachable on
/// Linux; macOS is earlier than 14.4; Windows is older than build 20348 (Windows 11 / Windows
/// Server 2022 or later is required); the OS is unsupported; or access is denied), if the OS does
/// not respond within 3 seconds, or if the previous query is still running.
///
/// # Safety
/// `out_array` / `out_count` must be valid output pointers (NULL is InvalidArg).
#[no_mangle]
pub unsafe extern "C" fn flexaudio_processes(
    out_array: *mut *mut FlexProcessInfo,
    out_count: *mut usize,
) -> i32 {
    guard_i32(|| {
        clear_last_error();
        if out_array.is_null()
            || !out_array.is_aligned()
            || out_count.is_null()
            || !out_count.is_aligned()
        {
            set_last_error("flexaudio_processes: output pointer is null");
            return code::FLEX_INVALID_ARG;
        }
        let list = match flexaudio::processes() {
            Ok(list) => list,
            Err(e) => return fail(e),
        };
        write_c_array(
            list.into_iter().map(convert::process_info_to_c).collect(),
            out_array,
            out_count,
        );
        code::FLEX_OK
    })
}

/// Free the array allocated by `flexaudio_processes` and each string. NULL-safe.
/// Call **once only**; calling twice with the same pointer causes a double-free and undefined
/// behavior.
///
/// # Safety
/// `arr` / `count` must be values returned by `flexaudio_processes` (or NULL/0). Call this
/// function only once for the same `arr`.
#[no_mangle]
pub unsafe extern "C" fn flexaudio_processes_free(arr: *mut FlexProcessInfo, count: usize) {
    guard_i32(|| {
        convert::free_process_array(arr, count);
        code::FLEX_OK
    });
}

// ---------------------------------------------------------------------------
// Retrieve errors
// ---------------------------------------------------------------------------

/// Return the most recent error message for the current thread.
///
/// Valid until the next FFI call on the same thread updates last_error. Returns NULL if there
/// is no error. The returned pointer is owned by flexaudio; do not free it from C.
#[no_mangle]
pub extern "C" fn flexaudio_last_error() -> *const c_char {
    // last_error_ptr does not panic, but guard it just in case and return NULL on panic.
    match catch_unwind(last_error_ptr) {
        Ok(p) => p,
        Err(_) => std::ptr::null(),
    }
}

#[cfg(test)]
mod permission_tests {
    use super::*;
    use flexaudio as fa;
    use std::ffi::CStr;

    struct DeniedBackend(Option<fa::Event>);

    impl fa::CaptureBackend for DeniedBackend {
        fn native_format(&self) -> (u32, u16) {
            (48_000, 2)
        }
        fn start(&mut self, _sink: fa::core::backend::RawSink) -> fa::Result<()> {
            Ok(())
        }
        fn stop(&mut self) {}
        fn poll_event(&mut self) -> Option<fa::Event> {
            self.0.take()
        }
    }

    fn denied_stream() -> fa::Stream {
        let mut stream = fa::Stream::open(
            fa::StreamConfig::default(),
            Box::new(DeniedBackend(Some(fa::Event::PermissionDenied {
                permission: fa::Permission::Microphone,
                detail: "denied by user".into(),
            }))),
        )
        .expect("open fake backend");
        stream.start().expect("start fake backend");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while stream.terminal_error().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "terminal event was not processed"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        stream
    }

    #[test]
    fn terminal_poll_failure_keeps_code_reason_and_event_after_stop() {
        let mut stream = FlexStream {
            events: Default::default(),
            secondary: None,
            shutdown: None,
            shutdown_event_index: 0,
            vad_tap: None,
            vad_events: Vec::new(),
            vad_origin: (0, 0),
            vad_state: Default::default(),
            ready_chunks: std::collections::VecDeque::new(),
            inner: denied_stream(),
        };
        let mut chunk = std::mem::MaybeUninit::<FlexChunk>::uninit();
        // SAFETY: stream is live and all output pointers reference writable local destinations.
        unsafe {
            let mut level = FlexLevel::default();
            assert_eq!(
                flexaudio_poll_level(&mut stream, &mut level),
                code::FLEX_FAILURE
            );
            assert!(!flexaudio_last_error().is_null());
            assert_eq!(flexaudio_poll_chunk(&mut stream, chunk.as_mut_ptr()), -2);
            let message = CStr::from_ptr(flexaudio_last_error()).to_str().unwrap();
            assert!(message.contains("recording permission denied"));
            assert!(!message.contains("denied by user"));
            assert!(message.contains(&fa::Permission::Microphone.to_string()));
            assert!(message.contains(fa::Permission::Microphone.guidance()));
            let mut event = std::mem::MaybeUninit::<FlexEvent>::uninit();
            assert_eq!(flexaudio_poll_event(&mut stream, event.as_mut_ptr()), 1);
            assert_eq!(event.assume_init().kind, 3);
            assert_eq!(flexaudio_terminal_error(&stream), -2);
            assert_eq!(flexaudio_stop(&mut stream), code::FLEX_PERMISSION_DENIED);
            assert_eq!(flexaudio_poll_chunk(&mut stream, chunk.as_mut_ptr()), -2);
            assert_eq!(flexaudio_resume(&mut stream), code::FLEX_PERMISSION_DENIED);
            assert_eq!(flexaudio_terminal_error(&stream), -2);
            assert_eq!(
                flexaudio_poll_level(&mut stream, &mut level),
                code::FLEX_FAILURE
            );
        }
    }

    #[test]
    fn terminal_accessor_handles_empty_and_null_streams() {
        let inner = fa::Stream::open(
            fa::StreamConfig::default(),
            Box::new(fa::MockBackend::new(48_000, 2, 0.0)),
        )
        .expect("open mock");
        let stream = FlexStream {
            events: Default::default(),
            secondary: None,
            shutdown: None,
            shutdown_event_index: 0,
            vad_tap: None,
            vad_events: Vec::new(),
            vad_origin: (0, 0),
            vad_state: Default::default(),
            ready_chunks: std::collections::VecDeque::new(),
            inner,
        };
        // SAFETY: a valid local stream handle and explicitly permitted NULL are supplied.
        unsafe {
            assert_eq!(flexaudio_terminal_error(&stream), 0);
            assert!(flexaudio_last_error().is_null());
            assert_eq!(flexaudio_terminal_error(std::ptr::null()), -1);
        }
    }
}

#[cfg(test)]
#[path = "../tests/ffi/ffi_boundary_validation.rs"]
mod ffi_boundary_validation_tests;

#[cfg(test)]
#[path = "../tests/ffi/header.rs"]
mod header_tests;

#[cfg(test)]
#[path = "../tests/ffi/v2.rs"]
mod v2_tests;

#[cfg(test)]
mod bool_guard_tests {
    use super::*;
    #[test]
    fn silent_failure_bool_guard_panic_sets_typed_last_error() {
        error::set_audio_error(flexaudio::Error::InvalidArg("stale error".into()));
        assert!(!guard_bool(|| panic!("private panic payload")));
        // SAFETY: the thread-local error string is live until the next setter.
        let text = unsafe { std::ffi::CStr::from_ptr(flexaudio_last_error()) }
            .to_str()
            .unwrap();
        assert!(text.contains("panic caught at FFI boundary"), "{text}");
        assert!(!text.contains("private panic payload"));
    }
}

/// Whether this device's capture format is available. Additive v2 accessor; the
/// v1 FlexDeviceInfo layout is unchanged. False means sample_rate=0 and channels=0.
/// Windows/macOS output and microphone opens perform a fresh checked format query.
/// Explicit Linux output IDs use a fresh checked inventory and format-availability gate.
/// These checks fail with a typed cause/remedy error if the format remains unreadable.
/// Linux output opens without a device ID rely on PipeWire to resolve the default sink
/// and negotiate the format, without an inventory/format pre-check. Linux PipeWire's
/// documented compatibility defaults remain available.
/// NULL/misaligned pointers return false and set a typed InvalidArg last error.
///
/// # Safety
/// `device` must point to a live FlexDeviceInfo returned by flexaudio_devices.
#[no_mangle]
pub unsafe extern "C" fn flexaudio_device_format_available_v2(
    device: *const FlexDeviceInfo,
) -> bool {
    guard_bool(|| {
        clear_last_error();
        if device.is_null() || !device.is_aligned() {
            error::set_audio_error(flexaudio::Error::InvalidArg(
                "device pointer is null or misaligned".into(),
            ));
            return false;
        }
        flexaudio::core::inventory::device_format(Ok(((*device).sample_rate, (*device).channels))).2
    })
}

#[cfg(test)]
mod inventory_policy_tests {
    use super::*;
    #[test]
    fn v2_format_accessor_preserves_v1_layout_and_zero_sentinel() {
        for (format, expected) in [((0, 0), false), ((48_000, 2), true)] {
            let mut info = flexaudio::DeviceInfo::new(
                "fixture".into(),
                "fixture".into(),
                flexaudio::SourceKind::Mic,
            );
            info.sample_rate = format.0;
            info.channels = format.1;
            info.format_available = expected;
            info.is_loopback = false;
            info.is_default = false;
            let c = convert::device_info_to_c(info);
            unsafe {
                assert_eq!(flexaudio_device_format_available_v2(&c), expected);
                drop(std::ffi::CString::from_raw(c.id));
                drop(std::ffi::CString::from_raw(c.name));
            }
        }
        unsafe {
            assert!(!flexaudio_device_format_available_v2(std::ptr::null()));
        }
    }
}

#[cfg(test)]
#[path = "../tests/ffi/stream_denoise.rs"]
mod stream_denoise_tests;

#[cfg(test)]
#[path = "../tests/ffi/strict_defaults.rs"]
mod strict_defaults_tests;
