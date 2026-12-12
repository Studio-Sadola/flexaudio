//! Shared helpers for the macOS backend: PID -> AudioObjectID conversion, a thin wrapper around
//! `AudioObjectGetPropertyData`, reading `(rate, channels)` and float status from ASBD, converting
//! `OSStatus` to [`Error`], and a monotonic clock.
//!
//! Both [`MacSystemBackend`](crate::MacSystemBackend) and
//! [`MacProcessBackend`](crate::MacProcessBackend) run the [`tap`](crate::tap) chain (process tap
//! -> aggregate device -> IOProc). They differ only in how they create [`CATapDescription`]
//! (INCLUDE = mixdown / EXCLUDE = global), so tap creation, aggregation, IOProc, and teardown are
//! shared.

use std::ffi::c_void;
use std::ptr::NonNull;

use flexaudio_core::clock::monotonic_now_ns;
use flexaudio_core::types::{Error, Permission};
use flexaudio_core::{ErrorContext, NativeStatus, Operation};

use objc2_core_audio::{
    kAudioHardwareBadPropertySizeError, kAudioHardwarePropertyTranslatePIDToProcessObject,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject,
    kAudioTapPropertyFormat, AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize,
    AudioObjectHasProperty, AudioObjectID, AudioObjectPropertyAddress,
};
use objc2_core_audio_types::{
    kAudioFormatFlagIsBigEndian, kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved,
    kAudioFormatLinearPCM, AudioStreamBasicDescription,
};
use objc2_core_foundation::{CFRetained, CFString};

/// CoreAudio's `OSStatus` success value, `noErr`.
pub(crate) const NO_ERR: i32 = 0;

/// Fallback `(48000, 2)` when format retrieval fails.
pub(crate) const FALLBACK_FORMAT: (u32, u16) = (48_000, 2);

/// Refresh a stopped backend while retaining failures for start.
pub(crate) fn native_format_from_source(
    cached: &std::cell::Cell<(u32, u16)>,
    failure: &std::cell::RefCell<Option<Error>>,
    refresh: bool,
    source: impl FnOnce() -> flexaudio_core::types::Result<(u32, u16)>,
) -> (u32, u16) {
    if refresh {
        match source() {
            Ok(format) => {
                cached.set(format);
                failure.replace(None);
            }
            Err(Error::UnsupportedOsVersion) => {
                failure.replace(None);
            }
            Err(error) => {
                failure.replace(Some(error));
            }
        }
    }
    cached.get()
}

/// Monotonic clock (ns). The downstream `ClockNormalizer` establishes the initial origin, so a
/// monotonic approximation of the arrival time is sufficient here.
pub(crate) fn now_ns() -> i64 {
    monotonic_now_ns()
}

/// Convert `OSStatus` to [`Error`] with context.
///
/// Map permission-denial statuses (`kAudioHardwareIllegalOperationError`, returned when TCC
/// rejects tap creation) to [`Error::PermissionDenied`], and missing-device statuses
/// (`kAudioHardwareBadDeviceError`) to [`Error::DeviceNotFound`] to align error kinds across OSes.
/// The first capture's OS prompt is the authoritative permission check (no private TCC SPI), so
/// this only best-effort maps statuses that look like denials. Other statuses become
/// [`Error::Backend`].
pub(crate) fn map_os_status(call: &'static str, status: i32) -> Error {
    map_os_status_at(Operation::Start, call, status)
}

