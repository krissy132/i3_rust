//! Display power management (DPMS) driven by the `[power]` config section.
//!
//! The X server's DPMS extension tracks idle time itself (across all clients
//! and input sources), so the WM never runs an idle timer. It only translates
//! the configured policy into `DPMS` requests on startup and on every reload.
//!
//! The state machine lives here with a small backend trait so it can be
//! tested without an X server; [`crate::x11`] implements the trait with x11rb.

use i3neu_config::model::PowerConfig;

/// The server-side DPMS state read back before the first change is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DpmsState {
    /// Whether DPMS is currently enabled.
    pub enabled: bool,
    /// Standby timeout in seconds (`0` disables the stage).
    pub standby_after: u16,
    /// Suspend timeout in seconds (`0` disables the stage).
    pub suspend_after: u16,
    /// Power-off timeout in seconds (`0` disables the stage).
    pub off_after: u16,
}

/// Operations on the display server's DPMS extension.
pub trait DpmsBackend {
    /// Whether the server offers the DPMS extension.
    fn available(&mut self) -> bool;

    /// Read the current timeouts and enabled state.
    fn read_state(&mut self) -> Result<DpmsState, String>;

    /// Set the standby, suspend and power-off timeouts (seconds).
    fn set_timeouts(&mut self, standby: u16, suspend: u16, off: u16) -> Result<(), String>;

    /// Enable or disable DPMS.
    fn set_enabled(&mut self, enabled: bool) -> Result<(), String>;
}

/// Applies `[power]` changes and restores the pre-existing DPMS state when the
/// section is removed or the WM exits.
#[derive(Debug, Default)]
pub struct PowerController {
    /// Cached extension presence; `None` until first queried.
    available: Option<bool>,
    /// DPMS state captured before the WM first changed anything.
    saved: Option<DpmsState>,
    /// Whether capturing the pre-change state was already attempted. A failed
    /// read must not be retried after modifying the server, or the modified
    /// state would be mistaken for the original one.
    capture_attempted: bool,
    /// Whether the server state may differ from `saved`.
    modified: bool,
    /// Whether the "extension unavailable" warning was already logged.
    unavailable_warned: bool,
}

impl PowerController {
    /// Apply the current config's `[power]` section.
    ///
    /// `None` means the config has no `[power]` section: the server setting is
    /// left untouched, and a previously applied one is restored.
    pub fn apply<B: DpmsBackend>(&mut self, power: Option<&PowerConfig>, backend: &mut B) {
        match power {
            Some(power) => self.apply_power(power, backend),
            None => self.restore(backend, "power section removed from config"),
        }
    }

    /// Restore the original DPMS state on WM shutdown, if it was changed.
    pub fn restore_on_exit<B: DpmsBackend>(&mut self, backend: &mut B) {
        self.restore(backend, "WM shutting down");
    }

    fn is_available<B: DpmsBackend>(&mut self, backend: &mut B) -> bool {
        if let Some(available) = self.available {
            return available;
        }
        let available = backend.available();
        self.available = Some(available);
        if !available && !self.unavailable_warned {
            self.unavailable_warned = true;
            tracing::warn!(
                "the X server does not offer the DPMS extension; \
                 the [power] config section has no effect"
            );
        }
        available
    }

    fn apply_power<B: DpmsBackend>(&mut self, power: &PowerConfig, backend: &mut B) {
        if !self.is_available(backend) {
            return;
        }

        if !self.capture_attempted {
            self.capture_attempted = true;
            match backend.read_state() {
                Ok(state) => self.saved = Some(state),
                Err(err) => tracing::warn!(
                    %err,
                    "could not read the current DPMS state; it cannot be restored later"
                ),
            }
        }

        let effective = power.resolved();
        // From here on the server may have been changed partially, so a later
        // removal of the section or shutdown must attempt a restore.
        self.modified = true;

        let result = if effective.dpms {
            backend
                .set_timeouts(
                    effective.standby_after,
                    effective.suspend_after,
                    effective.off_after,
                )
                .and_then(|()| backend.set_enabled(true))
        } else {
            backend.set_enabled(false)
        };

        match result {
            Ok(()) => tracing::info!(
                dpms = effective.dpms,
                standby_after = effective.standby_after,
                suspend_after = effective.suspend_after,
                off_after = effective.off_after,
                "applied display power management settings"
            ),
            Err(err) => tracing::warn!(%err, "could not apply display power management settings"),
        }
    }

