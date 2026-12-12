//! Shared implementation for the Process Tap chain. Creates a `CATapDescription` -> process tap ->
//! private aggregate device -> IOProc(block) -> start. [`TapChain`] drops them in reverse order.
//!
//! Both the system and process backends use [`build_tap_chain`] and select INCLUDE/EXCLUDE with
//! `TapKind`. The chain itself is shared.
//!
//! # Teardown order
//! `AudioDeviceStop` -> `AudioDeviceDestroyIOProcID` ->
//! Destroy `AudioHardwareDestroyAggregateDevice` -> `AudioHardwareDestroyProcessTap`, then drop
//! the block (`RcBlock`) and `CATapDescription` (`Retained`). The [`TapChain`] field declaration
//! order and `Drop` implementation enforce this sequence.

use std::cell::RefCell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::AnyThread;
use objc2_core_audio::{
    kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceIsStackedKey,
    kAudioAggregateDeviceNameKey, kAudioAggregateDeviceTapAutoStartKey,
    kAudioAggregateDeviceTapListKey, kAudioAggregateDeviceUIDKey, kAudioSubTapDriftCompensationKey,
    kAudioSubTapUIDKey, AudioDeviceCreateIOProcIDWithBlock, AudioDeviceDestroyIOProcID,
    AudioDeviceIOProcID, AudioDeviceStart, AudioDeviceStop, AudioHardwareCreateAggregateDevice,
    AudioHardwareCreateProcessTap, AudioHardwareDestroyAggregateDevice,
    AudioHardwareDestroyProcessTap, AudioObjectID, CATapDescription,
};
use objc2_core_audio_types::{AudioBufferList, AudioTimeStamp};
use objc2_core_foundation::CFDictionary;
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSObject, NSString};

use flexaudio_core::backend::RawSink;
use flexaudio_core::types::Error;
use flexaudio_core::{ErrorContext, Operation, ShutdownReport};

mod buffer;
use buffer::{push_buffer_list, BufferReport};

use crate::capture_health::SampleMailbox;
use crate::cleanup::{native_cleanup, CleanupLedger, NativeCleanup};
use crate::common::{map_os_status, map_os_status_at, tap_native_format, NO_ERR};

/// Tap kind. INCLUDE = mixdown of the selected processes / EXCLUDE = everything except them.
pub(crate) enum TapKind {
    /// Stereo mixdown including the selected objects (process loopback INCLUDE).
    /// An empty vector is invalid (the caller returns DeviceNotFound).
    IncludeProcesses(Vec<AudioObjectID>),
    /// All system audio (default output) except the selected objects. An empty vector means the
    /// entire system.
    ExcludeProcesses(Vec<AudioObjectID>),
    /// Audio sent to a specific output device, excluding the selected objects. `device_uid` is
    /// that device's UID. Unlike `ExcludeProcesses`, which uses the default output, this variant
    /// restricts capture to one output device.
    ExcludeProcessesOnDevice {
        /// Process objects to exclude (empty means all system audio sent to that device).
        ids: Vec<AudioObjectID>,
        /// UID of the target output device (`kAudioDevicePropertyDeviceUID`).
        device_uid: String,
    },
}

/// A constructed tap chain. `Drop` tears it down in reverse order.
///
/// Match Rust's field drop order (declaration order), and use `Drop` to explicitly release OS
/// resources in Stop -> IOProc -> aggregate -> tap order before dropping `RcBlock` /
/// `Retained<CATapDescription>`.
// `_block`'s `RcBlock<dyn Fn(...)>` mirrors CoreAudio's five-argument IOProc block signature,
// which is complex. A type alias would not improve readability, so allow this lint here, as in
// the Linux backend.
#[allow(clippy::type_complexity)]
pub(crate) struct TapChain {
    resources: TapResources,
    /// Atomic native-sample observations read by the owner thread.
    pub(crate) observations: Arc<SampleMailbox>,
    /// Confirmed native format for the advisory duration, or unknown (no inference).
    pub(crate) observed_format: Option<(u32, u16)>,
    buffer_report: Arc<BufferReport>,
    /// Block passed to the IOProc (must live until `DestroyIOProcID`). Dropped last.
    _block: RcBlock<
        dyn Fn(
            NonNull<AudioTimeStamp>,
            NonNull<AudioBufferList>,
            NonNull<AudioTimeStamp>,
            NonNull<AudioBufferList>,
            NonNull<AudioTimeStamp>,
        ),
    >,
    /// Tap description (kept alive while the aggregate exists). Dropped after the block.
    _desc: Retained<CATapDescription>,
}

