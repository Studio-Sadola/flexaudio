//! [`MacProcessBackend`] - Process Tap loopback for an individual process.
//!
//! Converts the target PID to an `AudioObjectID` and uses [`ProcessMode`] to select INCLUDE or EXCLUDE.
//! - [`ProcessMode::Include`] (default) -> `initStereoMixdownOfProcesses([objectID])`
//!   (captures only the target PID).
//! - [`ProcessMode::Exclude`] -> `initStereoGlobalTapButExcludeProcesses([objectID])`
//!   (captures all system audio except the target PID).
//!
//! `mode` applies only to process sources and is not combined with `exclude_self` on system sources
//! (process sources ignore `exclude_self`).
//!
//! Equivalent to Windows [`WasapiProcessBackend`](../flexaudio_os_windows) and Linux
//! [`PwProcessBackend`](../flexaudio_os_linux).
//!
//! # Threading / Send
//! Uses the same design as [`MacSystemBackend`](crate::MacSystemBackend). Confine the `!Send` ObjC
//! value ([`TapChain`]) to a dedicated thread; the backend itself holds only `Send` values.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use flexaudio_core::backend::{CaptureBackend, RawSink};
use flexaudio_core::types::{Error, Event, ProcessMode, Result};

use crate::owner::{stop_owner, OwnerShutdown};
use flexaudio_core::{ErrorContext, Operation, ShutdownReport};

use crate::common::{native_format_from_source, translate_pid_to_object, FALLBACK_FORMAT};
use crate::probe::PublicationGate;
use crate::system::{run_tap_thread, TapThreadConfig};
use crate::tap::{probe_tap_format, TapKind};
use crate::terminal::{StartAction, TerminalFailure};

fn probe_process_kind(object: u32, mode: ProcessMode) -> Result<TapKind> {
    if object == 0 {
        return Err(Error::DeviceNotFound);
    }
    Ok(match mode {
        ProcessMode::Include => TapKind::IncludeProcesses(vec![object]),
        ProcessMode::Exclude => TapKind::ExcludeProcesses(vec![object]),
    })
}

