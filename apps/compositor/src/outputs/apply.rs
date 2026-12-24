//! Applies output plans on the event loop and repairs everything that depends on output
//! geometry: window placement, work areas, layer surfaces and the pointer.
use super::{OutputBackend, Plan, Topology, classify, resolve};
use crate::state::State;
use floaters_ipc::config::Diagnostic;
use std::time::Instant;

impl State {
    fn output_backend(&mut self) -> Option<&mut dyn OutputBackend> {
        if let Some(backend) = &mut self.backend {
            Some(backend)
        } else if let Some(headless) = &mut self.headless {
            Some(headless)
        } else {
            self.nested
                .as_mut()
                .map(|nested| nested as &mut dyn OutputBackend)
        }
    }

    /// Connected outputs of the active backend, with the settings they are configured to show.
    /// Only a closed lid makes them show anything else; see [`super::lid`].
    pub(crate) fn describe_outputs(&self) -> Topology {
        let mut topology = self.describe_shown_outputs();
        self.lid.describe_configured(&mut topology);
        topology
    }

    /// Connected outputs of the active backend, with the settings they show.
    fn describe_shown_outputs(&self) -> Topology {
        let outputs = if let Some(backend) = &self.backend {
            backend.describe()
        } else if let Some(headless) = &self.headless {
            headless.describe()
        } else if let Some(nested) = &self.nested {
            nested.describe()
        } else {
            Vec::new()
        };
        Topology::new(outputs)
    }

    /// Whether another session has the display device, so outputs can't change.
    pub(super) fn outputs_paused(&self) -> bool {
        self.backend.as_ref().is_some_and(|backend| !backend.active)
    }

    /// Applies `plan` through the backend, except for what a closed lid turns off, then moves
    /// windows, layers and the pointer to match.
    ///
    /// # Errors
    /// The backend's diagnostic; outputs are unchanged when it fails.
    pub(crate) fn apply_output_plan(&mut self, plan: &Plan) -> Result<(), Diagnostic> {
        let started = Instant::now();
        let before = self.describe_outputs();
        let shown = self.lid.shown(plan);
        let backend = self.output_backend().ok_or_else(|| {
            crate::config::schema::error("unsupported", "outputs", "No output backend is running")
        })?;
        backend.apply(&shown)?;
        self.lid.applied(plan, &shown);
        let lost = super::lost_connectors(&before, &self.describe_outputs());
        if !lost.is_empty() {
            // Rules for undescribed connectors are ignored, so these can't be configured until
            // a hotplug or a restart describes them again. Only an unplug during the apply
            // explains it; anything else is a backend bug.
            tracing::error!(
                ?lost,
                "connectors stopped being described while an output plan applied"
            );
        }
        tracing::info!(
            elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
            primary = plan.primary.as_deref().unwrap_or(""),
            "output plan applied"
        );
        if let Err(error) = self.sync_output_geometry() {
            tracing::warn!(?error, "repair desktop after an output change");
        }
        Ok(())
    }

    /// Brings window policy, layers and the pointer in line with the backend's output areas.
    fn sync_output_geometry(&mut self) -> anyhow::Result<()> {
        self.scene_changed();
        let areas = self.output_areas();
        let registered: Vec<_> = self.policy.outputs().collect();
        // Whatever the pointer is dragging keeps its place unless the desktop under it changed.
        let changed = registered.len() != areas.len()
            || areas
                .iter()
                .any(|(id, area)| self.policy.output_bounds(*id) != Some(*area));
        for (id, area) in &areas {
            match self.policy.output_bounds(*id) {
                Some(bounds) if bounds == *area => {}
                Some(_) => self.policy.move_output(*id, *area, *area)?,
                None => self.policy.add_output(*id, *area)?,
            }
        }
        for id in registered {
            if !areas.iter().any(|(area_id, _)| *area_id == id) {
                self.capture.output_removed(id);
                self.policy.remove_output(id)?;
            }
        }
        self.update_xdg_outputs();
        if changed {
            self.cancel_pointer_input();
        }
        self.refresh_layers()?;
        self.configure_windows();
        if let Some(position) = self.clamp_pointer_position(self.pointer_location) {
            let time = self.clock.now().as_millis();
            self.motion(position, time);
        }
        self.request_redraw();
        self.config_topology_dirty = true;
        self.mark_ipc_dirty();
        Ok(())
    }

    /// Applies the active configuration's output plan when the outputs show something else,
    /// such as after startup, a hotplug or a reverted trial. Transactions apply their own plans.
    pub(crate) fn reconcile_outputs_with(&mut self, topology: Option<Topology>) {
        let Some(config) = &self.config else {
            return;
        };
        // Taking the display device back reconciles again.
        if config.outputs_busy() || self.outputs_paused() {
            return;
        }
        let topology = topology.unwrap_or_else(|| self.describe_outputs());
        if topology.outputs.is_empty() {
            return;
        }
        let current = Plan::current(&topology, config.primary());
        let plan = resolve(&config.active().outputs, &topology)
            .and_then(|plan| classify(&current, &plan, &topology).map(|_| plan));
        let plan = match plan {
            Ok(plan) => plan,
            Err(diagnostic) => {
                if self.output_diagnostic.as_deref() != Some(diagnostic.message.as_str()) {
                    tracing::warn!(code = %diagnostic.code, field = %diagnostic.field, message = %diagnostic.message, "configured output layout can't be shown");
                    self.output_diagnostic = Some(diagnostic.message);
                }
                return;
            }
        };
        self.output_diagnostic = None;
        let wanted = self.lid.shown(&plan);
        let shown = Plan::current(&self.describe_shown_outputs(), wanted.primary.as_deref());
        if plan == current && wanted == shown {
            self.unreached_plan = None;
            return;
        }
        // Reconciliation runs several times a second, so a plan the display doesn't take is only
        // applied again once the plan or the outputs change.
        let attempt = (wanted, shown);
        if self.unreached_plan.as_ref() == Some(&attempt) {
            return;
        }
        let (wanted, _) = attempt;
        match self.apply_output_plan(&plan) {
            Ok(()) => {
                let reached =
                    Plan::current(&self.describe_shown_outputs(), wanted.primary.as_deref());
                if let Some(config) = &mut self.config {
                    config.set_primary(plan.primary.clone());
                }
                if reached != wanted {
                    tracing::warn!(
                        ?wanted,
                        ?reached,
                        "outputs don't show the plan applied to them"
                    );
                    self.unreached_plan = Some((wanted, reached));
                }
            }
            Err(diagnostic) => {
                tracing::warn!(code = %diagnostic.code, message = %diagnostic.message, "output reconciliation failed");
                self.output_diagnostic = Some(diagnostic.message);
            }
        }
    }

    /// Applies the plan of a configuration transaction and reports the result. Returns whether
    /// an output plan was processed.
    pub(crate) fn apply_requested_outputs(&mut self, now: Instant) -> bool {
        let Some((transaction, plan)) = self
            .config
            .as_mut()
            .and_then(|config| config.output_request(now))
        else {
            return false;
        };
        let result = self.apply_output_plan(&plan);
        if result.is_err()
            && let Err(error) = self.sync_output_geometry()
        {
            tracing::warn!(?error, "repair desktop after a failed output change");
        }
        // The result and the topology epoch it moved arrive in one event.
        let value = self.topology_value();
        let topology = self.describe_outputs();
        if let Some(config) = &mut self.config {
            config.update_topology(value, topology, now);
            config.output_applied(transaction, result, now);
        }
        true
    }
}