pub(crate) fn map_os_status_at(operation: Operation, call: &'static str, status: i32) -> Error {
    // Representative CoreAudio OSStatus values (four-character codes).
    // 'who?' = kAudioHardwareUnknownPropertyError, '!obj' = kAudioHardwareBadObjectError,
    // 'nope' = kAudioHardwareIllegalOperationError, 'stop' = kAudioHardwareNotRunningError,
    // '!dev' = kAudioHardwareBadDeviceError.
    const ILLEGAL_OPERATION: i32 = 0x6e6f7065; // 'nope' - common when TCC denies access
    const NOT_RUNNING: i32 = 0x73746f70; // 'stop'
    const BAD_OBJECT: i32 = 0x216f626a; // '!obj'
    const BAD_DEVICE: i32 = 0x21646576; // '!dev' - requested device is missing or invalid

    let error = match status {
        // 'nope' (illegal operation) can also mean tap/aggregate creation was denied due to
        // missing permission, so map it to PermissionDenied (typical when the OS prompt is denied).
        ILLEGAL_OPERATION => Error::PermissionDenied {
            permission: Permission::SystemAudio,
            detail: "Core Audio rejected the operation; system/process recording access may have been denied".into(),
        },
        // '!dev' (invalid device) indicates the requested device or endpoint is missing, so map it
        // to DeviceNotFound.
        BAD_DEVICE => Error::DeviceNotFound,
        NOT_RUNNING => Error::Backend("Core Audio is not running (OSStatus 'stop')".into()),
        BAD_OBJECT => Error::Backend("bad audio object (OSStatus '!obj')".into()),
        other => {
            // Make the four-character code readable (four printable ASCII characters, or decimal).
            let be = (other as u32).to_be_bytes();
            if be.iter().all(|&b| (0x20..=0x7e).contains(&b)) {
                Error::Backend(format!(
                    "OSStatus '{}' ({other})",
                    String::from_utf8_lossy(&be)
                ))
            } else {
                Error::Backend(format!("OSStatus {other}"))
            }
        }
    };
    error.with_context(
        ErrorContext::new(operation).with_native_status(NativeStatus::OsStatus {
            call,
            value: status,
        }),
    )
}

/// Create a property address with the given scope and main element.
fn property_address(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    }
}

/// Create a property address for global scope and the main element.
fn global_address(selector: u32) -> AudioObjectPropertyAddress {
    property_address(selector, kAudioObjectPropertyScopeGlobal)
}

/// Query an optional CFString; absence is distinct from a failed native query.
/// Returned CFString references follow the Copy rule and are released on exit.
pub(crate) fn query_cfstring_property(
    object: AudioObjectID,
    selector: u32,
    scope: u32,
) -> Result<Option<String>, Error> {
    let addr = property_address(selector, scope);
    // SAFETY: addr is a live initialized property address; no property payload is read.
    if !unsafe { AudioObjectHasProperty(object, NonNull::from(&addr)) } {
        return Ok(None);
    }
    let mut cf_ref: *const CFString = core::ptr::null();
    let expected_size = core::mem::size_of::<*const CFString>() as u32;
    let mut size = expected_size;
    // SAFETY: storage is writable for one owned CFStringRef and the supplied capacity.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&addr),
            0,
            core::ptr::null(),
            NonNull::from(&mut size),
            NonNull::new_unchecked((&mut cf_ref as *mut *const CFString).cast::<c_void>()),
        )
    };
    if status != NO_ERR {
        return Err(map_os_status_at(
            Operation::Enumerate,
            "AudioObjectGetPropertyData(CFString)",
            status,
        ));
    }
    if size != expected_size {
        return Err(Error::Backend(
            "native text property returned an invalid size; retry discovery".into(),
        )
        .with_context(ErrorContext::new(Operation::Enumerate)));
    }
    let Some(cf_ref) = NonNull::new(cf_ref as *mut CFString) else {
        return Ok(None);
    };
    // SAFETY: the successful native query returned a retained CFString owned by this call.
    let cf = unsafe { CFRetained::from_raw(cf_ref) };
    let value = cf.to_string();
    Ok((!value.is_empty()).then_some(value))
}

/// Health inference explicitly treats a failed query as unknown and makes no denial claim.
pub(crate) fn read_cfstring_property(
    object: AudioObjectID,
    selector: u32,
    scope: u32,
) -> Option<String> {
    query_cfstring_property(object, selector, scope)
        .ok()
        .flatten()
}