fn checked_target_pid(target_pid: u32) -> Result<i32> {
    i32::try_from(target_pid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or_else(|| Error::InvalidArg("target_pid must be in 1..=i32::MAX".into()))
}

fn resolve_process_tap(pid: i32, mode: ProcessMode) -> Result<TapKind> {
    probe_process_kind(translate_pid_to_object(pid)?, mode)
}

/// A [`CaptureBackend`] that captures audio for a specific PID using a process-specific Process Tap.
///
/// Converts the PID to an objectID and builds the tap chain on a dedicated thread, then sends
/// interleaved f32 from the IOProc real-time block to [`RawSink::push`]. If the target is silent or
/// absent and no objectID is available, [`start`](CaptureBackend::start) returns
/// [`Error::DeviceNotFound`] instead of panicking.
///
/// This type is `Send`. It holds only `target_pid`, `mode`, a stop flag, [`JoinHandle`], and a cached
/// format; the `!Send` ObjC values stay on the dedicated thread.
pub struct MacProcessBackend {
    /// PID of the process to capture.
    target_pid: u32,
    /// Capture mode. [`ProcessMode::Include`] captures only the target PID;
    /// [`ProcessMode::Exclude`] captures all system audio except the target PID.
    mode: ProcessMode,
    /// Running flag (guards duplicate starts, signals stop, and tracks drop state). `Send`.
    stop_flag: Arc<AtomicBool>,
    silence_probe: bool,
    /// Probe publication and stop are ordered; the lock is released before joining.
    publication: Arc<PublicationGate>,
    /// Owner-reported terminal failure, retained after stop and mailbox consumption.
    terminal: Arc<TerminalFailure>,
    /// Handle for the thread that owns the tap chain (`Some` after start).
    handle: Option<JoinHandle<Result<()>>>,
    shutdown: OwnerShutdown,
    receipt: flexaudio_core::ShutdownReceipt,
    /// Owner-thread notifications for the current capture generation.
    events: Option<mpsc::Receiver<Event>>,
    /// Last format read from a short-lived tap.
    native: Cell<(u32, u16)>,
    seed_error: RefCell<Option<Error>>,
}

impl MacProcessBackend {
    /// Build the backend from a target PID and [`ProcessMode`] (does not connect yet).
    pub fn new(target_pid: u32, mode: ProcessMode) -> Self {
        Self {
            target_pid,
            mode,
            stop_flag: Arc::new(AtomicBool::new(false)),
            silence_probe: true,
            publication: Arc::new(PublicationGate::default()),
            terminal: Arc::new(TerminalFailure::default()),
            handle: None,
            shutdown: OwnerShutdown::default(),
            receipt: flexaudio_core::ShutdownReceipt::default(),
            events: None,
            native: Cell::new(FALLBACK_FORMAT),
            seed_error: RefCell::new(None),
        }
    }

    /// Enable or disable the private silence diagnostic signal. Enabled by default.
    pub fn with_silence_probe(mut self, enabled: bool) -> Self {
        self.silence_probe = enabled;
        self
    }

    /// PID of the process to capture.
    pub fn target_pid(&self) -> u32 {
        self.target_pid
    }

    /// Capture mode held by this backend.
    pub fn mode(&self) -> ProcessMode {
        self.mode
    }
}

impl CaptureBackend for MacProcessBackend {
    fn native_format(&self) -> (u32, u16) {
        native_format_from_source(
            &self.native,
            &self.seed_error,
            self.handle.is_none() && self.terminal.error().is_none(),
            || {
                crate::version::ensure_process_tap_supported()?;
                let pid = checked_target_pid(self.target_pid)?;
                probe_tap_format(resolve_process_tap(pid, self.mode)?)
            },
        )
    }

    fn start(&mut self, sink: RawSink) -> Result<()> {
        let result = (|| {
            if self.terminal.check_start(self.handle.is_some())? == StartAction::AlreadyRunning {
                return Ok(());
            }

            let target_pid = checked_target_pid(self.target_pid)?;

            if let Some(error) = self.seed_error.borrow().as_ref() {
                return Err(error.clone());
            }

            // Version gate: Process Tap requires macOS 14.4 or later. Check the OS version before
            // creating the tap; return the typed Error::UnsupportedOsVersion instead of converting a
            // raw OSStatus into a Backend error.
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
            // ProcessMode is Copy, so it can be moved directly into the closure.
            let mode = self.mode;

            let handle = thread::Builder::new()
                .name("flexaudio-macos-process".into())
                .spawn(move || {
                    // Resolve the capture PID again on the owner thread.
                    run_tap_thread(
                        TapThreadConfig {
                            kind: resolve_process_tap(target_pid, mode),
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
                            flexaudio_core::DropFailureOwner::ProcessCapture,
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

impl Drop for MacProcessBackend {
    fn drop(&mut self) {
        self.stop();
        if let Some(report) = self.shutdown.report() {
            self.receipt
                .report_unobserved(flexaudio_core::DropFailureOwner::ProcessCapture, report);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implicit_drop_reports_new_failures_and_checked_stop_suppresses_duplicates() {
        let _guard = crate::owner::DROP_FAILURE_TEST_LOCK.lock().unwrap();
        let cause = Error::Backend("injected public process Drop failure".into())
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
            let mut backend = MacProcessBackend::new(1, ProcessMode::Include);
            backend.handle = Some(thread::spawn(|| {
                Err(Error::Backend(
                    "injected public process Drop failure".into(),
                ))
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
            flexaudio_core::DropFailureOwner::ProcessCapture
        );
        assert_eq!(received[0].report.result(), Err(cause));
    }

    #[test]
    fn probe_requires_a_process_object_for_both_modes() {
        for mode in [ProcessMode::Include, ProcessMode::Exclude] {
            assert!(matches!(
                probe_process_kind(0, mode),
                Err(Error::DeviceNotFound)
            ));
        }
        assert!(
            matches!(probe_process_kind(42, ProcessMode::Include), Ok(TapKind::IncludeProcesses(ids)) if ids == vec![42])
        );
        assert!(
            matches!(probe_process_kind(42, ProcessMode::Exclude), Ok(TapKind::ExcludeProcesses(ids)) if ids == vec![42])
        );
    }

    #[test]
    fn silence_probe_defaults_on_and_can_be_disabled() {
        assert!(MacProcessBackend::new(1234, ProcessMode::Include).silence_probe);
        assert!(
            !MacProcessBackend::new(1234, ProcessMode::Include)
                .with_silence_probe(false)
                .silence_probe
        );
    }

    use flexaudio_core::raw_ring;

    #[test]
    fn start_returns_retained_probe_error_without_hardware() {
        let mut backend = MacProcessBackend::new(1234, ProcessMode::Include);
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
            let mut backend = MacProcessBackend::new(1234, ProcessMode::Include);
            // Only a completed Rust thread and in-memory ring are needed to
            // exercise the native-free early start and stop paths.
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

    /// `new` and `native_format` return valid values without panicking.
    #[test]
    fn new_and_native_format_do_not_panic() {
        let backend = MacProcessBackend::new(1234, ProcessMode::Include);
        let (rate, channels) = backend.native_format();
        assert!(rate > 0);
        assert!(channels > 0);
        assert_eq!(backend.target_pid(), 1234);
        assert_eq!(backend.mode(), ProcessMode::Include);
    }

    /// `start` -> `stop` does not panic, whether or not the target PID exists.
    /// An `Err` is allowed for a missing PID or unapproved TCC; a panic is not.
    #[test]
    fn start_then_stop_tolerates_missing_target() {
        let mut backend = MacProcessBackend::new(0xFFFF_FFFE, ProcessMode::Include);
        let (rate, channels) = backend.native_format();
        let cap = (rate as usize * channels as usize).max(1);
        let (prod, _cons) = raw_ring(cap);
        let sink = RawSink::new(prod, rate, channels);

        match backend.start(sink) {
            Ok(()) => {
                backend.stop();
                backend.stop();
            }
            Err(_e) => { /* A missing PID or unapproved TCC is allowed. */ }
        }
    }
}

#[cfg(test)]
mod repro_tests {
    use super::*;
    use flexaudio_core::raw_ring;

    #[test]
    fn regression_oversized_target_pid_is_invalid_arg() {
        // On macOS 14.4+, this must fail before any native PID translation or tap creation.
        let mut backend = MacProcessBackend::new(u32::MAX, ProcessMode::Include);
        let (producer, _consumer) = raw_ring(16);
        let result = backend.start(RawSink::new(producer, 48_000, 2));
        backend.stop();
        assert!(
            matches!(result, Err(Error::InvalidArg(_))),
            "got {result:?}"
        );
    }

    #[test]
    fn regression_stop_reports_owner_panic() {
        let mut backend = MacProcessBackend::new(1, ProcessMode::Include);
        backend.handle = Some(thread::spawn(|| panic!("injected owner failure")));
        backend.stop();
        let result = backend.stop_checked();
        assert!(result.is_err());
        assert!(
            matches!(backend.poll_event(), Some(Event::ShutdownError { error }) if matches!(error, Error::Context { context, .. } if context.operation() == Operation::Join))
        );
        assert_eq!(backend.stop_checked(), result);
        assert!(backend.poll_event().is_none());
    }
}

impl MacProcessBackend {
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
        let mut backend = Self::new(1, ProcessMode::Include);
        backend.handle = Some(handle);
        backend.shutdown.cleanup = cleanup;
        if let Some(primary) = primary {
            backend.terminal.record(primary);
        }
        backend
    }
}

#[cfg(any(test, feature = "test-support"))]
impl crate::test_support::FixtureBackend for MacProcessBackend {
    fn retained_report(&self) -> &ShutdownReport {
        self.shutdown.report().expect("shutdown report retained")
    }
    fn reject_start(&mut self) -> Result<()> {
        let cleanup = stop_owner(&self.publication, &self.stop_flag, self.handle.take());
        self.shutdown
            .retain_startup_report(ShutdownReport::new(Some(Error::DeviceNotFound), cleanup))
    }
}
