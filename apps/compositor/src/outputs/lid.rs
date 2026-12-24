//! Turns a laptop's own screen off while its lid is closed.
//!
//! The lid changes what the outputs show, not what they are configured to show. A closed lid
//! filters the applied plan on its way to the backend, and [`State::describe_outputs`] reports
//! the outputs it changed as configured. So opening the lid restores the layout, and saving
//! display settings with the lid closed doesn't store the screen as disabled.
//!
//! logind reports the lid (see [`crate::session::logind`]), and so does libinput, which also
//! covers a logind that doesn't announce changes.
use super::{Plan, Planned, Topology, implicit_primary};
use crate::state::State;
use floaters_ipc::arrangement::{self, Area};

/// Connector types that only join a built-in panel to its machine.
const INTEGRATED: [&str; 3] = ["eDP", "LVDS", "DSI"];

/// The lid, and the outputs it currently keeps from showing their configured settings.
#[derive(Debug, Default)]
pub(crate) struct Lid {
    pub(crate) closed: bool,
    /// Configured settings of the outputs that show something else while the lid is closed.
    configured: Vec<Planned>,
}

impl Lid {
    /// What the outputs show for the configured `plan`.
    pub(super) fn shown(&self, plan: &Plan) -> Plan {
        if self.closed {
            without_integrated(plan)
        } else {
            plan.clone()
        }
    }

    /// Records that the outputs show `shown` in place of `plan`.
    pub(super) fn applied(&mut self, plan: &Plan, shown: &Plan) {
        self.configured = plan
            .outputs
            .iter()
            .zip(&shown.outputs)
            .filter(|(configured, shown)| configured != shown)
            .map(|(configured, _)| configured.clone())
            .collect();
    }

    /// Replaces the settings of outputs the lid changed with their configured ones.
    pub(super) fn describe_configured(&self, topology: &mut Topology) {
        for output in &mut topology.outputs {
            if let Some(configured) = self
                .configured
                .iter()
                .find(|configured| configured.connector == output.identity.connector)
            {
                output.current = configured.settings();
            }
        }
    }
}

/// Whether `connector` is a laptop's built-in panel, from a name such as `eDP-1`.
fn is_integrated(connector: &str) -> bool {
    connector
        .split_once('-')
        .is_some_and(|(kind, _)| INTEGRATED.contains(&kind))
}

/// `plan` with built-in panels off. The other outputs keep their places unless a panel joined
/// them; then they line up from left to right, so the pointer still reaches all of them.
fn without_integrated(plan: &Plan) -> Plan {
    let mut outputs = plan.outputs.clone();
    for output in &mut outputs {
        output.enabled &= !is_integrated(&output.connector);
    }
    let areas: Vec<Area> = outputs
        .iter()
        .filter_map(Planned::logical)
        .map(super::layout::area)
        .collect();
    if !arrangement::is_connected(&areas) {
        line_up(&mut outputs);
    }
    let primary = plan
        .primary
        .clone()
        .filter(|primary| {
            outputs
                .iter()
                .any(|output| output.enabled && output.connector == *primary)
        })
        .or_else(|| implicit_primary(&outputs));
    Plan { outputs, primary }
}

/// Places the enabled outputs side by side from the leftmost one's corner, in their order.
fn line_up(outputs: &mut [Planned]) {
    let mut row: Vec<_> = outputs
        .iter_mut()
        .filter_map(|output| Some((output.logical()?, output)))
        .collect();
    row.sort_by_key(|(area, _)| (area.x(), area.y()));
    let Some((mut x, y)) = row.first().map(|(area, _)| (area.x(), area.y())) else {
        return;
    };
    for (area, output) in row {
        output.position = (x, y);
        x = x.saturating_add_unsigned(area.width());
    }
}