/// Convert a PID to an `AudioObjectID` (process object).
///
/// Query the system object with `kAudioHardwarePropertyTranslatePIDToProcessObject` and pass
/// `pid` (i32) as the qualifier. `Ok(0)` means the process is silent or absent and has no
/// corresponding audio object (the caller interprets this as [`Error::DeviceNotFound`] or similar).
pub(crate) fn translate_pid_to_object(pid: i32) -> Result<AudioObjectID, Error> {
    let address = global_address(kAudioHardwarePropertyTranslatePIDToProcessObject);
    let mut out_object: AudioObjectID = 0;
    let mut size = core::mem::size_of::<AudioObjectID>() as u32;

    // SAFETY: `address`/`size`/`out` are valid locals. The qualifier is a valid pointer to `pid`
    // (i32).
    let status = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject as AudioObjectID,
            NonNull::from(&address),
            core::mem::size_of::<i32>() as u32,
            (&pid as *const i32).cast::<c_void>(),
            NonNull::from(&mut size),
            NonNull::new_unchecked((&mut out_object as *mut AudioObjectID).cast::<c_void>()),
        )
    };
    if status != NO_ERR {
        return Err(map_os_status(
            "AudioObjectGetPropertyData(TranslatePIDToProcessObject)",
            status,
        ));
    }
    Ok(out_object)
}

/// Read an array-valued `AudioObjectID` property from the system object (for example, the device
/// list from `kAudioHardwarePropertyDevices` or process objects from
/// `kAudioHardwarePropertyProcessObjectList`).
///
/// If the list changes size between the size query and data read, it may return
/// `kAudioHardwareBadPropertySizeError`, so retry transient failures a few times. Pass the exact
/// allocated buffer size to `GetPropertyData`: element count * element size in bytes.
///
/// On failure, return the raw `OSStatus`. The caller decides whether to treat it as empty or
/// convert it to a typed error with [`map_os_status`] (device enumeration treats it as empty;
/// process enumeration returns a typed error).
pub(crate) fn read_system_object_list(selector: u32) -> Result<Vec<AudioObjectID>, i32> {
    let system = AudioObjectID::try_from(kAudioObjectSystemObject).expect("positive system ID");
    read_object_list(system, global_address(selector))
}

pub(crate) fn read_object_list(
    object: AudioObjectID,
    address: AudioObjectPropertyAddress,
) -> Result<Vec<AudioObjectID>, i32> {
    const MAX_ATTEMPTS: u32 = 4;
    let mut last_status = NO_ERR;
    for _ in 0..MAX_ATTEMPTS {
        match read_object_list_once(object, &address) {
            Ok(ids) => return Ok(ids),
            Err(status) if status == kAudioHardwareBadPropertySizeError => {
                last_status = status;
            }
            Err(status) => return Err(status),
        }
    }
    Err(last_status)
}

fn read_object_list_once(
    object: AudioObjectID,
    address: &AudioObjectPropertyAddress,
) -> Result<Vec<AudioObjectID>, i32> {
    let mut size: u32 = 0;
    // SAFETY: `address`/`size` are valid locals. No qualifier is needed (null/0).
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            object,
            NonNull::from(address),
            0,
            core::ptr::null(),
            NonNull::from(&mut size),
        )
    };
    if status != NO_ERR {
        return Err(status);
    }
    let elem = core::mem::size_of::<AudioObjectID>();
    if size as usize % elem != 0 {
        return Err(kAudioHardwareBadPropertySizeError);
    }
    let count = size as usize / elem;
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut ids: Vec<AudioObjectID> = vec![0; count];
    let mut data_size = size;
    // SAFETY: `ids` has space for `count` elements. `data_size` is element count * element size.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(address),
            0,
            core::ptr::null(),
            NonNull::from(&mut data_size),
            NonNull::new_unchecked(ids.as_mut_ptr().cast::<c_void>()),
        )
    };
    if status != NO_ERR {
        return Err(status);
    }
    if data_size > size || data_size as usize % elem != 0 {
        return Err(kAudioHardwareBadPropertySizeError);
    }
    // Truncate to the number of elements actually written (the list may shrink between calls).
    ids.truncate(data_size as usize / elem);
    Ok(ids)
}

/// Read a tap or stream ASBD, rejecting incomplete descriptions.
pub(crate) fn read_asbd(
    object: AudioObjectID,
    selector: u32,
    call: &'static str,
) -> Result<AudioStreamBasicDescription, Error> {
    let address = global_address(selector);
    // ASBD has no Default, so zero-initialize it and let the OS fill it in.
    // SAFETY: AudioStreamBasicDescription is a `#[repr(C)]` POD with only numeric fields, so zero
    // initialization is valid.
    let mut asbd: AudioStreamBasicDescription = unsafe { core::mem::zeroed() };
    let mut size = core::mem::size_of::<AudioStreamBasicDescription>() as u32;

    // SAFETY: `address`/`size`/`asbd` are valid locals. No qualifier is needed (null/0).
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            0,
            core::ptr::null(),
            NonNull::from(&mut size),
            NonNull::new_unchecked(
                (&mut asbd as *mut AudioStreamBasicDescription).cast::<c_void>(),
            ),
        )
    };
    if status != NO_ERR {
        return Err(map_os_status(call, status));
    }
    if size as usize != core::mem::size_of::<AudioStreamBasicDescription>() {
        return Err(Error::UnsupportedFormat(
            "native format description has an invalid size".into(),
        ));
    }
    Ok(asbd)
}

