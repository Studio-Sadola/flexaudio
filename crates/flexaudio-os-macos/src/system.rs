//! [`MacSystemBackend`] - Process Tap loopback for all system audio output.
//!
//! Creates a tap with `CATapDescription::initStereoGlobalTapButExcludeProcesses([...])` and
//! captures through a private aggregate device and IOProc. Equivalent to Windows'
//! [`WasapiSystemBackend`](../flexaudio_os_windows) and Linux's
//! [`PwSystemBackend`](../flexaudio_os_linux).
//!
//! # `exclude_self`
//! Use `exclude_self` in [`MacSystemBackend::new`] to choose the exclusion set.
//! - `exclude_self == false` (default) -> no exclusions via `excludeProcesses([])`; capture all system audio.
//! - `exclude_self == true` -> exclude the calling process ([`std::process::id`]) through
//!   `excludeProcesses([self_object])`. This prevents capturing our own output (feedback prevention).
//!
//! exclude_pids extends the exclusion set with arbitrary pids (Electron helper tree):
//! the effective set is `exclude_pids union {self if exclude_self}`, and a non-empty set
//! takes the exclusion path (so it also applies when `exclude_self == false`).
//!
//! `exclude_self` applies only to system sources and is not combined with a process source's
//! [`ProcessMode`](flexaudio_core::types::ProcessMode) (system sources ignore `mode`).
//!
//! # Selecting an output device (`device_id`)
//! Select an output device with `device_id` in [`MacSystemBackend::new`].
//! - `None` (default) -> global tap for the default output.
//! - `Some(id)` -> create a tap for the output device selected by name or native UID with
//!   `initExcludingProcesses:andDeviceUID:withStream:` (resolve through
//!   [`resolve_output_device_uid`](crate::devices::resolve_output_device_uid)). If no device matches,
//!   `start` returns [`Error::DeviceNotFound`]. Enumerate devices with
//!   [`list_output_devices`](crate::list_output_devices).
//!
//! Device selection and process exclusion are combined: the tap captures audio sent to the
//! requested device while excluding the resolved process objects. Without a requested device,
//! the exclusion tap uses the default output.
//!
//! # Threading / Send
//! Keep `!Send` ObjC objects used by the tap/aggregate/IOProc ([`TapChain`]) on a dedicated
//! thread. [`MacSystemBackend`] stores only `Send` values (stop flag, [`JoinHandle`], and
//! cached format), following the same design as Windows.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use flexaudio_core::backend::{CaptureBackend, RawSink};
use flexaudio_core::types::{Error, Event, Result};

use crate::activity::ActivityQuery;
use crate::capture_health::SilenceDetector;
use crate::owner::{stop_owner, OwnerShutdown};
use flexaudio_core::{ErrorContext, Operation, ShutdownReport};

use crate::common::{native_format_from_source, translate_pid_to_object, FALLBACK_FORMAT};
use crate::native_probe::NativeProbe;
use crate::probe::{GenerationProbe, ProbeControl, ProbeDecision, PublicationGate, PROBE_TIMEOUT};
use crate::tap::{build_tap_chain, probe_tap_format, TapChain, TapKind};
use crate::terminal::{StartAction, TerminalFailure};

/// Choose the system tap from the resolved exclusion snapshot and optional device UID.
fn system_tap_kind(excluded_objects: Vec<u32>, device_uid: Option<String>) -> TapKind {
    match device_uid {
        Some(device_uid) => TapKind::ExcludeProcessesOnDevice {
            ids: excluded_objects,
            device_uid,
        },
        None => TapKind::ExcludeProcesses(excluded_objects),
    }
}

fn resolve_system_tap(
    exclude_self: bool,
    exclude_pids: &[u32],
    device_id: Option<&str>,
) -> Result<TapKind> {
    let mut ids = Vec::new();
    let own_pid = std::process::id();
    for pid in exclude_pids
        .iter()
        .copied()
        .chain(exclude_self.then_some(own_pid))
    {
        let macos_pid = checked_exclusion_pid(pid)?;
        if let Some(id) =
            resolve_exclusion(translate_pid_to_object(macos_pid), pid == own_pid, || {
                probe_process_exists(macos_pid)
            })?
        {
            ids.push(id);
        }
    }
    let uid = crate::devices::resolve_output_device_uid(device_id)?;
    Ok(system_tap_kind(ids, uid))
}

fn checked_exclusion_pid(pid: u32) -> Result<i32> {
    match i32::try_from(pid) {
        Ok(pid) if pid > 0 => Ok(pid),
        _ => Err(Error::InvalidArg(format!(
            "exclude_pids: pid {pid} is not a valid macOS pid"
        ))),
    }
}