pub(crate) struct TapResources {
    /// Aggregate device ID used by the IOProc.
    aggregate_id: AudioObjectID,
    /// Registered IOProc ID (block-driven).
    io_proc_id: AudioDeviceIOProcID,
    /// Process tap ID.
    tap_id: AudioObjectID,
    /// IOProc stop gate. Set `stopped=true` (Release) before calling `AudioDeviceStop`, then load
    /// it with `Acquire` at the start of the IOProc block and return immediately if set. This
    /// fail-safe closes the window where a late in-flight callback could access `RefCell<RawSink>`
    /// after `AudioDeviceStop` returns. Apple does not document that CoreAudio calls the IOProc
    /// on one thread without reentrancy, so guard against it. Shared with the block via `Arc`.
    stopped: Arc<AtomicBool>,
    shutdown_report: Option<ShutdownReport>,
    cleanup: Arc<CleanupLedger>,
}

// SAFETY: The IDs held by TapChain are `u32` and `Send`. `RcBlock` / `Retained<CATapDescription>`
// are created and dropped on the owner thread (the backend's dedicated thread) and are not
// shared across thread boundaries. The backend (`MacSystemBackend`/`MacProcessBackend`) is `Send`,
// so TapChain itself is designed not to cross threads. Therefore TapChain does not implement
// Send/Sync.

impl Drop for TapChain {
    fn drop(&mut self) {
        self.retain_shutdown_outcome();
    }
}

impl Drop for TapResources {
    fn drop(&mut self) {
        self.retain_shutdown_outcome();
    }
}

/// Attempt each native release once, preserving every OSStatus on the owner thread.
unsafe fn release_resources(
    aggregate: AudioObjectID,
    io_proc: AudioDeviceIOProcID,
    tap: AudioObjectID,
) -> Vec<Error> {
    let mut errors = Vec::new();
    if io_proc.is_some() {
        for (call, status) in [
            (
                "AudioDeviceStop",
                native_cleanup(NativeCleanup::TapStop, || {
                    AudioDeviceStop(aggregate, io_proc)
                }),
            ),
            (
                "AudioDeviceDestroyIOProcID",
                native_cleanup(NativeCleanup::TapIoProc, || {
                    AudioDeviceDestroyIOProcID(aggregate, io_proc)
                }),
            ),
        ] {
            if status != NO_ERR {
                errors.push(map_os_status_at(Operation::Stop, call, status));
            }
        }
    }
    if aggregate != 0 {
        let status = native_cleanup(NativeCleanup::TapAggregate, || {
            AudioHardwareDestroyAggregateDevice(aggregate)
        });
        if status != NO_ERR {
            errors.push(map_os_status_at(
                Operation::Stop,
                "AudioHardwareDestroyAggregateDevice",
                status,
            ));
        }
    }
    if tap != 0 {
        let status = native_cleanup(NativeCleanup::TapDestroy, || {
            AudioHardwareDestroyProcessTap(tap)
        });
        if status != NO_ERR {
            errors.push(map_os_status_at(
                Operation::Stop,
                "AudioHardwareDestroyProcessTap",
                status,
            ));
        }
    }
    errors
}

