//! The microphone permission gate (design §1.2). Every mic start goes through
//! `apply_mic_intent`. The gate writes settings, so its callers must never
//! overlap the other settings writers. They run on the event loop task, or in
//! the boot `reconcile` before the loop starts (see the single-writer note in
//! `main.rs`).

use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};

use chronicle_audio::{AudioPipeline, MicToggleOutcome};
use chronicle_ipc::MicState;

use crate::ipc_handler::map_outcome;
use crate::limited_log::LimitedLog;
use crate::permissions::PermissionRead;
use crate::settings;

/// The two pipeline calls the gate makes, so tests can use a fake.
pub(crate) trait MicControl {
    fn set_microphone_enabled(&self, enabled: bool) -> MicToggleOutcome;
    fn drop_microphone(&self) -> MicToggleOutcome;
}

impl MicControl for AudioPipeline {
    fn set_microphone_enabled(&self, enabled: bool) -> MicToggleOutcome {
        AudioPipeline::set_microphone_enabled(self, enabled)
    }

    fn drop_microphone(&self) -> MicToggleOutcome {
        AudioPipeline::drop_microphone(self)
    }
}

/// One gate decision: the IPC reply, and the value `Status` stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GateOutcome {
    reply: MicState,
    status: MicState,
}

impl GateOutcome {
    fn same(state: MicState) -> Self {
        Self {
            reply: state,
            status: state,
        }
    }
}

/// Why the gate runs. It matters only when no input device is connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MicCause {
    /// A user's toggle from any state but `NoDevice`. The reply says there is no
    /// device, so the saved intent is cleared.
    UserToggle,
    /// A saved setting being applied, or a user's toggle from `NoDevice`. The mic
    /// was already saved on, so the setting survives.
    SavedSetting,
}

/// Limits the refusal line, which a tick repeats while the cleared mic setting
/// can't be saved (ADR-029).
static REFUSAL: LimitedLog = LimitedLog::new(module_path!());

/// Apply `wanted` under a fresh permission read. `permission` runs only for a
/// start, so a stop never spawns the helper.
fn apply_mic_intent(
    refusal: &LimitedLog,
    audio: &impl MicControl,
    base_dir: &Path,
    wanted: bool,
    cause: MicCause,
    permission: impl FnOnce() -> PermissionRead,
) -> GateOutcome {
    if !wanted {
        // Every stop drops the engine, so the next allowed start builds a new
        // one (design §1.1).
        return GateOutcome::same(map_outcome(audio.drop_microphone()));
    }
    match permission() {
        PermissionRead::Authorized => {
            refusal.recovered(format_args!("mic gate: allows a start again"));
            let state = map_outcome(audio.set_microphone_enabled(true));
            if state == MicState::NoDevice && cause == MicCause::UserToggle {
                settings::write_mic_setting(base_dir, false);
                return GateOutcome {
                    reply: MicState::NoDevice,
                    status: MicState::Off,
                };
            }
            GateOutcome::same(state)
        }
        read => {
            let _ = audio.drop_microphone();
            // Architectural Decision 11: a failed read is not a permission
            // event, so only a real refusal clears the intent (AD 10). The
            // helper's own limited line covers an unavailable read. A real
            // refusal repeats each tick while the cleared setting can't be
            // saved (ADR-029).
            if read == PermissionRead::Unavailable {
                log::debug!("mic gate: refused start, permission={read:?}");
            } else {
                settings::write_mic_setting(base_dir, false);
                refusal.failed(
                    log::Level::Info,
                    format_args!("mic gate: refused start, permission={read:?}"),
                );
            }
            GateOutcome {
                reply: MicState::PermissionDenied,
                status: MicState::Off,
            }
        }
    }
}