/// Resolve the start-time exclusion snapshot; only confirmed process exit can
/// suppress a translation failure for a non-host pid.
fn resolve_exclusion(
    translation: Result<u32>,
    is_host: bool,
    probe: impl FnOnce() -> std::io::Result<()>,
) -> Result<Option<u32>> {
    match translation {
        Ok(0) if is_host => Err(Error::Backend(
            "host process exclusion could not be resolved".into(),
        )
        .with_context(ErrorContext::new(Operation::Start))),
        Ok(0) => match probe() {
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(None),
            _ => Err(
                Error::Backend("process exclusion could not be resolved".into())
                    .with_context(ErrorContext::new(Operation::Start)),
            ),
        },
        Ok(object_id) => Ok(Some(object_id)),
        Err(error) if !is_host => match probe() {
            Err(probe_error) if probe_error.raw_os_error() == Some(libc::ESRCH) => Ok(None),
            _ => Err(error),
        },
        Err(error) => Err(error),
    }
}

fn probe_process_exists(pid: i32) -> std::io::Result<()> {
    // SAFETY: The caller validated a positive process ID. Signal 0 checks
    // existence and permissions without sending a signal or using pointers.
    let status = unsafe { libc::kill(pid, 0) };
    if status == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// [`CaptureBackend`] that captures all system audio output through Process Tap.
///
/// Builds the tap chain (global tap -> aggregate -> IOProc) on a dedicated thread and sends
/// interleaved f32 from the IOProc RT block to [`RawSink::push`]. If tap creation fails (for
/// example, because TCC permission has not been granted), [`start`](CaptureBackend::start)
/// returns [`Error`] without panicking.
///
/// `exclude_self` controls whether to exclude the calling process's output (feedback prevention).
/// `device_id` selects the output device (`None` = default output).
///
/// This type is `Send`. It stores only `exclude_self`, `device_id`, a stop flag, [`JoinHandle`],
/// and the cached format; `!Send` ObjC objects stay on the dedicated thread.
pub struct MacSystemBackend {
    /// Host-process exclusion flag. When `true`, exclude this process ([`std::process::id`])
    /// with `excludeProcesses([self])`; when `false`, capture all system audio without exclusions.
    exclude_self: bool,
    /// Extra pids excluded from the tap (see `StreamConfig::exclude_pids`). The
    /// effective exclusion set is `exclude_pids union {self if exclude_self}`; a
    /// non-empty set takes the exclusion path.
    exclude_pids: Vec<u32>,
    /// Target inventory ID (name or native UID fallback; [`DeviceInfo::id`](flexaudio_core::types::DeviceInfo)).
    /// `None` validates the default output before a global tap; `Some(id)` targets that device.
    /// Process exclusions also apply to the selected device.
    device_id: Option<String>,
    /// Running flag (guards repeated start, signals stop, and tracks drop state). `Send`.
    stop_flag: Arc<AtomicBool>,
    silence_probe: bool,
    /// Serializes probe-result publication with the stop signal (never with owner join).
    publication: Arc<PublicationGate>,
    /// Owner-reported terminal failure, retained after stop and mailbox consumption.
    terminal: Arc<TerminalFailure>,
    /// Handle to the thread that owns the tap chain (`Some` after start).
    handle: Option<JoinHandle<Result<()>>>,
    shutdown: OwnerShutdown,
    receipt: flexaudio_core::ShutdownReceipt,
    /// Owner-thread notifications for the current capture generation.
    events: Option<mpsc::Receiver<Event>>,
    /// Output stream seed or last validated tap format.
    native: Cell<(u32, u16)>,
    seed_error: RefCell<Option<Error>>,
}

impl MacSystemBackend {
    /// Create a system loopback backend (does not create the tap yet).
    ///
    /// When `exclude_self` is `true`, `start` adds the calling process ([`std::process::id`]) to
    /// the exclusion set (feedback prevention). When `false`, the tap captures all system audio.
    ///
    /// If `device_id` is `Some(id)`, select the output by name or native UID (resolve to
    /// UID at `start`, returning [`Error::DeviceNotFound`] if missing). `None` selects the
    /// default output. Process exclusions also apply when a device is selected.
    ///
    /// The format is probed when the facade requests it before constructing a sink.
    pub fn new(exclude_self: bool, device_id: Option<String>) -> Self {
        // The output stream ASBD is only a hint. Keep the fallback if it is unavailable.
        // The validated tap format takes precedence before sink creation, and only
        // a failed tap probe should defer an error to start().
        let native = crate::version::ensure_process_tap_supported()
            .and_then(|()| crate::devices::selected_output_format(device_id.as_deref()))
            .unwrap_or(FALLBACK_FORMAT);
        Self {
            exclude_self,
            exclude_pids: Vec::new(),
            device_id,
            stop_flag: Arc::new(AtomicBool::new(false)),
            silence_probe: true,
            publication: Arc::new(PublicationGate::default()),
            terminal: Arc::new(TerminalFailure::default()),
            handle: None,
            shutdown: OwnerShutdown::default(),
            receipt: flexaudio_core::ShutdownReceipt::default(),
            events: None,
            native: Cell::new(native),
            seed_error: RefCell::new(None),
        }
    }

    /// Enable or disable the private silence diagnostic signal. Enabled by default.
    pub fn with_silence_probe(mut self, enabled: bool) -> Self {
        self.silence_probe = enabled;
        self
    }

    /// Exclude these pids' output in addition to `exclude_self`. Each pid is
    /// translated to its Core Audio process object at `start`. Unresolved host
    /// or live processes fail capture; only confirmed exited processes are skipped.
    ///
    /// Pids must be in `1..=i32::MAX`; invalid values fail capture readiness.
    /// A translation failure for a non-host pid is skipped only when `kill(pid, 0)`
    /// confirms that the process is gone (`ESRCH`). Existing processes, permission
    /// failures (`EPERM`), and other probe errors fail readiness with the original
    /// translation error. A translation failure for the host pid always fails
    /// readiness, because capturing without excluding it could echo our own output.
    ///
    /// Both the format probe and capture resolve the exclusion set. A helper
    /// that has yet to render audio may have no Core Audio process object, causing start
    /// to fail. Open the capture while the app is already playing, or
    /// reopen it when a new helper appears.
    pub fn with_exclude_pids(mut self, pids: Vec<u32>) -> Self {
        self.exclude_pids = pids;
        self
    }
}

impl Default for MacSystemBackend {
    fn default() -> Self {
        Self::new(false, None)
    }
}

impl CaptureBackend for MacSystemBackend {
    fn native_format(&self) -> (u32, u16) {
        native_format_from_source(
            &self.native,
            &self.seed_error,
            self.handle.is_none() && self.terminal.error().is_none(),
            || {
                crate::version::ensure_process_tap_supported()?;
                probe_tap_format(resolve_system_tap(
                    self.exclude_self,
                    &self.exclude_pids,
                    self.device_id.as_deref(),
                )?)
            },
        )
    }

    fn start(&mut self, sink: RawSink) -> Result<()> {
        let result = (|| {
            if self.terminal.check_start(self.handle.is_some())? == StartAction::AlreadyRunning {
                return Ok(());
            }

            if let Some(error) = self.seed_error.borrow().as_ref() {
                return Err(error.clone());
            }

            // Version gate: Process Tap requires macOS 14.4 or later. Check the OS version before
            // creating the tap; if unsupported, return typed Error::UnsupportedOsVersion instead
            // of obscuring the problem as a raw OSStatus->Backend error.
            crate::version::ensure_process_tap_supported()?;

            self.stop_flag.store(false, Ordering::SeqCst);
            self.publication
                .set_stop_reason(flexaudio_core::HelperStopReason::StreamStopped);

            let stop_flag = self.stop_flag.clone();
            let silence_probe = self.silence_probe;
            let publication = self.publication.clone();
            let terminal = self.terminal.clone();
            let cleanup = self.shutdown.cleanup.clone();
            let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
            let (event_tx, event_rx) = mpsc::channel();
            let exclude_self = self.exclude_self;
            let exclude_pids = self.exclude_pids.clone();
            // Move device_id (String) into the closure for owner-thread UID resolution.
            let device_id = self.device_id.clone();

            let handle = thread::Builder::new()
                .name("flexaudio-macos-system".into())
                .spawn(move || {
                    run_tap_thread(
                        TapThreadConfig {
                            kind: resolve_system_tap(
                                exclude_self,
                                &exclude_pids,
                                device_id.as_deref(),
                            ),
                            silence_probe,
                            cleanup,
                        },
                        sink,
                        stop_flag,
                        publication,
                        terminal,
                        ready_tx,
                        event_tx,
                    )
                })
                .map_err(|error| {
                    self.stop_flag.store(true, Ordering::SeqCst);
                    flexaudio_core::spawn_error("Core Audio capture owner", error)
                })?;

            match ready_rx.recv() {
                Ok(Ok(())) => {
                    self.handle = Some(handle);
                    self.shutdown.retain_lifecycle(self.events.as_ref());
                    if let Some(report) = self.shutdown.report() {
                        self.receipt.report_unobserved(
                            flexaudio_core::DropFailureOwner::SystemCapture,
                            report,
                        );
                    }
                    self.shutdown.reset();
                    self.receipt = flexaudio_core::ShutdownReceipt::default();
                    self.events = Some(event_rx);
                    Ok(())
                }
                Ok(Err(e)) => {
                    let report = ShutdownReport::new(
                        Some(e),
                        stop_owner(&self.publication, &self.stop_flag, Some(handle)),
                    );
                    self.shutdown.retain_startup_report(report)
                }
                Err(_) => {
                    let report = ShutdownReport::new(
                        Some(
                            Error::Backend(
                                "capture owner exited before reporting readiness".into(),
                            )
                            .with_context(ErrorContext::new(Operation::Start)),
                        ),
                        stop_owner(&self.publication, &self.stop_flag, Some(handle)),
                    );
                    self.shutdown.retain_startup_report(report)
                }
            }
        })();
        if let Err(error) = &result {
            self.receipt.acknowledge_error(error);
        }
        result
    }

    fn stop(&mut self) {
        self.retain_shutdown_outcome();
    }

    fn set_helper_stop_reason(&mut self, reason: flexaudio_core::HelperStopReason) {
        self.publication.set_stop_reason(reason);
    }

    fn stop_checked(&mut self) -> Result<()> {
        let result = {
            self.retain_shutdown_outcome();
            self.shutdown
                .report()
                .expect("completed owner shutdown")
                .result()
        };
        if let Err(error) = &result {
            self.receipt.acknowledge_error(error);
        }
        result
    }

    fn poll_event(&mut self) -> Option<Event> {
        let result = {
            self.shutdown
                .poll_lifecycle()
                .or_else(|| {
                    self.events
                        .as_ref()
                        .and_then(|events| events.try_recv().ok())
                })
                .or_else(|| self.shutdown.poll_event())
        };
        if let Some(error) = result.as_ref().and_then(Event::failure) {
            self.receipt.acknowledge_error(&error);
        }
        result
    }
}

impl Drop for MacSystemBackend {
    fn drop(&mut self) {
        self.stop();
        if let Some(report) = self.shutdown.report() {
            self.receipt
                .report_unobserved(flexaudio_core::DropFailureOwner::SystemCapture, report);
        }
    }
}

/// Capture selection and diagnostic policy for the tap owner thread.
pub(crate) struct TapThreadConfig {
    /// Process inclusion/exclusion and optional output device for the tap chain.
    pub kind: Result<TapKind>,
    /// Enable the bounded diagnostic probe when an active source produces silence.
    pub silence_probe: bool,
    /// Retained by the backend until owner join and all native drops complete.
    pub cleanup: Arc<crate::cleanup::CleanupLedger>,
}

/// Owner-thread body for the tap chain (shared by system / process capture).
///
/// Build the chain with [`build_tap_chain`] for `config.kind` and report success/failure through
/// `ready_tx`. After success, the IOProc continues processing blocks while this owner
/// checks source activity and, once per generation, runs a bounded private self-probe.
/// On stop or terminal denial, drop [`TapChain`] to release resources in reverse order.
pub(crate) fn run_tap_thread(
    config: TapThreadConfig,
    sink: RawSink,
    stop_flag: Arc<AtomicBool>,
    publication: Arc<PublicationGate>,
    terminal_failure: Arc<TerminalFailure>,
    ready_tx: mpsc::Sender<Result<()>>,
    event_tx: mpsc::Sender<Event>,
) -> Result<()> {
    let reject = |error: Error| ready_tx.send(Err(error.clone())).map_err(|_| error);
    let kind = match config.kind {
        Ok(kind) => kind,
        Err(error) => return reject(error),
    };
    let cleanup = config.cleanup;
    let activity = ActivityQuery::new(&kind);
    // CATapDescription / aggregate display name (private, so collisions are harmless; debug only).
    let label = match &kind {
        TapKind::IncludeProcesses(_) => "flexaudio-process-tap",
        TapKind::ExcludeProcesses(_) => "flexaudio-system-tap",
        TapKind::ExcludeProcessesOnDevice { .. } => "flexaudio-system-device-tap",
    };
    // SAFETY: build_tap_chain calls CoreAudio. Move sink into the block.
    let mut chain: TapChain = match unsafe { build_tap_chain(kind, label, sink, cleanup.clone()) } {
        Ok(c) => c,
        Err(error) => return reject(error),
    };

    if ready_tx.send(Ok(())).is_err() {
        // The caller has gone away. Drop the chain to clean up.
        chain.retain_shutdown_outcome();
        return Ok(());
    }

    let origin = std::time::Instant::now();
    let mut generation_probe = GenerationProbe::default();
    let mut detector = config
        .silence_probe
        .then_some(chain.observed_format)
        .flatten()
        .map(|(rate, channels)| SilenceDetector::new(rate, channels));
    // Process queries and message allocation stay on this owner thread, never in the IOProc.
    while !stop_flag.load(Ordering::SeqCst) {
        if let Some(error) = chain.take_buffer_error() {
            chain.gate_delivery();
            terminal_failure.record(error.clone());
            #[allow(
                clippy::let_underscore_must_use,
                reason = "The terminal cause is retained independently if the event receiver disconnects."
            )]
            let _ = event_tx.send(Event::TerminalError { error });
            break;
        }
        thread::park_timeout(std::time::Duration::from_millis(100));
        if stop_flag.load(Ordering::SeqCst) {
            break;
        }
        let emit = if let Some(detector) = detector.as_mut() {
            let active = activity.poll();
            detector.update(origin.elapsed(), chain.observations.snapshot(), active)
        } else {
            false
        };
        if emit {
            // Latch this generation before the probe emits any host-process audio.
            // Its output may reach a user tap when the host has not been excluded.
            detector = None;
            let control =
                ProbeControl::new(std::time::Instant::now() + PROBE_TIMEOUT, stop_flag.clone())
                    .with_cleanup_ledger(cleanup.clone())
                    .with_lifecycle(event_tx.clone(), publication.stop_reason());
            let decision = generation_probe.on_silence(&mut NativeProbe::new(), &control);
            let mut terminal = false;
            if let Some(decision) = decision {
                let published = publication.publish_probe_decision(&control, decision, |decision| {
                    let event = match decision {
                        ProbeDecision::Denied { detail } => {
                            // Close native delivery before publishing denial. Teardown
                            // stays on this owner, without a joining backend stop call.
                            chain.gate_delivery();
                            terminal_failure.record(Error::PermissionDenied {
                                permission: flexaudio_core::types::Permission::SystemAudio,
                                detail: detail.clone(),
                            });
                            terminal = true;
                            Event::PermissionDenied {
                                permission: flexaudio_core::types::Permission::SystemAudio,
                                detail,
                            }
                        }
                        ProbeDecision::Advisory { detail, error } => {
                            if let Some(error) = error {
                                #[allow(clippy::let_underscore_must_use, reason = "Probe cleanup is retained in the generation ledger if the event receiver disconnects.")]
                                let _ = event_tx.send(Event::RecoverableError { error });
                            }
                            Event::SilenceWhileSourceActive { detail }
                        }
                    };
                    #[allow(clippy::let_underscore_must_use, reason = "No listener remains when the event receiver disconnects; terminal and cleanup causes have separate retention.")]
                    let _ = event_tx.send(event);
                });
                if published.is_err() {
                    chain.gate_delivery();
                    publication.recover_when_active(&control, || {
                        let error = Error::Backend("self-probe publication gate poisoned".into());
                        terminal_failure.record(error.clone());
                        #[allow(clippy::let_underscore_must_use, reason = "The terminal cause is retained independently if the event receiver disconnects.")]
                        let _ = event_tx.send(Event::TerminalError { error });
                    });
                    terminal = true;
                }
            }
            if terminal {
                break;
            }
        }
    }

    // Quiesce the callback, then report even a final-buffer failure with no following PCM.
    chain.retain_shutdown_outcome();
    if let Some(error) = chain.take_buffer_error() {
        terminal_failure.record(error.clone());
        #[allow(
            clippy::let_underscore_must_use,
            reason = "The terminal cause is retained independently if the event receiver disconnects."
        )]
        let _ = event_tx.send(Event::TerminalError { error });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::UNKNOWN_OUTPUT_ID;

    #[test]
    fn implicit_drop_reports_new_failures_and_checked_stop_suppresses_duplicates() {
        let _guard = crate::owner::DROP_FAILURE_TEST_LOCK.lock().unwrap();
        let cause = Error::Backend("injected public system Drop failure".into())
            .with_context(ErrorContext::new(Operation::Stop));
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let notices = received.clone();
        let expected = cause.clone();
        flexaudio_core::set_drop_failure_handler(Some(Box::new(move |failure| {
            if failure.report.cleanup().contains(&expected) {
                notices.lock().unwrap().push(failure.clone());
            }
        })));
        for checked in [false, true] {
            let mut backend = MacSystemBackend::new(false, None);
            backend.handle = Some(thread::spawn(|| {
                Err(Error::Backend("injected public system Drop failure".into()))
            }));
            if checked {
                assert_eq!(backend.stop_checked(), Err(cause.clone()));
            }
            drop(backend);
        }
        flexaudio_core::set_drop_failure_handler(None);
        let received = received.lock().unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(
            received[0].owner,
            flexaudio_core::DropFailureOwner::SystemCapture
        );
        assert_eq!(received[0].report.result(), Err(cause));
    }

    #[test]
    fn silence_probe_defaults_on_and_can_be_disabled() {
        assert!(MacSystemBackend::new(false, None).silence_probe);
        assert!(
            !MacSystemBackend::new(false, None)
                .with_silence_probe(false)
                .silence_probe
        );
    }

    use flexaudio_core::raw_ring;

    #[test]
    fn checked_system_stop_keeps_capture_primary_and_owner_cleanup() {
        let mut backend = MacSystemBackend::new(false, None);
        backend.terminal.record(Error::DeviceLost);
        backend.handle = Some(thread::spawn(|| {
            Err(Error::Backend("injected cleanup failure".into()))
        }));
        let result = backend.stop_checked();
        let Error::Multiple(group) = result.as_ref().unwrap_err() else {
            panic!("primary and cleanup must survive")
        };
        assert_eq!(group.primary(), &Error::DeviceLost);
        assert_eq!(group.secondary().count(), 1);
        assert_eq!(backend.stop_checked(), result);
        assert!(
            matches!(backend.poll_event(), Some(Event::ShutdownError { error }) if matches!(error, Error::Context { context, .. } if context.operation() == Operation::Stop))
        );
        assert!(backend.poll_event().is_none());
    }

    #[test]
    fn failed_output_seed_does_not_mask_invalid_exclusion_on_direct_start() {
        let mut backend =
            MacSystemBackend::new(false, Some(UNKNOWN_OUTPUT_ID.into())).with_exclude_pids(vec![0]);
        assert_eq!(backend.native.get(), FALLBACK_FORMAT);
        assert_eq!(*backend.seed_error.borrow(), None);

        // Skip native_format() so the constructor is the only source of a cached error.
        let (producer, _consumer) = raw_ring(16);
        let (rate, channels) = FALLBACK_FORMAT;
        let result = backend.start(RawSink::new(producer, rate, channels));
        match crate::version::ensure_process_tap_supported() {
            Ok(()) => assert!(matches!(result, Err(Error::InvalidArg(_))), "{result:?}"),
            Err(error) => assert_eq!(result, Err(error)),
        }
    }

    #[test]
    fn start_returns_retained_probe_error_without_hardware() {
        let mut backend = MacSystemBackend::new(false, None);
        let error = Error::Backend("probe failed".into());
        backend.seed_error.replace(Some(error.clone()));
        let (producer, _consumer) = raw_ring(16);
        assert_eq!(backend.start(RawSink::new(producer, 48_000, 2)), Err(error));
    }

    #[test]
    fn repeated_start_returns_terminal_cause_before_running_noop_and_after_stop() {
        for cause in [
            Error::PermissionDenied {
                permission: flexaudio_core::types::Permission::SystemAudio,
                detail: "controlled diagnostic capture stayed zero".into(),
            },
            Error::Backend("self-probe publication gate poisoned".into()),
        ] {
            let mut backend = MacSystemBackend::new(false, None);
            // This completed Rust thread represents a registered owner handle;
            // neither this test nor these early start branches create native objects.
            backend.handle = Some(thread::spawn(|| Ok(())));
            let sink = || {
                let (producer, _consumer) = raw_ring(16);
                RawSink::new(producer, 48_000, 2)
            };
            assert_eq!(backend.start(sink()), Ok(()));
            backend.terminal.record(cause.clone());
            assert_eq!(backend.start(sink()), Err(cause.clone()));
            assert_eq!(backend.start(sink()), Err(cause.clone()));
            backend.stop();
            assert_eq!(backend.start(sink()), Err(cause));
        }
    }

    #[test]
    fn system_tap_without_device_or_exclusions_captures_default_output() {
        assert!(matches!(
            system_tap_kind(Vec::new(), None),
            TapKind::ExcludeProcesses(ids) if ids.is_empty()
        ));
    }

    #[test]
    fn system_tap_without_device_preserves_exclusions() {
        assert!(matches!(
            system_tap_kind(vec![42, 43, 42], None),
            TapKind::ExcludeProcesses(ids) if ids == vec![42, 43, 42]
        ));
    }

    #[test]
    fn system_tap_with_device_and_no_exclusions_captures_selected_output() {
        assert!(matches!(
            system_tap_kind(Vec::new(), Some("output-device-uid".into())),
            TapKind::ExcludeProcessesOnDevice { ids, device_uid }
                if ids.is_empty() && device_uid == "output-device-uid"
        ));
    }

    #[test]
    fn system_tap_with_device_preserves_exclusions_and_uid() {
        assert!(matches!(
            system_tap_kind(vec![42, 43, 42], Some("output-device-uid".into())),
            TapKind::ExcludeProcessesOnDevice { ids, device_uid }
                if ids == vec![42, 43, 42] && device_uid == "output-device-uid"
        ));
    }

    #[test]
    fn exclusion_without_audio_object_skips_only_confirmed_exit() {
        let result = resolve_exclusion(Ok(0), false, || {
            Err(std::io::Error::from_raw_os_error(libc::ESRCH))
        });
        assert!(matches!(result, Ok(None)));
    }

    #[test]
    fn exclusion_with_audio_object_includes_without_probe() {
        let result = resolve_exclusion(Ok(42), false, || {
            panic!("successful translation must not probe the process")
        });
        assert!(matches!(result, Ok(Some(42))));
    }

    #[test]
    fn host_translation_failure_fails_without_probe() {
        let result = resolve_exclusion(
            Err(Error::PermissionDenied {
                permission: flexaudio_core::types::Permission::SystemAudio,
                detail: "test denial".into(),
            }),
            true,
            || panic!("host translation failure must not probe the process"),
        );
        assert!(matches!(result, Err(Error::PermissionDenied { .. })));
    }

    #[test]
    fn non_host_translation_failure_skips_confirmed_exit() {
        let result = resolve_exclusion(
            Err(Error::PermissionDenied {
                permission: flexaudio_core::types::Permission::SystemAudio,
                detail: "test denial".into(),
            }),
            false,
            || Err(std::io::Error::from_raw_os_error(libc::ESRCH)),
        );
        assert!(matches!(result, Ok(None)));
    }

    #[test]
    fn existing_process_preserves_original_translation_error() {
        let result = resolve_exclusion(
            Err(Error::Backend("original translation error".into())),
            false,
            || Ok(()),
        );
        assert!(matches!(
            result,
            Err(Error::Backend(message)) if message == "original translation error"
        ));
    }

    #[test]
    fn eperm_preserves_original_translation_error() {
        let result = resolve_exclusion(
            Err(Error::Backend("original translation error".into())),
            false,
            || Err(std::io::Error::from_raw_os_error(libc::EPERM)),
        );
        assert!(matches!(
            result,
            Err(Error::Backend(message)) if message == "original translation error"
        ));
    }

    #[test]
    fn other_probe_errors_preserve_original_translation_error() {
        for probe_error in [
            std::io::Error::from_raw_os_error(libc::EINVAL),
            std::io::Error::other("unknown process probe failure"),
        ] {
            let result = resolve_exclusion(
                Err(Error::Backend("original translation error".into())),
                false,
                || Err(probe_error),
            );
            assert!(matches!(
                result,
                Err(Error::Backend(message)) if message == "original translation error"
            ));
        }
    }

    #[test]
    fn zero_exclusion_pid_is_invalid() {
        assert!(matches!(
            checked_exclusion_pid(0),
            Err(Error::InvalidArg(message))
                if message == "exclude_pids: pid 0 is not a valid macOS pid"
        ));
    }

    #[test]
    fn exclusion_pid_above_i32_max_is_invalid() {
        for pid in [2_147_483_648, u32::MAX] {
            assert!(matches!(
                checked_exclusion_pid(pid),
                Err(Error::InvalidArg(message))
                    if message == format!("exclude_pids: pid {pid} is not a valid macOS pid")
            ));
        }
    }

    #[test]
    fn positive_i32_exclusion_pid_boundaries_are_valid() {
        assert!(matches!(checked_exclusion_pid(1), Ok(1)));
        assert!(matches!(checked_exclusion_pid(2_147_483_647), Ok(i32::MAX)));
    }

    /// `new` + `native_format` return valid values without panicking.
    #[test]
    fn new_and_native_format_do_not_panic() {
        let backend = MacSystemBackend::new(false, None);
        let (rate, channels) = backend.native_format();
        assert!(rate > 0);
        assert!(channels > 0);
    }

    /// `start` -> `stop` does not panic regardless of whether tap creation succeeds.
    /// Accept `Err` if TCC permission is missing or tap creation is unavailable; panics are not accepted.
    #[test]
    fn start_then_stop_tolerates_failure() {
        let mut backend = MacSystemBackend::new(false, None);
        let (rate, channels) = backend.native_format();
        let cap = (rate as usize * channels as usize).max(1);
        let (prod, _cons) = raw_ring(cap);
        let sink = RawSink::new(prod, rate, channels);

        match backend.start(sink) {
            Ok(()) => {
                backend.stop();
                backend.stop(); // Repeated stop calls are safe too.
            }
            Err(_e) => { /* Missing TCC permission / unavailable tap is acceptable. */ }
        }
    }

    /// With `exclude_self == true`, `native_format` is valid and `start` -> `stop` does not
    /// panic (headless/CI may return `Err` without TCC; exercise the self-PID conversion path).
    #[test]
    fn new_exclude_self_start_then_stop_tolerates_failure() {
        let mut backend = MacSystemBackend::new(true, None);
        let (rate, channels) = backend.native_format();
        assert!(rate > 0);
        assert!(channels > 0);
        let cap = (rate as usize * channels as usize).max(1);
        let (prod, _cons) = raw_ring(cap);
        let sink = RawSink::new(prod, rate, channels);

        match backend.start(sink) {
            Ok(()) => {
                backend.stop();
                backend.stop(); // Repeated stop calls are safe too.
            }
            Err(_e) => { /* Missing TCC permission / unavailable tap / self-PID conversion failure is acceptable. */
            }
        }
    }

    /// The `with_exclude_pids` builder stores the pids and leaves `exclude_self` alone.
    #[test]
    fn exclude_pids_builder_is_stored() {
        let be = MacSystemBackend::new(false, None).with_exclude_pids(vec![11, 12]);
        assert_eq!(be.exclude_pids, vec![11, 12]);
        assert!(!be.exclude_self);
    }

    /// Specifying a nonexistent output-device name makes `start` return `DeviceNotFound`.
    /// Name resolution fails deterministically even when headless (before macOS 14.4, the
    /// version gate returns `UnsupportedOsVersion` first, which is also acceptable).
    #[test]
    fn new_with_unknown_device_id_returns_device_not_found() {
        let mut backend = MacSystemBackend::new(false, Some(UNKNOWN_OUTPUT_ID.into()));
        let (rate, channels) = backend.native_format();
        let cap = (rate as usize * channels as usize).max(1);
        let (prod, _cons) = raw_ring(cap);
        let sink = RawSink::new(prod, rate, channels);

        match backend.start(sink) {
            Err(Error::DeviceNotFound) | Err(Error::UnsupportedOsVersion) => {}
            other => panic!("expected DeviceNotFound or UnsupportedOsVersion, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod repro_tests {
    use super::*;

    #[test]
    fn regression_unresolved_host_exclusion_fails_closed() {
        assert!(resolve_exclusion(Ok(0), true, || Ok(())).is_err());
    }

    #[test]
    fn regression_unresolved_live_exclusion_fails_closed() {
        assert!(resolve_exclusion(Ok(0), false, || Ok(())).is_err());
    }
}

impl MacSystemBackend {
    // Both stop entry points use this one retained teardown outcome.
    fn retain_shutdown_outcome(&mut self) {
        self.shutdown.finish(
            &self.publication,
            &self.stop_flag,
            &self.terminal,
            self.handle.take(),
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn shutdown_fixture(
        handle: JoinHandle<Result<()>>,
        cleanup: Arc<crate::cleanup::CleanupLedger>,
        primary: Option<Error>,
    ) -> Self {
        let mut backend = Self::new(false, None);
        backend.handle = Some(handle);
        backend.shutdown.cleanup = cleanup;
        if let Some(primary) = primary {
            backend.terminal.record(primary);
        }
        backend
    }
}

#[cfg(any(test, feature = "test-support"))]
impl crate::test_support::FixtureBackend for MacSystemBackend {
    fn retained_report(&self) -> &ShutdownReport {
        self.shutdown.report().expect("shutdown report retained")
    }
    fn reject_start(&mut self) -> Result<()> {
        let cleanup = stop_owner(&self.publication, &self.stop_flag, self.handle.take());
        self.shutdown
            .retain_startup_report(ShutdownReport::new(Some(Error::DeviceNotFound), cleanup))
    }
}