unsafe fn rollback(
    error: Error,
    aggregate: AudioObjectID,
    io_proc: AudioDeviceIOProcID,
    tap: AudioObjectID,
    cleanup: &Arc<CleanupLedger>,
) -> Error {
    let mut resources = TapResources {
        aggregate_id: aggregate,
        io_proc_id: io_proc,
        tap_id: tap,
        stopped: Arc::new(AtomicBool::new(true)),
        shutdown_report: None,
        cleanup: cleanup.clone(),
    };
    resources.retain_shutdown_outcome();
    error
}

impl TapChain {
    pub(crate) fn gate_delivery(&self) {
        self.resources.stopped.store(true, Ordering::Release);
    }

    pub(crate) fn take_buffer_error(&self) -> Option<Error> {
        self.buffer_report.take_error()
    }

    pub(crate) fn retain_shutdown_outcome(&mut self) {
        self.resources.retain_shutdown_outcome();
    }
}

impl TapResources {
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn rollback_fixture(cleanup: &Arc<CleanupLedger>) -> Error {
        // SAFETY: test injection intercepts every native release of these inert IDs.
        unsafe {
            rollback(
                Error::DeviceLost,
                1,
                Some(crate::test_support::unused_io_proc),
                1,
                cleanup,
            )
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn fixture(cleanup: Arc<CleanupLedger>) -> Self {
        Self {
            aggregate_id: 1,
            io_proc_id: Some(crate::test_support::unused_io_proc),
            tap_id: 1,
            stopped: Arc::new(AtomicBool::new(false)),
            shutdown_report: None,
            cleanup,
        }
    }

    pub(crate) fn retain_shutdown_outcome(&mut self) {
        if self.shutdown_report.is_none() {
            self.stopped.store(true, Ordering::Release);
            let errors =
                unsafe { release_resources(self.aggregate_id, self.io_proc_id, self.tap_id) };
            self.cleanup.extend(errors.iter().cloned());
            self.shutdown_report = Some(ShutdownReport::new(None, errors));
        }
    }
}

/// Convert `AudioObjectID`s to `NSArray<NSNumber>` (u32 values).
fn object_ids_to_nsarray(ids: &[AudioObjectID]) -> Retained<NSArray<NSNumber>> {
    let numbers: Vec<Retained<NSNumber>> = ids
        .iter()
        .map(|&id| NSNumber::numberWithUnsignedInt(id))
        .collect();
    NSArray::from_retained_slice(&numbers)
}

/// Convert a `&CStr` key (`kAudio...Key` exported by objc2-core-audio) to an `NSString` key.
fn cstr_key(key: &std::ffi::CStr) -> Retained<NSString> {
    NSString::from_str(key.to_str().unwrap_or(""))
}

/// Build the shared tap description.
fn tap_description(kind: &TapKind, name: &str) -> Retained<CATapDescription> {
    // SAFETY: The arrays and strings are valid Objective-C objects for each initializer.
    let desc: Retained<CATapDescription> = unsafe {
        match kind {
            TapKind::IncludeProcesses(ids) => {
                let arr = object_ids_to_nsarray(ids);
                CATapDescription::initStereoMixdownOfProcesses(CATapDescription::alloc(), &arr)
            }
            TapKind::ExcludeProcesses(ids) => {
                let arr = object_ids_to_nsarray(ids);
                CATapDescription::initStereoGlobalTapButExcludeProcesses(
                    CATapDescription::alloc(),
                    &arr,
                )
            }
            TapKind::ExcludeProcessesOnDevice { ids, device_uid } => {
                let arr = object_ids_to_nsarray(ids);
                let uid = NSString::from_str(device_uid);
                // Stream 0 is the device's first output stream.
                // Restrict the destination to the device with `device_uid` and mix down its audio,
                // excluding `ids`.
                CATapDescription::initExcludingProcesses_andDeviceUID_withStream(
                    CATapDescription::alloc(),
                    &arr,
                    &uid,
                    0,
                )
            }
        }
    };
    // SAFETY: The initialized description and name are valid Objective-C objects.
    unsafe {
        desc.setName(&NSString::from_str(name));
        desc.setPrivate(true);
    }
    desc
}

fn create_tap(desc: &CATapDescription) -> Result<AudioObjectID, Error> {
    let mut tap_id: AudioObjectID = 0;
    // SAFETY: The description and output pointer are valid for the duration of the call.
    let status = unsafe { AudioHardwareCreateProcessTap(Some(desc), &mut tap_id) };
    if status != NO_ERR {
        return Err(map_os_status("AudioHardwareCreateProcessTap", status));
    }
    if tap_id == 0 {
        return Err(
            Error::Backend("native tap creation returned no audio object".into())
                .with_context(ErrorContext::new(Operation::Start)),
        );
    }
    Ok(tap_id)
}

/// Create and immediately destroy a tap after reading its validated native format.
pub(crate) fn probe_tap_format(kind: TapKind) -> Result<(u32, u16), Error> {
    let desc = tap_description(&kind, "flexaudio-format-probe");
    let tap_id = create_tap(&desc)?;
    let format = tap_native_format(tap_id);
    // SAFETY: This function owns the tap and destroys it exactly once.
    let cleanup = unsafe { release_resources(0, None, tap_id) };
    ShutdownReport::new(format.as_ref().err().cloned(), cleanup).result()?;
    format
}

/// Build the process tap -> aggregate device -> IOProc -> start chain.
///
/// `sink` is moved into the IOProc block and receives [`RawSink::push`] calls from the RT
/// callback. On success, returns [`TapChain`] (drop releases all resources in reverse order). On
/// failure, releases any resources created so far before returning [`Error`].
///
/// # Safety
/// Calls CoreAudio and transfers ownership of `sink` to the block. Uses `RefCell` for interior
/// mutability, assuming the block is called from a single RT thread.
pub(crate) unsafe fn build_tap_chain(
    kind: TapKind,
    name: &str,
    sink: RawSink,
    cleanup: Arc<CleanupLedger>,
) -> Result<TapChain, Error> {
    let desc = tap_description(&kind, name);
    // Tap UUID string used for the aggregate's sub-tap UID.
    let uuid_str: Retained<NSString> = desc.UUID().UUIDString();

    // 2) Create the process tap.
    let tap_id = create_tap(&desc)?;

    // Unknown or unsupported ASBDs fail before any callback can read samples.
    let native = match tap_native_format(tap_id) {
        Ok(native) => native,
        Err(error) => return Err(rollback(error, 0, None, tap_id, &cleanup)),
    };
    let advertised = (sink.native_rate(), sink.native_channels());
    if native != advertised {
        return Err(rollback(
            Error::NativeFormatChanged {
                advertised,
                actual: native,
            }
            .with_context(ErrorContext::new(Operation::Start)),
            0,
            None,
            tap_id,
            &cleanup,
        ));
    }

    // 3) Create the private aggregate device. On failure, destroy the tap before returning.
    let aggregate_id = match create_aggregate_device(name, &uuid_str) {
        Ok(id) => id,
        Err(e) => {
            return Err(rollback(e, 0, None, tap_id, &cleanup));
        }
    };

    // 4) Create the IOProc block. Move `sink` into the block (interior mutability via RefCell).
    //    The block is assumed to be called from a single RT thread.
    let buffer_report = Arc::new(BufferReport::new(&sink));
    let report_for_block = buffer_report.clone();
    let sink_cell = RefCell::new(sink);

    // Preallocate the largest expected planar->interleaved scratch buffer during setup (outside
    // RT). This avoids the first or growth heap allocation in the IOProc. Estimate capacity from
    // the tap's native format (or FALLBACK if unavailable) for about 100 ms of frames * channels.
    // IOProc buffers are usually 10-20 ms. Larger-than-capacity buffers are dropped and invalidate
    // health observations rather than allocating on the RT path. Move it into a `RefCell<Vec<f32>>` owned
    // only by the block; do not use thread_local, so it stays alive with the block even when the
    // owner and RT threads differ.
    let observed_format = Some(native);
    let (native_rate, native_ch) = native;
    let max_scratch = ((native_rate as usize / 10).max(1)) * (native_ch as usize).max(1);
    let scratch_cell = RefCell::new({
        let mut v: Vec<f32> = Vec::new();
        v.reserve_exact(max_scratch);
        v
    });

    // Stop flag for the late-callback guard (shared by the block and TapChain). stop/Drop sets it
    // to true (Release) before `AudioDeviceStop`; the block loads it with Acquire at entry.
    let stopped = Arc::new(AtomicBool::new(false));
    let stopped_for_block = stopped.clone();
    let observations = Arc::new(SampleMailbox::default());
    let observations_for_block = observations.clone();

    let block = RcBlock::new(
        move |_in_now: NonNull<AudioTimeStamp>,
              in_input: NonNull<AudioBufferList>,
              _in_input_time: NonNull<AudioTimeStamp>,
              _out: NonNull<AudioBufferList>,
              _out_time: NonNull<AudioTimeStamp>| {
            // CoreAudio calls this block as an FFI boundary callback. A panic crossing the
            // boundary is UB, so wrap the body in catch_unwind to prevent a panic from
            // RawSink::push or elsewhere from unwinding into CoreAudio.
            let result = catch_unwind(AssertUnwindSafe(|| {
                // Late-callback guard. Load with Acquire the stop flag set by stop/Drop before
                // `AudioDeviceStop`. If set, return without touching `RefCell<RawSink>` to prevent
                // an in-flight callback from accessing the sink after `AudioDeviceStop` returns.
                if stopped_for_block.load(Ordering::Acquire) {
                    return;
                }
                let Some(_guard) = report_for_block.enter() else {
                    observations_for_block.invalidate();
                    return;
                };
                // Exclusive access is guarded atomically, including native reentrancy.
                if let Ok(mut sink) = sink_cell.try_borrow_mut() {
                    if let Ok(mut scratch) = scratch_cell.try_borrow_mut() {
                        // SAFETY: `in_input` is a valid AudioBufferList provided by CoreAudio.
                        unsafe {
                            push_buffer_list(
                                &mut sink,
                                &mut scratch,
                                in_input.as_ptr(),
                                &observations_for_block,
                                &report_for_block,
                            )
                        };
                    } else {
                        report_for_block.callback_rejected();
                        observations_for_block.invalidate();
                    }
                } else {
                    report_for_block.callback_rejected();
                    observations_for_block.invalidate();
                }
                if report_for_block.failed() {
                    stopped_for_block.store(true, Ordering::Release);
                }
            }));
            if result.is_err() {
                report_for_block.callback_rejected();
                observations_for_block.invalidate();
            }
        },
    );

    // 5) Register the IOProc (`queue=None` uses the device's default RT thread).
    let mut io_proc_id: AudioDeviceIOProcID = None;
    let status = AudioDeviceCreateIOProcIDWithBlock(
        NonNull::from(&mut io_proc_id),
        aggregate_id,
        None,
        // AudioDeviceIOBlock = *mut DynBlock<...>. Pass RcBlock as a raw DynBlock pointer.
        RcBlock::as_ptr(&block),
    );
    if status != NO_ERR || io_proc_id.is_none() {
        let error = if status == NO_ERR {
            Error::Backend("native callback registration returned no owner".into())
                .with_context(ErrorContext::new(Operation::Start))
        } else {
            map_os_status("AudioDeviceCreateIOProcIDWithBlock", status)
        };
        return Err(rollback(error, aggregate_id, io_proc_id, tap_id, &cleanup));
    }

    // 6) Start.
    let status = AudioDeviceStart(aggregate_id, io_proc_id);
    if status != NO_ERR {
        // Mark stopped before teardown so a late IO callback becomes a no-op (ported from rodrigoaddor/flexaudio@671d294).
        stopped.store(true, Ordering::Release);
        return Err(rollback(
            map_os_status("AudioDeviceStart", status),
            aggregate_id,
            io_proc_id,
            tap_id,
            &cleanup,
        ));
    }

    Ok(TapChain {
        resources: TapResources {
            aggregate_id,
            io_proc_id,
            tap_id,
            stopped,
            cleanup,
            shutdown_report: None,
        },
        observations,
        observed_format,
        buffer_report,
        _block: block,
        _desc: desc,
    })
}

/// Create a private aggregate device and return its `AudioObjectID`.
///
/// Dictionary passed:
/// `{ Name, UID(generated UUID), IsPrivate:true, IsStacked:false, TapAutoStart:true,
///    TapList:[{SubTapUID: tap UUID, SubTapDriftCompensation:true}] }`.
/// Build it with NSDictionary and pass it as `&CFDictionary` via toll-free bridging.
pub(crate) fn create_aggregate_device(
    name: &str,
    sub_tap_uid: &NSString,
) -> Result<AudioObjectID, Error> {
    // Sub-tap dictionary: { uid: <tap uuid>, drift: true }.
    let drift_true = NSNumber::numberWithBool(true);
    let sub_tap: Retained<NSDictionary<NSString, NSObject>> = NSDictionary::from_slices::<NSString>(
        &[
            &cstr_key(kAudioSubTapUIDKey),
            &cstr_key(kAudioSubTapDriftCompensationKey),
        ],
        &[sub_tap_uid.as_ref(), drift_true.as_ref()],
    );
    let tap_list: Retained<NSArray<NSObject>> =
        NSArray::from_retained_slice(&[Retained::into_super(sub_tap)]);

    // Aggregate's own UID (a unique UUID string).
    let agg_uid = NSString::from_str(&new_uuid_string());
    let agg_name = NSString::from_str(name);
    let is_private = NSNumber::numberWithBool(true);
    let is_stacked = NSNumber::numberWithBool(false);
    let tap_auto_start = NSNumber::numberWithBool(true);

    let keys: [&NSString; 6] = [
        &cstr_key(kAudioAggregateDeviceNameKey),
        &cstr_key(kAudioAggregateDeviceUIDKey),
        &cstr_key(kAudioAggregateDeviceIsPrivateKey),
        &cstr_key(kAudioAggregateDeviceIsStackedKey),
        &cstr_key(kAudioAggregateDeviceTapAutoStartKey),
        &cstr_key(kAudioAggregateDeviceTapListKey),
    ];
    let values: [&NSObject; 6] = [
        agg_name.as_ref(),
        agg_uid.as_ref(),
        is_private.as_ref(),
        is_stacked.as_ref(),
        tap_auto_start.as_ref(),
        tap_list.as_ref(),
    ];
    let dict: Retained<NSDictionary<NSString, NSObject>> =
        NSDictionary::from_slices::<NSString>(&keys, &values);

    // SAFETY: NSDictionary and CFDictionary are toll-free bridged (the same ObjC object), so the
    // pointer can be read as `&CFDictionary`. `dict` lives to the end of this function, keeping
    // the pointer valid.
    let cf: &CFDictionary = unsafe { &*(Retained::as_ptr(&dict) as *const CFDictionary) };

    let mut device_id: AudioObjectID = 0;
    // SAFETY: `cf` is a valid CFDictionary and `device_id` is a valid local.
    let status = unsafe { AudioHardwareCreateAggregateDevice(cf, NonNull::from(&mut device_id)) };
    if status != NO_ERR {
        return Err(map_os_status("AudioHardwareCreateAggregateDevice", status));
    }
    if device_id == 0 {
        return Err(
            Error::Backend("native aggregate creation returned no device".into())
                .with_context(ErrorContext::new(Operation::Start)),
        );
    }
    Ok(device_id)
}

/// Generate a unique UUID string (for the aggregate UID).
fn new_uuid_string() -> String {
    use objc2_foundation::NSUUID;
    NSUUID::new().UUIDString().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `new_uuid_string` returns a 36-character UUID (8-4-4-4-12).
    #[test]
    fn uuid_string_has_expected_shape() {
        let s = new_uuid_string();
        assert_eq!(s.len(), 36);
        assert_eq!(s.matches('-').count(), 4);
    }

    /// `object_ids_to_nsarray` preserves the element count.
    #[test]
    fn object_ids_array_preserves_count() {
        let arr = object_ids_to_nsarray(&[1, 2, 3]);
        assert_eq!(arr.count(), 3);
    }
}

#[cfg(test)]
mod repro_tests {
    use super::*;
    use flexaudio_core::raw_ring;
    use objc2_core_audio_types::AudioBuffer;

    // The native trailing array is represented by two full AudioBuffer entries.
    // repr(C) gives the same header, padding, and array offset as AudioBufferList.
    #[repr(C)]
    struct TwoBuffers {
        count: u32,
        buffers: [AudioBuffer; 2],
    }

    fn buffer(samples: &mut [f32], channels: u32) -> AudioBuffer {
        AudioBuffer {
            mNumberChannels: channels,
            mDataByteSize: u32::try_from(std::mem::size_of_val(samples)).unwrap(),
            mData: samples.as_mut_ptr().cast(),
        }
    }

    #[test]
    fn regression_grouped_channels_preserve_frame_order() {
        let mut front = [0.001, 0.002, 0.011, 0.012];
        let mut rear = [0.003, 0.004, 0.013, 0.014];
        let list = TwoBuffers {
            count: 2,
            buffers: [buffer(&mut front, 2), buffer(&mut rear, 2)],
        };
        let (producer, mut consumer) = raw_ring(32);
        let mut sink = RawSink::new(producer, 48_000, 4);
        let mut scratch = Vec::with_capacity(32);
        let report = BufferReport::new(&sink);
        // SAFETY: repr(C) header and two entries match a two-buffer native list;
        // sample storage is aligned, initialized, and alive throughout the call.
        unsafe {
            push_buffer_list(
                &mut sink,
                &mut scratch,
                std::ptr::from_ref(&list).cast(),
                &SampleMailbox::default(),
                &report,
            );
        }
        let mut actual = [0.0; 8];
        let copied = consumer.pop_slice(&mut actual);
        assert_eq!(
            copied, 0,
            "multichannel data must never be reordered or delivered"
        );
        assert_eq!(
            report.take_error().unwrap().kind(),
            flexaudio_core::ErrorKind::UnsupportedFormat
        );
        assert!(report.take_error().is_none());
    }

    #[test]
    fn regression_unequal_planes_do_not_silently_truncate() {
        let mut left = [0.001, 0.002, 0.003];
        let mut right = [0.004, 0.005];
        let list = TwoBuffers {
            count: 2,
            buffers: [buffer(&mut left, 1), buffer(&mut right, 1)],
        };
        let (producer, mut consumer) = raw_ring(32);
        let mut sink = RawSink::new(producer, 48_000, 2);
        let mut scratch = Vec::with_capacity(32);
        let report = BufferReport::new(&sink);
        // SAFETY: same layout and storage invariants as the grouped-buffer fixture.
        unsafe {
            push_buffer_list(
                &mut sink,
                &mut scratch,
                std::ptr::from_ref(&list).cast(),
                &SampleMailbox::default(),
                &report,
            );
        }
        // Reject this inconsistent frame layout; do not publish a shortened valid-looking block.
        assert_eq!(consumer.pop(), None);
        assert!(report.take_error().is_none());
        let losses = report_for_loss(&sink);
        assert_eq!(losses.len(), 1);
        assert_eq!(
            losses[0].reason(),
            flexaudio_core::LossReason::MalformedBuffer
        );
        assert_eq!(losses[0].samples(), None);
        assert_eq!((losses[0].sample_rate(), losses[0].channels()), (48_000, 2));
        assert!(report_for_loss(&sink).is_empty());
    }

    fn report_for_loss(sink: &RawSink) -> Vec<flexaudio_core::AudioLoss> {
        sink.diagnostics().drain().unwrap()
    }

    #[test]
    fn regression_buffer_channels_must_match_sink() {
        let mut samples = [0.001, 0.002];
        let list = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [buffer(&mut samples, 2)],
        };
        let (producer, mut consumer) = raw_ring(16);
        let mut sink = RawSink::new(producer, 48_000, 1);
        let report = BufferReport::new(&sink);
        // SAFETY: valid single-buffer list and live, aligned f32 storage.
        unsafe {
            push_buffer_list(
                &mut sink,
                &mut Vec::new(),
                &list,
                &SampleMailbox::default(),
                &report,
            );
        }
        assert_eq!(
            consumer.pop(),
            None,
            "stereo bytes must not enter a mono sink"
        );
        let error = report
            .take_error()
            .expect("format mismatch must be observable");
        assert!(matches!(
            error.root(),
            Error::NativeFormatChanged {
                advertised: (48_000, 1),
                actual: (48_000, 2)
            }
        ));
        assert!(
            matches!(error, Error::Context { context, .. } if context.operation() == Operation::Normalize)
        );
    }

    #[test]
    fn supported_stereo_planes_and_interleaved_frames_keep_order() {
        let mut left = [0.1, 0.2, 0.3];
        let mut right = [-0.1, -0.2, -0.3];
        let list = TwoBuffers {
            count: 2,
            buffers: [buffer(&mut left, 1), buffer(&mut right, 1)],
        };
        let (producer, mut consumer) = raw_ring(32);
        let mut sink = RawSink::new(producer, 48_000, 2);
        let report = BufferReport::new(&sink);
        let mut scratch = Vec::with_capacity(6);
        let capacity = scratch.capacity();
        // SAFETY: complete native layout with live aligned f32 storage.
        unsafe {
            push_buffer_list(
                &mut sink,
                &mut scratch,
                std::ptr::from_ref(&list).cast(),
                &SampleMailbox::default(),
                &report,
            )
        };
        let mut actual = [0.0; 6];
        assert_eq!(consumer.pop_slice(&mut actual), 6);
        assert_eq!(actual, [0.1, -0.1, 0.2, -0.2, 0.3, -0.3]);
        assert_eq!(scratch.capacity(), capacity);
        let list = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [buffer(&mut actual, 2)],
        };
        // SAFETY: complete single-buffer layout with live aligned f32 storage.
        unsafe {
            push_buffer_list(
                &mut sink,
                &mut scratch,
                &list,
                &SampleMailbox::default(),
                &report,
            )
        };
        let mut interleaved = [0.0; 6];
        assert_eq!(consumer.pop_slice(&mut interleaved), 6);
        assert_eq!(interleaved, actual);
        assert!(report.take_error().is_none());
        assert!(report_for_loss(&sink).is_empty());
    }