/// Apply a user's toggle, store the `Status` value and return the reply. The
/// caller must save `wanted` first, and must run on the event loop task.
pub(crate) fn toggle_mic(
    audio: &impl MicControl,
    base_dir: &Path,
    wanted: bool,
    mic_state: &AtomicU8,
    permission: impl FnOnce() -> PermissionRead,
) -> MicState {
    // `NoDevice` means the mic was already saved on. The user can click before
    // the UI has seen that, so the click must not clear the setting.
    let cause = match MicState::from_u8(mic_state.load(Ordering::Acquire)) {
        MicState::NoDevice => MicCause::SavedSetting,
        _ => MicCause::UserToggle,
    };
    let outcome = apply_mic_intent(&REFUSAL, audio, base_dir, wanted, cause, permission);
    mic_state.store(outcome.status as u8, Ordering::Release);
    outcome.reply
}

/// Re-apply the gate to the saved intent, then store the `Status` value. With
/// `capture_running` false it never starts the engine. Callers must run on the
/// event loop task, or in the boot `reconcile` before the loop starts (design
/// §1.2).
///
/// A periodic caller must call this on every read other than `Authorized`,
/// except an `Unavailable` read while `mic_state` is `error` or `no_device`,
/// which would turn that state into `off`. A caller that already holds a read
/// passes it as `|| read`.
pub(crate) fn reapply_mic_gate(
    audio: &impl MicControl,
    base_dir: &Path,
    permission: impl FnOnce() -> PermissionRead,
    capture_running: bool,
    mic_state: &AtomicU8,
) -> MicState {
    let intent = settings::read_mic_setting(base_dir);
    let cause = MicCause::SavedSetting;
    let outcome = if capture_running {
        apply_mic_intent(&REFUSAL, audio, base_dir, intent, cause, permission)
    } else if !intent {
        apply_mic_intent(&REFUSAL, audio, base_dir, false, cause, permission)
    } else {
        // Capture is stopped, so an Authorized read becomes a plain stop.
        // Any other read still goes through the refusal path.
        match permission() {
            PermissionRead::Authorized => {
                apply_mic_intent(&REFUSAL, audio, base_dir, false, cause, || {
                    PermissionRead::Authorized
                })
            }
            read => apply_mic_intent(&REFUSAL, audio, base_dir, true, cause, || read),
        }
    };
    mic_state.store(outcome.status as u8, Ordering::Release);
    outcome.status
}

/// Turn the mic off and store the `Status` value. The saved setting stays.
pub(crate) fn mic_off(audio: &impl MicControl, mic_state: &AtomicU8) {
    let state = map_outcome(audio.set_microphone_enabled(false));
    mic_state.store(state as u8, Ordering::Release);
    #[expect(clippy::disallowed_macros, reason = "once per capture stop")]
    {
        log::info!("stop: disabled mic, result={state:?}");
    }
}