impl State {
    /// Turns built-in panels off when the lid closes and restores the configured outputs when
    /// it opens.
    pub(crate) fn set_lid_closed(&mut self, closed: bool) {
        if self.lid.closed == closed {
            return;
        }
        tracing::info!(closed, "laptop lid moved");
        self.lid.closed = closed;
        // Also reconciles later, for a session whose outputs can't change right now.
        self.config_topology_dirty = true;
        self.config_poll_due = true;
        if self.outputs_paused() {
            return;
        }
        // Applied here because reconciling waits for a running display settings trial.
        let primary = self.config.as_ref().and_then(|config| config.primary());
        let plan = Plan::current(&self.describe_outputs(), primary);
        if self.lid.shown(&plan) == plan && self.lid.configured.is_empty() {
            return;
        }
        if let Err(diagnostic) = self.apply_output_plan(&plan) {
            tracing::warn!(code = %diagnostic.code, message = %diagnostic.message, "outputs don't follow the lid");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outputs::{FakeBackend, ModeDescription, OutputBackend as _, mode_id};

    fn planned(connector: &str, x: i32, y: i32) -> Planned {
        Planned {
            connector: connector.into(),
            enabled: true,
            mode: Some(ModeDescription {
                id: mode_id(1920, 1080, 60_000),
                width: 1920,
                height: 1080,
                refresh_mhz: 60_000,
                preferred: true,
                interlaced: false,
            }),
            position: (x, y),
            scale: crate::config::schema::Scale::ONE,
            transform: crate::config::schema::Transform::Normal,
            overscan: 0,
            vrr: false,
            hdr: false,
            color_profile: None,
        }
    }

    fn plan(outputs: Vec<Planned>) -> Plan {
        let primary = implicit_primary(&outputs);
        Plan { outputs, primary }
    }

    fn shown(outputs: Vec<Planned>) -> Plan {
        Lid {
            closed: true,
            ..Lid::default()
        }
        .shown(&plan(outputs))
    }

    fn enabled(plan: &Plan) -> Vec<(&str, (i32, i32))> {
        plan.outputs
            .iter()
            .filter(|output| output.enabled)
            .map(|output| (output.connector.as_str(), output.position))
            .collect()
    }

    #[test]
    fn built_in_panels_are_told_by_their_connector() {
        for name in ["eDP-1", "eDP-2", "LVDS-1", "DSI-1"] {
            assert!(is_integrated(name), "{name}");
        }
        for name in ["DP-1", "HDMI-A-1", "DVI-I-1", "eDP", "Virtual-1", "USB-1"] {
            assert!(!is_integrated(name), "{name}");
        }
    }

    #[test]
    fn an_open_lid_changes_nothing() {
        let plan = plan(vec![planned("eDP-1", 0, 0), planned("DP-1", 1920, 0)]);
        assert_eq!(Lid::default().shown(&plan), plan);
    }

    #[test]
    fn a_closed_lid_leaves_the_other_outputs_in_place() {
        let shown = shown(vec![planned("DP-1", 1920, 0), planned("eDP-1", 0, 0)]);
        assert_eq!(enabled(&shown), [("DP-1", (1920, 0))]);
        assert_eq!(shown.primary.as_deref(), Some("DP-1"));
    }

    #[test]
    fn a_laptop_alone_goes_dark() {
        let shown = shown(vec![planned("eDP-1", 0, 0)]);
        assert_eq!(enabled(&shown), []);
        assert_eq!(shown.primary, None);
    }

    #[test]
    fn outputs_a_panel_joined_close_the_gap() {
        let shown = shown(vec![
            planned("DP-1", 3840, 100),
            planned("HDMI-A-1", 0, 40),
            planned("eDP-1", 1920, 0),
        ]);
        assert_eq!(
            enabled(&shown),
            [("DP-1", (1920, 40)), ("HDMI-A-1", (0, 40))]
        );
    }

    #[test]
    fn a_disabled_output_stays_disabled() {
        let mut off = planned("DP-1", 1920, 0);
        off.enabled = false;
        assert_eq!(enabled(&shown(vec![off, planned("eDP-1", 0, 0)])), []);
    }

    #[test]
    fn descriptions_keep_the_configured_settings() {
        let mut backend = FakeBackend::two_outputs();
        backend.outputs[0].identity.connector = "eDP-1".into();
        let configured = Topology::new(backend.describe());
        let plan = Plan::current(&configured, None);
        let mut lid = Lid {
            closed: true,
            ..Lid::default()
        };
        let shown = lid.shown(&plan);
        backend.apply(&shown).unwrap();
        lid.applied(&plan, &shown);

        let mut described = Topology::new(backend.describe());
        assert_eq!(Plan::current(&described, None), shown);
        lid.describe_configured(&mut described);
        assert_eq!(Plan::current(&described, None), plan);

        lid.closed = false;
        lid.applied(&plan, &lid.shown(&plan));
        assert_eq!(lid.configured, []);
    }
}