    #[test]
    fn malformed_and_idle_buffers_remain_distinct() {
        let (producer, mut consumer) = raw_ring(32);
        let mut sink = RawSink::new(producer, 48_000, 2);
        let report = BufferReport::new(&sink);
        let mut data = [0.1, 0.2];
        let mut list = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [buffer(&mut data, 2)],
        };
        // An incomplete stereo frame.
        list.mBuffers[0].mDataByteSize = 4;
        // SAFETY: live native layout; declared bytes are within data's allocation.
        unsafe {
            push_buffer_list(
                &mut sink,
                &mut Vec::new(),
                &list,
                &SampleMailbox::default(),
                &report,
            )
        };
        assert_eq!(consumer.pop(), None);
        assert_eq!(
            report_for_loss(&sink)[0].reason(),
            flexaudio_core::LossReason::MalformedBuffer
        );
        list.mBuffers[0].mDataByteSize = 0;
        list.mBuffers[0].mData = std::ptr::null_mut();
        // SAFETY: size-zero native buffers need no sample storage.
        unsafe {
            push_buffer_list(
                &mut sink,
                &mut Vec::new(),
                &list,
                &SampleMailbox::default(),
                &report,
            )
        };
        assert!(report_for_loss(&sink).is_empty());
        assert!(report.take_error().is_none());
    }
}