/// Turn the mic off, then run `capture_stop`. The capture stop can wait many
/// seconds, and the mic must not record through it.
pub(crate) async fn mic_off_then<T>(
    audio: &impl MicControl,
    mic_state: &AtomicU8,
    capture_stop: impl Future<Output = T>,
) -> T {
    mic_off(audio, mic_state);
    capture_stop.await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn a_lasting_refusal_logs_once_then_its_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let audio = FakeMic::new();
        let limit = LimitedLog::new(module_path!());
        let log = crate::test_log::start();
        for _ in 0..200 {
            apply_mic_intent(
                &limit,
                &audio,
                dir.path(),
                true,
                MicCause::SavedSetting,
                || PermissionRead::Denied,
            );
            apply_mic_intent(
                &limit,
                &audio,
                dir.path(),
                false,
                MicCause::UserToggle,
                || PermissionRead::Authorized,
            );
        }
        apply_mic_intent(
            &limit,
            &audio,
            dir.path(),
            true,
            MicCause::SavedSetting,
            || PermissionRead::Authorized,
        );
        let lines = log.take();
        let refusals =
            crate::test_log::matching(&lines, log::Level::Info, "mic gate: refused start");
        assert_eq!(refusals.len(), 1, "{lines:#?}");
        assert_eq!(
            refusals[0].text,
            "mic gate: refused start, permission=Denied"
        );
        let allowed =
            crate::test_log::matching(&lines, log::Level::Info, "mic gate: allows a start");
        assert_eq!(allowed.len(), 1, "{lines:#?}");
        assert_eq!(
            allowed[0].text,
            "mic gate: allows a start again after 200 failures"
        );
        crate::test_log::assert_no_path(&lines);
    }

    #[test]
    fn an_unavailable_read_does_not_log_a_refusal_at_info() {
        let dir = tempfile::tempdir().unwrap();
        let audio = FakeMic::new();
        let log = crate::test_log::start();
        for _ in 0..200 {
            apply_mic_intent(
                &LimitedLog::new(module_path!()),
                &audio,
                dir.path(),
                true,
                MicCause::SavedSetting,
                || PermissionRead::Unavailable,
            );
        }
        apply_mic_intent(
            &LimitedLog::new(module_path!()),
            &audio,
            dir.path(),
            true,
            MicCause::SavedSetting,
            || PermissionRead::Denied,
        );
        let lines = log.take();
        let infos = crate::test_log::matching(&lines, log::Level::Info, "mic gate: refused start");
        assert_eq!(infos.len(), 1, "{lines:#?}");
        assert_eq!(infos[0].text, "mic gate: refused start, permission=Denied");
        assert_eq!(
            crate::test_log::matching(&lines, log::Level::Debug, "mic gate: refused start").len(),
            200
        );
        crate::test_log::assert_no_path(&lines);
    }

    /// Records each call. Answers an enable with `start`, and a stop or a
    /// drop with `stop`.
    struct FakeMic {
        calls: RefCell<Vec<&'static str>>,
        start: MicToggleOutcome,
        stop: MicToggleOutcome,
    }

    impl FakeMic {
        fn new() -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                start: MicToggleOutcome::Enabled,
                stop: MicToggleOutcome::Disabled,
            }
        }
    }

    impl MicControl for FakeMic {
        fn set_microphone_enabled(&self, enabled: bool) -> MicToggleOutcome {
            self.calls
                .borrow_mut()
                .push(if enabled { "start" } else { "stop" });
            if enabled {
                self.start.clone()
            } else {
                self.stop.clone()
            }
        }

        fn drop_microphone(&self) -> MicToggleOutcome {
            self.calls.borrow_mut().push("drop");
            self.stop.clone()
        }
    }

    fn intent_on() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        settings::write_mic_setting(dir.path(), true);
        dir
    }

    #[tokio::test]
    async fn the_mic_is_off_before_the_stop_runs() {
        let mic = FakeMic::new();
        let atom = AtomicU8::new(MicState::On as u8);
        let seen = mic_off_then(&mic, &atom, async {
            mic.calls.borrow_mut().push("capture stop");
            MicState::from_u8(atom.load(Ordering::Acquire))
        })
        .await;
        assert_eq!(*mic.calls.borrow(), vec!["stop", "capture stop"]);
        assert_eq!(seen, MicState::Off, "Status reads off during the stop");
    }

    #[tokio::test]
    async fn a_failed_mic_off_still_runs_the_capture_stop() {
        let mut mic = FakeMic::new();
        mic.stop = MicToggleOutcome::Failed { reason: "x".into() };
        let atom = AtomicU8::new(MicState::On as u8);
        let ran = mic_off_then(&mic, &atom, async { true }).await;
        assert!(ran);
        assert_eq!(
            MicState::from_u8(atom.load(Ordering::Acquire)),
            MicState::Error
        );
    }

    #[test]
    fn stop_never_reads_permission() {
        let dir = intent_on();
        let mic = FakeMic::new();
        let out = apply_mic_intent(
            &LimitedLog::new(module_path!()),
            &mic,
            dir.path(),
            false,
            MicCause::UserToggle,
            || panic!("read on a stop"),
        );
        assert_eq!(out, GateOutcome::same(MicState::Off));
        assert_eq!(*mic.calls.borrow(), vec!["drop"]);
    }

    #[test]
    fn failed_stop_is_error_under_every_permission() {
        // The stop path never reads, so no permission can turn a failed stop
        // into permission_denied.
        for read in [
            PermissionRead::Authorized,
            PermissionRead::NotDetermined,
            PermissionRead::Denied,
            PermissionRead::Restricted,
            PermissionRead::Unavailable,
        ] {
            let dir = intent_on();
            let mut mic = FakeMic::new();
            mic.stop = MicToggleOutcome::Failed { reason: "x".into() };
            let out = apply_mic_intent(
                &LimitedLog::new(module_path!()),
                &mic,
                dir.path(),
                false,
                MicCause::UserToggle,
                || -> PermissionRead { panic!("read on a stop ({read:?})") },
            );
            assert_eq!(out, GateOutcome::same(MicState::Error), "{read:?}");
        }
    }

    #[test]
    fn authorized_start_reports_on() {
        let dir = intent_on();
        let mic = FakeMic::new();
        let out = apply_mic_intent(
            &LimitedLog::new(module_path!()),
            &mic,
            dir.path(),
            true,
            MicCause::UserToggle,
            || PermissionRead::Authorized,
        );
        assert_eq!(out, GateOutcome::same(MicState::On));
        assert_eq!(*mic.calls.borrow(), vec!["start"]);
        assert!(settings::read_mic_setting(dir.path()));
    }

    #[test]
    fn authorized_start_failure_reports_error() {
        for cause in [MicCause::UserToggle, MicCause::SavedSetting] {
            let dir = intent_on();
            let mut mic = FakeMic::new();
            mic.start = MicToggleOutcome::Failed { reason: "x".into() };
            let out = apply_mic_intent(
                &LimitedLog::new(module_path!()),
                &mic,
                dir.path(),
                true,
                cause,
                || PermissionRead::Authorized,
            );
            assert_eq!(out, GateOutcome::same(MicState::Error), "{cause:?}");
            assert!(
                settings::read_mic_setting(dir.path()),
                "a failed start is not a permission event, so intent stays ({cause:?})"
            );
        }
    }

    #[test]
    fn a_toggle_with_no_device_clears_intent_so_a_later_start_stays_off() {
        let dir = intent_on();
        let mut mic = FakeMic::new();
        mic.start = MicToggleOutcome::NoDevice;
        let out = apply_mic_intent(
            &LimitedLog::new(module_path!()),
            &mic,
            dir.path(),
            true,
            MicCause::UserToggle,
            || PermissionRead::Authorized,
        );
        assert_eq!(
            out,
            GateOutcome {
                reply: MicState::NoDevice,
                status: MicState::Off
            }
        );
        assert!(!settings::read_mic_setting(dir.path()));

        mic.start = MicToggleOutcome::Enabled;
        let atom = AtomicU8::new(MicState::Off as u8);
        let s = reapply_mic_gate(&mic, dir.path(), || PermissionRead::Authorized, true, &atom);
        assert_eq!(s, MicState::Off);
        assert_eq!(*mic.calls.borrow(), vec!["start", "drop"]);
    }

    #[test]
    fn a_saved_start_with_no_device_keeps_intent_until_an_off() {
        let dir = intent_on();
        let mut mic = FakeMic::new();
        mic.start = MicToggleOutcome::NoDevice;
        let atom = AtomicU8::new(MicState::Off as u8);
        let s = reapply_mic_gate(&mic, dir.path(), || PermissionRead::Authorized, true, &atom);
        assert_eq!(s, MicState::NoDevice);
        assert_eq!(atom.load(Ordering::Acquire), MicState::NoDevice as u8);
        assert!(settings::read_mic_setting(dir.path()));

        // The mic command arm saves the off before it calls the gate.
        settings::write_mic_setting(dir.path(), false);
        let out = apply_mic_intent(
            &LimitedLog::new(module_path!()),
            &mic,
            dir.path(),
            false,
            MicCause::UserToggle,
            || panic!("read on a stop"),
        );
        assert_eq!(out, GateOutcome::same(MicState::Off));
        assert!(!settings::read_mic_setting(dir.path()));
    }

    /// Runs one toggle the way the mic command arm does: save, then apply.
    /// Returns the reply, the stored state and the saved setting.
    fn toggle(
        mic: &FakeMic,
        dir: &tempfile::TempDir,
        wanted: bool,
        atom: &AtomicU8,
        read: PermissionRead,
    ) -> (MicState, MicState, bool) {
        settings::write_mic_setting(dir.path(), wanted);
        let reply = toggle_mic(mic, dir.path(), wanted, atom, || read);
        (
            reply,
            MicState::from_u8(atom.load(Ordering::Acquire)),
            settings::read_mic_setting(dir.path()),
        )
    }

    #[test]
    fn a_turn_on_with_an_unreadable_settings_file_still_turns_the_mic_on() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings");
        std::fs::write(&file, "mic_enabled=false\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        let atom = AtomicU8::new(MicState::Off as u8);
        let (reply, stored, saved) = toggle(
            &FakeMic::new(),
            &dir,
            true,
            &atom,
            PermissionRead::Authorized,
        );
        let tick_drops_it = crate::permission_gate::mic_tick_calls_gate(
            PermissionRead::Authorized,
            stored,
            saved,
            true,
        );
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!((reply, stored), (MicState::On, MicState::On));
        assert!(!saved, "the unreadable file reads as off");
        assert!(!tick_drops_it, "the permission tick leaves an on mic alone");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "mic_enabled=false\n"
        );
    }

    fn no_device_mic() -> FakeMic {
        let mut mic = FakeMic::new();
        mic.start = MicToggleOutcome::NoDevice;
        mic
    }

    #[test]
    fn a_turn_on_while_status_says_no_device_keeps_intent() {
        let dir = intent_on();
        let atom = AtomicU8::new(MicState::NoDevice as u8);
        let mic = no_device_mic();
        assert_eq!(
            toggle(&mic, &dir, true, &atom, PermissionRead::Authorized),
            (MicState::NoDevice, MicState::NoDevice, true)
        );
    }

    #[test]
    fn a_turn_on_with_no_device_clears_intent_in_every_other_state() {
        for state in [MicState::Off, MicState::Error, MicState::On] {
            let dir = intent_on();
            let atom = AtomicU8::new(state as u8);
            assert_eq!(
                toggle(
                    &no_device_mic(),
                    &dir,
                    true,
                    &atom,
                    PermissionRead::Authorized
                ),
                (MicState::NoDevice, MicState::Off, false),
                "{state:?}"
            );
        }
    }

    #[test]
    fn a_refused_turn_on_clears_intent_even_from_no_device() {
        let dir = intent_on();
        let atom = AtomicU8::new(MicState::NoDevice as u8);
        assert_eq!(
            toggle(&no_device_mic(), &dir, true, &atom, PermissionRead::Denied),
            (MicState::PermissionDenied, MicState::Off, false)
        );
    }

    #[test]
    fn a_turn_on_from_no_device_starts_once_a_device_is_present() {
        let dir = intent_on();
        let atom = AtomicU8::new(MicState::NoDevice as u8);
        assert_eq!(
            toggle(
                &FakeMic::new(),
                &dir,
                true,
                &atom,
                PermissionRead::Authorized
            ),
            (MicState::On, MicState::On, true)
        );
    }

    #[test]
    fn an_off_from_no_device_lets_the_next_turn_on_clear_intent() {
        let dir = intent_on();
        let atom = AtomicU8::new(MicState::NoDevice as u8);
        let mic = no_device_mic();
        assert_eq!(
            toggle(&mic, &dir, false, &atom, PermissionRead::Authorized),
            (MicState::Off, MicState::Off, false)
        );
        assert_eq!(
            toggle(&mic, &dir, true, &atom, PermissionRead::Authorized),
            (MicState::NoDevice, MicState::Off, false)
        );
    }

    #[test]
    fn a_missing_grant_wins_over_a_missing_device() {
        let dir = intent_on();
        let mut mic = FakeMic::new();
        mic.start = MicToggleOutcome::NoDevice;
        let out = apply_mic_intent(
            &LimitedLog::new(module_path!()),
            &mic,
            dir.path(),
            true,
            MicCause::SavedSetting,
            || PermissionRead::Denied,
        );
        assert_eq!(out.reply, MicState::PermissionDenied);
        assert_eq!(*mic.calls.borrow(), vec!["drop"]);
        assert!(!settings::read_mic_setting(dir.path()));
    }

    #[test]
    fn missing_grant_drops_the_engine_and_clears_intent() {
        for read in [
            PermissionRead::NotDetermined,
            PermissionRead::Denied,
            PermissionRead::Restricted,
        ] {
            let dir = intent_on();
            let mic = FakeMic::new();
            let out = apply_mic_intent(
                &LimitedLog::new(module_path!()),
                &mic,
                dir.path(),
                true,
                MicCause::UserToggle,
                || read,
            );
            assert_eq!(
                out,
                GateOutcome {
                    reply: MicState::PermissionDenied,
                    status: MicState::Off
                },
                "{read:?}"
            );
            assert_eq!(*mic.calls.borrow(), vec!["drop"], "{read:?}");
            assert!(
                !settings::read_mic_setting(dir.path()),
                "{read:?} must clear intent"
            );
        }
    }

    #[test]
    fn unavailable_read_drops_the_engine_and_keeps_intent() {
        let dir = intent_on();
        let mic = FakeMic::new();
        let out = apply_mic_intent(
            &LimitedLog::new(module_path!()),
            &mic,
            dir.path(),
            true,
            MicCause::UserToggle,
            || PermissionRead::Unavailable,
        );
        assert_eq!(
            out,
            GateOutcome {
                reply: MicState::PermissionDenied,
                status: MicState::Off
            }
        );
        assert_eq!(*mic.calls.borrow(), vec!["drop"]);
        assert!(
            settings::read_mic_setting(dir.path()),
            "Unavailable must keep intent"
        );
    }

    #[test]
    fn unavailable_read_after_an_authorized_start_stops_the_mic() {
        // The in-process read would still say Authorized here. The gate never
        // sees it: the failed helper read alone decides (design N9).
        let dir = intent_on();
        let mic = FakeMic::new();
        apply_mic_intent(
            &LimitedLog::new(module_path!()),
            &mic,
            dir.path(),
            true,
            MicCause::UserToggle,
            || PermissionRead::Authorized,
        );
        let out = apply_mic_intent(
            &LimitedLog::new(module_path!()),
            &mic,
            dir.path(),
            true,
            MicCause::UserToggle,
            || PermissionRead::Unavailable,
        );
        assert_eq!(out.status, MicState::Off);
        assert_eq!(*mic.calls.borrow(), vec!["start", "drop"]);
    }

    #[test]
    fn reapply_starts_for_saved_intent_and_stores_status() {
        let dir = intent_on();
        let mic = FakeMic::new();
        let atom = AtomicU8::new(MicState::Off as u8);
        let s = reapply_mic_gate(&mic, dir.path(), || PermissionRead::Authorized, true, &atom);
        assert_eq!(s, MicState::On);
        assert_eq!(atom.load(Ordering::Acquire), MicState::On as u8);
        assert!(
            settings::read_mic_setting(dir.path()),
            "reapply must not write intent on a start"
        );
    }

    #[test]
    fn reapply_never_starts_when_capture_is_not_running() {
        let dir = intent_on();
        let mic = FakeMic::new();
        let atom = AtomicU8::new(MicState::On as u8);
        let s = reapply_mic_gate(
            &mic,
            dir.path(),
            || PermissionRead::Authorized,
            false,
            &atom,
        );
        assert_eq!(s, MicState::Off);
        assert_eq!(atom.load(Ordering::Acquire), MicState::Off as u8);
        assert_eq!(*mic.calls.borrow(), vec!["drop"]);
        assert!(
            settings::read_mic_setting(dir.path()),
            "a not-running stop keeps intent"
        );
    }

    #[test]
    fn reapply_with_capture_stopped_and_unavailable_keeps_intent() {
        let dir = intent_on();
        let mic = FakeMic::new();
        let atom = AtomicU8::new(MicState::On as u8);
        let s = reapply_mic_gate(
            &mic,
            dir.path(),
            || PermissionRead::Unavailable,
            false,
            &atom,
        );
        assert_eq!(s, MicState::Off);
        assert_eq!(*mic.calls.borrow(), vec!["drop"]);
        assert!(
            settings::read_mic_setting(dir.path()),
            "Unavailable keeps intent"
        );
    }

    #[test]
    fn reapply_on_a_revoke_stops_and_clears_intent() {
        let dir = intent_on();
        let mic = FakeMic::new();
        let atom = AtomicU8::new(MicState::On as u8);
        let s = reapply_mic_gate(&mic, dir.path(), || PermissionRead::Denied, true, &atom);
        assert_eq!(s, MicState::Off);
        assert_eq!(atom.load(Ordering::Acquire), MicState::Off as u8);
        assert!(!settings::read_mic_setting(dir.path()));
    }

    #[test]
    fn reapply_clears_intent_when_the_engine_is_already_off() {
        // An earlier Unavailable read stopped the engine and kept the intent.
        // A later Denied read must still clear it (Architectural Decision 10).
        let dir = intent_on();
        let mic = FakeMic::new();
        let atom = AtomicU8::new(MicState::Off as u8);
        let s = reapply_mic_gate(&mic, dir.path(), || PermissionRead::Denied, true, &atom);
        assert_eq!(s, MicState::Off);
        assert_eq!(*mic.calls.borrow(), vec!["drop"]);
        assert!(!settings::read_mic_setting(dir.path()));
    }

    #[test]
    fn reapply_clears_intent_while_capture_is_stopped() {
        let dir = intent_on();
        let mic = FakeMic::new();
        let atom = AtomicU8::new(MicState::Off as u8);
        let s = reapply_mic_gate(
            &mic,
            dir.path(),
            || PermissionRead::Restricted,
            false,
            &atom,
        );
        assert_eq!(s, MicState::Off);
        assert_eq!(*mic.calls.borrow(), vec!["drop"]);
        assert!(!settings::read_mic_setting(dir.path()));
    }

    #[test]
    fn reapply_skips_the_read_for_intent_off() {
        let dir = tempfile::tempdir().unwrap();
        let mic = FakeMic::new();
        let atom = AtomicU8::new(MicState::On as u8);
        let s = reapply_mic_gate(
            &mic,
            dir.path(),
            || panic!("read with intent off"),
            true,
            &atom,
        );
        assert_eq!(s, MicState::Off);
        assert_eq!(atom.load(Ordering::Acquire), MicState::Off as u8);
        assert_eq!(*mic.calls.borrow(), vec!["drop"]);
    }

    #[test]
    fn reapply_skips_the_read_for_intent_off_while_capture_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let mic = FakeMic::new();
        let atom = AtomicU8::new(MicState::Off as u8);
        let s = reapply_mic_gate(
            &mic,
            dir.path(),
            || panic!("read with intent off"),
            false,
            &atom,
        );
        assert_eq!(s, MicState::Off);
        assert_eq!(*mic.calls.borrow(), vec!["drop"]);
    }

    #[test]
    fn reapply_with_intent_off_stops() {
        let dir = tempfile::tempdir().unwrap();
        let mic = FakeMic::new();
        let atom = AtomicU8::new(MicState::Off as u8);
        let s = reapply_mic_gate(&mic, dir.path(), || PermissionRead::Authorized, true, &atom);
        assert_eq!(s, MicState::Off);
        assert_eq!(*mic.calls.borrow(), vec!["drop"]);
    }
}
