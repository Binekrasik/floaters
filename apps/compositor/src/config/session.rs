//! Runs the coordinator on the compositor event loop.
use super::{Coordinator, supervisor};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

impl crate::state::State {
    pub(crate) fn start_configuration(
        &mut self,
        options: &crate::cli::Options,
    ) -> anyhow::Result<()> {
        let (wake, wake_source) = smithay::reexports::calloop::ping::make_ping()?;
        self.handle
            .insert_source(wake_source, |(), (), state| {
                state.config_poll_due = true;
            })
            .map_err(|e| e.error)?;
        self.config = Some(Coordinator::start(
            options,
            &self.cursor_theme.settings,
            Some(wake),
        )?);
        let active = self
            .config
            .as_ref()
            .expect("configuration initialized")
            .active();
        let (animations, keyboard) = (active.animations.clone(), active.keyboard.clone());
        self.stylus.acceleration = active.stylus.acceleration;
        self.animations.configure(animations);
        self.apply_keyboard(&keyboard);
        self.handle
            .insert_source(
                smithay::reexports::calloop::timer::Timer::from_duration(Duration::from_millis(8)),
                |_, (), state| {
                    state.config_poll_due = true;
                    let delay = state
                        .config
                        .as_ref()
                        .map_or(Duration::from_millis(250), Coordinator::next_poll_delay);
                    smithay::reexports::calloop::timer::TimeoutAction::ToDuration(delay)
                },
            )
            .map_err(|e| e.error)?;
        self.config_topology_dirty = true;
        self.poll_configuration();
        Ok(())
    }
    /// Arms a short 8 ms poll timer whenever configuration has active work (transactions, leases
    /// or trials) while the idle heartbeat timer may be sleeping for 250 ms.
    fn arm_config_fast_timer(&mut self) {
        let active = self
            .config
            .as_ref()
            .is_some_and(Coordinator::has_active_work);
        if !active || self.config_fast_timer.is_some() {
            return;
        }
        if let Ok(token) = self.handle.insert_source(
            smithay::reexports::calloop::timer::Timer::from_duration(Duration::from_millis(8)),
            |_, (), state| {
                state.config_poll_due = true;
                if state
                    .config
                    .as_ref()
                    .is_some_and(Coordinator::has_active_work)
                {
                    smithay::reexports::calloop::timer::TimeoutAction::ToDuration(
                        Duration::from_millis(8),
                    )
                } else {
                    state.config_fast_timer = None;
                    smithay::reexports::calloop::timer::TimeoutAction::Drop
                }
            },
        ) {
            self.config_fast_timer = Some(token);
        }
    }
    /// Runs [`Self::poll_configuration`] only when a worker wakeup, timer, IPC or output
    /// change marked it due, avoiding per-input-event JSON serialization at 2000-8000 Hz.
    pub(crate) fn poll_configuration_if_due(&mut self) {
        if std::mem::take(&mut self.config_poll_due) {
            self.poll_configuration();
        }
    }
    /// Session outputs and seat activity, as `config.get` reports them.
    pub(crate) fn topology_value(&self) -> Value {
        let native = self.backend.as_ref().map(|backend| {
            backend.outputs.iter().map(|output| json!({
            "identity":{"connector":output.output.name(),"make":null,"model":null,"serial":null},
            "identity_source":"connector_fallback","session_output":output.id.0,
        })).collect::<Vec<_>>()
        });
        json!({"active":self.backend.as_ref().map_or_else(||self.nested.as_ref().is_none_or(|nested|nested.window.has_focus()),|b|b.active),"native":native,"outputs":self.output_areas().into_iter().map(|(id,rect)|json!({"session_output":id.0,"geometry":[rect.x(),rect.y(),i64::from(rect.width()),i64::from(rect.height())]})).collect::<Vec<_>>()})
    }
    pub(crate) fn poll_configuration(&mut self) {
        if supervisor::progress()
            && let Some(config) = &mut self.config
        {
            config.request_stall_recovery();
        }
        let topology_dirty = std::mem::take(&mut self.config_topology_dirty);
        let now = Instant::now();
        let mut described = if topology_dirty {
            let outputs = self.topology_value();
            let described = self.describe_outputs();
            if let Some(config) = &mut self.config {
                if config.outputs != outputs {
                    config.available_modes = self.backend.as_ref().map_or_else(
                        || json!([]),
                        |backend| {
                            json!(
                                backend
                                    .outputs
                                    .iter()
                                    .map(|output| json!({"connector":output.output.name(),"modes":output.configuration_modes}))
                                    .collect::<Vec<_>>()
                            )
                        },
                    );
                }
                config.update_topology(outputs, described.clone(), now);
            }
            Some(described)
        } else {
            None
        };
        let Some(config) = &mut self.config else {
            return;
        };
        let previous = config.generation();
        let previous_events = config.event_sequence();
        config.poll(now);
        let applied_outputs = self.apply_requested_outputs(now);
        if applied_outputs {
            described = None;
        }
        self.sync_confirm_card(now);
        let Some(config) = &mut self.config else {
            return;
        };
        let generation_changed = previous != config.generation();
        let events_changed = previous_events != config.event_sequence();
        if generation_changed {
            let settings = config.active().clone();
            self.stylus.acceleration = settings.stylus.acceleration;
            self.animations.configure(settings.animations.clone());
            self.apply_keyboard(&settings.keyboard);
            for managed in self.windows.values_mut() {
                managed.decoration.configure(settings.decorations.clone());
            }
            self.configure_windows();
            for (id, _) in self.output_areas() {
                self.request_output_redraw(id);
            }
        }
        if topology_dirty || generation_changed || applied_outputs {
            self.reconcile_outputs_with(described);
        }
        if generation_changed || events_changed {
            self.mark_ipc_dirty();
        }
        self.arm_config_fast_timer();
    }
}