    fn restore<B: DpmsBackend>(&mut self, backend: &mut B, reason: &str) {
        if !self.modified {
            return;
        }
        let Some(saved) = self.saved else {
            // The original state could not be read before the first change;
            // there is nothing to restore, but a later re-add of the section
            // may capture the current state as its new baseline.
            self.modified = false;
            self.capture_attempted = false;
            tracing::warn!(reason, "no saved DPMS state was available to restore");
            return;
        };

        let result = backend
            .set_timeouts(saved.standby_after, saved.suspend_after, saved.off_after)
            .and_then(|()| backend.set_enabled(saved.enabled));
        match result {
            Ok(()) => {
                self.modified = false;
                self.saved = None;
                self.capture_attempted = false;
                tracing::info!(reason, "restored the previous DPMS state");
            }
            Err(err) => {
                // Keep the saved state and the modified flag so a later
                // restore attempt (reload or exit) can retry.
                tracing::warn!(%err, reason, "could not restore the previous DPMS state");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use i3neu_config::model::EffectivePower;

    #[derive(Debug)]
    struct FakeDpms {
        available: bool,
        state: DpmsState,
        calls: Vec<String>,
        read_fails: bool,
        set_fails: bool,
    }

    impl FakeDpms {
        fn new(state: DpmsState) -> Self {
            Self {
                available: true,
                state,
                calls: Vec::new(),
                read_fails: false,
                set_fails: false,
            }
        }
    }

    impl DpmsBackend for FakeDpms {
        fn available(&mut self) -> bool {
            self.calls.push("available".to_string());
            self.available
        }

        fn read_state(&mut self) -> Result<DpmsState, String> {
            self.calls.push("read".to_string());
            if self.read_fails {
                Err("read failed".to_string())
            } else {
                Ok(self.state)
            }
        }

        fn set_timeouts(&mut self, standby: u16, suspend: u16, off: u16) -> Result<(), String> {
            self.calls
                .push(format!("timeouts:{standby},{suspend},{off}"));
            if self.set_fails {
                return Err("set failed".to_string());
            }
            self.state.standby_after = standby;
            self.state.suspend_after = suspend;
            self.state.off_after = off;
            Ok(())
        }

        fn set_enabled(&mut self, enabled: bool) -> Result<(), String> {
            self.calls.push(format!("enabled:{enabled}"));
            if self.set_fails {
                return Err("set failed".to_string());
            }
            self.state.enabled = enabled;
            Ok(())
        }
    }

    const INITIAL: DpmsState = DpmsState {
        enabled: true,
        standby_after: 111,
        suspend_after: 222,
        off_after: 333,
    };

    fn default_power() -> PowerConfig {
        PowerConfig::default()
    }

    #[test]
    fn applies_timeouts_and_enables_dpms() {
        let effective = EffectivePower::default();
        let mut backend = FakeDpms::new(INITIAL);
        let mut controller = PowerController::default();

        controller.apply(Some(&default_power()), &mut backend);

        assert_eq!(backend.state.standby_after, effective.standby_after);
        assert_eq!(backend.state.suspend_after, effective.suspend_after);
        assert_eq!(backend.state.off_after, effective.off_after);
        assert!(backend.state.enabled);
        assert_eq!(
            backend.calls,
            vec!["available", "read", "timeouts:300,600,900", "enabled:true"]
        );
    }

    #[test]
    fn disabled_policy_only_disables_dpms() {
        let mut backend = FakeDpms::new(INITIAL);
        let mut controller = PowerController::default();
        let power = PowerConfig {
            dpms: Some(false),
            ..Default::default()
        };

        controller.apply(Some(&power), &mut backend);

        assert!(!backend.state.enabled);
        assert_eq!(backend.state.standby_after, 111);
        assert_eq!(backend.calls, vec!["available", "read", "enabled:false"]);
    }

    #[test]
    fn zero_timeouts_are_passed_through() {
        let mut backend = FakeDpms::new(INITIAL);
        let mut controller = PowerController::default();
        let power = PowerConfig {
            dpms: Some(true),
            standby_after: Some(0),
            suspend_after: Some(0),
            off_after: Some(0),
        };

        controller.apply(Some(&power), &mut backend);

        assert_eq!(
            backend.calls,
            vec!["available", "read", "timeouts:0,0,0", "enabled:true"]
        );
    }

    #[test]
    fn missing_section_leaves_server_state_untouched() {
        let mut backend = FakeDpms::new(INITIAL);
        let mut controller = PowerController::default();

        controller.apply(None, &mut backend);

        assert!(backend.calls.is_empty());
        assert_eq!(backend.state, INITIAL);
    }

    #[test]
    fn missing_extension_is_a_no_op_after_one_query() {
        let mut backend = FakeDpms::new(INITIAL);
        backend.available = false;
        let mut controller = PowerController::default();

        controller.apply(Some(&default_power()), &mut backend);
        controller.apply(Some(&default_power()), &mut backend);

        assert_eq!(backend.calls, vec!["available"]);
        assert_eq!(backend.state, INITIAL);
    }

    #[test]
    fn read_failure_still_applies_policy() {
        let mut backend = FakeDpms::new(INITIAL);
        backend.read_fails = true;
        let mut controller = PowerController::default();

        controller.apply(Some(&default_power()), &mut backend);

        assert!(backend.state.enabled);
        assert_eq!(backend.state.standby_after, 300);
    }

    #[test]
    fn removal_restores_previous_state() {
        let mut backend = FakeDpms::new(INITIAL);
        let mut controller = PowerController::default();

        controller.apply(Some(&default_power()), &mut backend);
        controller.apply(None, &mut backend);

        assert_eq!(backend.state, INITIAL);
        assert_eq!(
            backend.calls.last().map(String::as_str),
            Some("enabled:true")
        );
    }

    #[test]
    fn exit_restores_only_when_modified() {
        let mut backend = FakeDpms::new(INITIAL);
        let mut controller = PowerController::default();
        controller.restore_on_exit(&mut backend);
        assert!(backend.calls.is_empty());

        controller.apply(Some(&default_power()), &mut backend);
        controller.restore_on_exit(&mut backend);
        assert_eq!(backend.state, INITIAL);

        let calls_after_restore = backend.calls.len();
        controller.restore_on_exit(&mut backend);
        assert_eq!(backend.calls.len(), calls_after_restore);
    }

    #[test]
    fn failed_read_is_not_retried_and_captured_from_the_modified_state() {
        let mut backend = FakeDpms::new(INITIAL);
        backend.read_fails = true;
        let mut controller = PowerController::default();

        controller.apply(Some(&default_power()), &mut backend);
        // The server was modified even though the original state was unknown.
        backend.read_fails = false;
        controller.apply(Some(&default_power()), &mut backend);

        assert_eq!(
            backend.calls.iter().filter(|call| *call == "read").count(),
            1,
            "a failed read must not be repeated after modifying the server"
        );

        controller.restore_on_exit(&mut backend);
        // No original state was captured, so no bogus "restore" is issued.
        assert_eq!(
            backend.calls.iter().filter(|call| *call == "read").count(),
            1
        );
    }

    #[test]
    fn failed_restore_is_retried_on_exit() {
        let mut backend = FakeDpms::new(INITIAL);
        let mut controller = PowerController::default();

        controller.apply(Some(&default_power()), &mut backend);
        backend.set_fails = true;
        controller.apply(None, &mut backend);
        assert!(backend.state.enabled);
        assert_ne!(backend.state, INITIAL);

        backend.set_fails = false;
        controller.restore_on_exit(&mut backend);
        assert_eq!(backend.state, INITIAL);
    }

    #[test]
    fn errors_are_tolerated_and_restore_is_attempted() {
        let mut backend = FakeDpms::new(INITIAL);
        backend.set_fails = true;
        let mut controller = PowerController::default();

        controller.apply(Some(&default_power()), &mut backend);
        controller.restore_on_exit(&mut backend);

        assert_eq!(backend.state, INITIAL);
        assert_eq!(
            backend.calls,
            vec![
                "available",
                "read",
                "timeouts:300,600,900",
                "timeouts:111,222,333"
            ]
        );
    }
}