/// Read and validate the complete native f32 description before registering an IOProc.
pub(crate) fn tap_native_format(tap_id: AudioObjectID) -> Result<(u32, u16), Error> {
    validate_tap_asbd(&read_asbd(
        tap_id,
        kAudioTapPropertyFormat,
        "AudioObjectGetPropertyData(TapFormat)",
    )?)
}

pub(crate) fn asbd_dimensions(asbd: &AudioStreamBasicDescription) -> Result<(u32, u16), Error> {
    if !asbd.mSampleRate.is_finite() || asbd.mSampleRate <= 0.0 || asbd.mChannelsPerFrame == 0 {
        return Err(Error::InvalidArg(
            "native rate and channels must be positive".into(),
        ));
    }
    if asbd.mSampleRate.fract() != 0.0
        || asbd.mSampleRate > f64::from(u32::MAX)
        || asbd.mChannelsPerFrame > 2
    {
        return Err(Error::UnsupportedFormat(
            "native input must use an integer rate and at most two channels".into(),
        ));
    }
    let channels = u16::try_from(asbd.mChannelsPerFrame)
        .map_err(|_| Error::UnsupportedFormat("native channel count is unsupported".into()))?;
    Ok((asbd.mSampleRate as u32, channels))
}

fn validate_tap_asbd(asbd: &AudioStreamBasicDescription) -> Result<(u32, u16), Error> {
    let (rate, channels) = asbd_dimensions(asbd)?;
    let frame_bytes = if asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0 {
        4
    } else {
        u32::from(channels) * 4
    };
    if asbd.mFormatID != kAudioFormatLinearPCM
        || asbd.mFormatFlags & kAudioFormatFlagIsFloat == 0
        || asbd.mFormatFlags & kAudioFormatFlagIsBigEndian != 0
        || asbd.mBitsPerChannel != 32
        || asbd.mBytesPerFrame != frame_bytes
        || asbd.mFramesPerPacket != 1
        || asbd.mBytesPerPacket != frame_bytes
    {
        return Err(Error::UnsupportedFormat(
            "native input must contain complete native-endian f32 PCM frames".into(),
        ));
    }
    Ok((rate, channels))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `map_os_status` converts representative codes as expected.
    #[test]
    fn map_os_status_maps_known_codes() {
        assert!(matches!(
            map_os_status("x", 0x6e6f7065).root(),
            Error::PermissionDenied {
                permission: Permission::SystemAudio,
                ..
            }
        ));
        // '!dev' (invalid device) maps to DeviceNotFound.
        assert!(matches!(
            map_os_status("x", 0x21646576).root(),
            Error::DeviceNotFound
        ));
        assert!(matches!(
            map_os_status("x", 0x73746f70).root(),
            Error::Backend(_)
        ));
        // Four-character-code formatting (printable ASCII).
        let e = map_os_status("ctx", i32::from_be_bytes(*b"abcd"));
        assert!(format!("{e}").contains("abcd"));
    }

    /// The fallback format is `(48000, 2)` as specified by the contract.
    #[test]
    fn fallback_format_is_48k_stereo() {
        assert_eq!(FALLBACK_FORMAT, (48_000, 2));
    }

    fn stereo_asbd() -> AudioStreamBasicDescription {
        AudioStreamBasicDescription {
            mSampleRate: 48_000.0,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat,
            mBytesPerPacket: 8,
            mFramesPerPacket: 1,
            mBytesPerFrame: 8,
            mChannelsPerFrame: 2,
            mBitsPerChannel: 32,
            mReserved: 0,
        }
    }

    #[test]
    fn validated_tap_rate_overrides_output_stream_seed() {
        use std::cell::{Cell, RefCell};

        let mut stream = stereo_asbd();
        stream.mSampleRate = 44_100.0;
        let cache = Cell::new(asbd_dimensions(&stream).unwrap());
        let failure = RefCell::new(None);
        assert_eq!(cache.get(), (44_100, 2));
        let probe = || validate_tap_asbd(&stereo_asbd());
        let format = native_format_from_source(&cache, &failure, true, probe);
        assert_eq!(format, (48_000, 2));
        assert_eq!(cache.get(), (48_000, 2));
        assert_eq!(*failure.borrow(), None);
    }

    #[test]
    fn native_description_accepts_complete_f32_and_rejects_unknown_layouts() {
        let mut asbd = stereo_asbd();
        assert_eq!(validate_tap_asbd(&asbd), Ok((48_000, 2)));
        asbd.mFormatFlags |= kAudioFormatFlagIsNonInterleaved;
        asbd.mBytesPerFrame = 4;
        asbd.mBytesPerPacket = 4;
        assert_eq!(validate_tap_asbd(&asbd), Ok((48_000, 2)));
        asbd.mBitsPerChannel = 64;
        assert_eq!(
            validate_tap_asbd(&asbd).unwrap_err().kind(),
            flexaudio_core::ErrorKind::UnsupportedFormat
        );
        let mut asbd = stereo_asbd();
        asbd.mChannelsPerFrame = 4;
        assert_eq!(
            validate_tap_asbd(&asbd).unwrap_err().kind(),
            flexaudio_core::ErrorKind::UnsupportedFormat
        );
        asbd.mChannelsPerFrame = 0;
        assert_eq!(
            validate_tap_asbd(&asbd).unwrap_err().kind(),
            flexaudio_core::ErrorKind::InvalidArg
        );
    }
}

#[cfg(test)]
mod repro_tests {
    use super::*;

    #[test]
    fn regression_bad_device_retains_operation_and_status() {
        let error = map_os_status("AudioDeviceStart", 0x21646576);
        assert_eq!(error.kind(), flexaudio_core::ErrorKind::DeviceNotFound);
        let Error::Context { context, .. } = &error else {
            panic!("missing native context")
        };
        assert_eq!(context.operation(), Operation::Start);
        assert_eq!(
            context.native_status(),
            Some(NativeStatus::OsStatus {
                call: "AudioDeviceStart",
                value: 0x21646576
            })
        );
        assert!(!error.to_string().contains("AudioDeviceStart"));
        assert!(error.to_string().contains("560227702"));
    }
}

#[cfg(test)]
mod format_cache_tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn backends_remain_send() {
        fn assert_send<T: Send>() {}
        assert_send::<crate::MacSystemBackend>();
        assert_send::<crate::MacProcessBackend>();
    }

    #[test]
    fn stopped_success_updates_cache_and_clears_failure() {
        let cache = Cell::new(FALLBACK_FORMAT);
        let error = RefCell::new(Some(Error::DeviceNotFound));
        assert_eq!(
            native_format_from_source(&cache, &error, true, || Ok((44_100, 1))),
            (44_100, 1)
        );
        assert_eq!(*error.borrow(), None);
    }

    #[test]
    fn stopped_failure_retains_cache_and_error() {
        let cache = Cell::new((44_100, 2));
        let error = RefCell::new(None);
        let cause = Error::Backend("probe failed".into());
        assert_eq!(
            native_format_from_source(&cache, &error, true, || Err(cause.clone())),
            (44_100, 2)
        );
        assert_eq!(*error.borrow(), Some(cause));
    }

    #[test]
    fn running_does_not_probe() {
        let cache = Cell::new(FALLBACK_FORMAT);
        let error = RefCell::new(None);
        assert_eq!(
            native_format_from_source(&cache, &error, false, || panic!("must not probe")),
            FALLBACK_FORMAT
        );
    }

    #[test]
    fn unsupported_version_does_not_retain_probe_error() {
        let cache = Cell::new(FALLBACK_FORMAT);
        let error = RefCell::new(Some(Error::DeviceNotFound));
        assert_eq!(
            native_format_from_source(&cache, &error, true, || Err(Error::UnsupportedOsVersion)),
            FALLBACK_FORMAT
        );
        assert_eq!(*error.borrow(), None);
    }
}
