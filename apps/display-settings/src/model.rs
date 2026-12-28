//! The outputs as the compositor last described them, and the settings the user has staged for
//! them but not applied.
//!
//! Invariants, kept by every method:
//! - When any output is connected, exactly one is selected and the staged primary is enabled,
//!   unless none is enabled.
//! - The staged layout of enabled outputs is [valid](layout::is_valid) with the staged primary
//!   at `(0, 0)`, after any edit the user makes.
//!
//! Nothing here talks to the compositor: [`Model::patch`] builds the one `config.apply` patch
//! that Apply sends.
use crate::layout::{self, Rect};
use floaters_ipc::outputs::{
    Identity, ModeDescription, OutputDescription, OutputSettings, Outputs, Transform,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Most `outputs.rules` entries the compositor accepts.
const MAX_RULES: usize = 32;
/// Size assumed for an output that reports neither a mode nor a session geometry.
const FALLBACK_SIZE: (u32, u32) = (1920, 1080);

/// What the compositor reports about its outputs at one topology epoch.
#[derive(Clone, Debug, PartialEq)]
pub struct Topology {
    /// The typed descriptions from `config.outputs`.
    pub outputs: Outputs,
    /// `outputs.rules` entries in the stored configuration, verbatim.
    pub stored_rules: Vec<Value>,
    /// Logical sizes of enabled outputs in the session, keyed by `session_output`.
    pub session_sizes: BTreeMap<u32, (i32, i32)>,
}

/// One connected output.
#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    /// Its number on the canvas: its place in natural connector order, from 1.
    pub number: usize,
    /// What the compositor reported.
    pub description: OutputDescription,
    /// What the user has chosen; equal to `description.current` until they change something.
    pub staged: OutputSettings,
    /// Its logical size in the session while enabled, for outputs that report no mode.
    session_size: Option<(i32, i32)>,
}

impl Display {
    /// "2. Samsung S27F358 (HDMI-A-1)", or "1. DP-1" when the label is the connector.
    pub fn title(&self) -> String {
        let connector = &self.description.identity.connector;
        let label = self.description.label.trim();
        if label.is_empty() || label == connector {
            format!("{}. {connector}", self.number)
        } else {
            format!("{}. {label} ({connector})", self.number)
        }
    }

    /// The mode the staged settings show: the chosen one, else the current one, else the
    /// preferred one.
    pub fn mode(&self) -> Option<&ModeDescription> {
        let modes = &self.description.modes;
        let by_id = |id: &Option<String>| {
            id.as_ref()
                .and_then(|id| modes.iter().find(|mode| &mode.id == id))
        };
        by_id(&self.staged.mode)
            .or_else(|| by_id(&self.description.current.mode))
            .or_else(|| modes.iter().find(|mode| mode.preferred))
            .or_else(|| modes.first())
    }

    /// The logical rectangle the staged settings give the output.
    pub fn rect(&self) -> Rect {
        let [x, y] = self.staged.position;
        let (width, height) = match (self.mode(), self.session_size) {
            (Some(mode), _) => layout::logical_size(
                mode.width,
                mode.height,
                self.staged.overscan,
                self.staged.transform,
                self.staged.scale,
            ),
            (None, Some(size)) if self.staged == self.description.current => size,
            (None, _) => layout::logical_size(
                FALLBACK_SIZE.0,
                FALLBACK_SIZE.1,
                self.staged.overscan,
                self.staged.transform,
                self.staged.scale,
            ),
        };
        Rect::new(x, y, width, height)
    }

    /// Distinct mode sizes, largest first.
    pub fn resolutions(&self) -> Vec<Resolution> {
        let mut sizes: Vec<Resolution> = Vec::new();
        for mode in &self.description.modes {
            match sizes
                .iter_mut()
                .find(|r| (r.width, r.height) == (mode.width, mode.height))
            {
                Some(size) => size.preferred |= mode.preferred,
                None => sizes.push(Resolution {
                    width: mode.width,
                    height: mode.height,
                    preferred: mode.preferred,
                }),
            }
        }
        sizes.sort_by_key(|r| {
            std::cmp::Reverse((u64::from(r.width) * u64::from(r.height), r.width))
        });
        sizes
    }

    /// The modes at the staged resolution, one per refresh rate, slowest first.
    pub fn refresh_modes(&self) -> Vec<&ModeDescription> {
        let Some(current) = self.mode() else {
            return Vec::new();
        };
        let mut modes: Vec<&ModeDescription> = self
            .description
            .modes
            .iter()
            .filter(|m| (m.width, m.height) == (current.width, current.height))
            .collect();
        // Keep the preferred, else the first, of modes sharing a rate.
        modes.sort_by_key(|m| (m.refresh_mhz, !m.preferred));
        modes.dedup_by_key(|m| m.refresh_mhz);
        modes
    }

    /// Scales that divide the staged mode, less its overscan, into whole logical pixels,
    /// smallest first. A scale such as 1.3 that would leave fractions of a pixel isn't offered.
    pub fn scales(&self) -> Vec<f64> {
        let (width, height) = self
            .mode()
            .map_or(FALLBACK_SIZE, |mode| (mode.width, mode.height));
        let (width, height) =
            floaters_ipc::outputs::drawn_size(width, height, self.staged.overscan);
        let scales: Vec<f64> = floaters_ipc::outputs::fitting_scales(width, height)
            .into_iter()
            .map(|units| f64::from(units) / 120.0)
            .collect();
        if scales.is_empty() { vec![1.0] } else { scales }
    }

    /// The position of the staged scale among [`Self::scales`], or of the nearest one.
    pub fn scale_index(&self) -> usize {
        nearest(&self.scales(), self.staged.scale)
    }

    /// The position of the applied scale among [`Self::scales`], or of the nearest one.
    pub fn applied_scale_index(&self) -> usize {
        nearest(&self.scales(), self.description.current.scale)
    }

    /// The position of the applied refresh rate among [`Self::refresh_modes`], if the staged
    /// resolution has it.
    pub fn applied_refresh_index(&self) -> Option<usize> {
        let applied = self.description.current.mode.as_ref()?;
        let rate = self
            .description
            .modes
            .iter()
            .find(|mode| &mode.id == applied)?
            .refresh_mhz;
        self.refresh_modes()
            .iter()
            .position(|mode| mode.refresh_mhz == rate)
    }

    /// Moves the staged scale to the nearest of [`Self::scales`].
    fn fit_scale(&mut self) {
        let scales = self.scales();
        if let Some(scale) = scales.get(nearest(&scales, self.staged.scale)) {
            self.staged.scale = *scale;
        }
    }

    fn edited(&self) -> bool {
        self.staged != self.description.current
    }

    /// The `outputs.rules` entry for the staged settings. Fields at their defaults are left
    /// out, so the rule also suits a compositor whose schema predates them.
    fn rule(&self) -> Value {
        let settings = &self.staged;
        let mut rule = json!({
            "identity": self.description.identity,
            "enabled": settings.enabled,
            "mode": settings.mode,
            "position": settings.position,
        });
        let fields = rule.as_object_mut().expect("the rule is an object");
        if !is_unit_scale(settings.scale) {
            fields.insert("scale".into(), json!(settings.scale));
        }
        if settings.transform != Transform::Normal {
            fields.insert("transform".into(), json!(settings.transform));
        }
        if settings.overscan != 0 {
            fields.insert("overscan".into(), json!(settings.overscan));
        }
        if settings.vrr {
            fields.insert("vrr".into(), json!(true));
        }
        if settings.hdr {
            fields.insert("hdr".into(), json!(true));
        }
        if let Some(profile) = &settings.color_profile {
            fields.insert("color_profile".into(), json!(profile));
        }
        rule
    }
}

/// The index of the value in `values` nearest `target`; 0 for an empty list.
fn nearest(values: &[f64], target: f64) -> usize {
    values
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| (*a - target).abs().total_cmp(&(*b - target).abs()))
        .map_or(0, |(index, _)| index)
}

/// Whether `scale` is 1 to within the compositor's 1/120 precision.
fn is_unit_scale(scale: f64) -> bool {
    (scale - 1.0).abs() < 1.0 / 240.0
}

/// A size outputs can be set to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resolution {
    /// Width in physical pixels.
    pub width: u32,
    /// Height in physical pixels.
    pub height: u32,
    /// Whether the output prefers a mode of this size.
    pub preferred: bool,
}

impl Resolution {
    /// "2560 × 1440", with " (recommended)" on the preferred size.
    pub fn label(&self) -> String {
        let size = format!("{} × {}", self.width, self.height);
        if self.preferred {
            format!("{size} (recommended)")
        } else {
            size
        }
    }
}

/// Labels for `rates` in millihertz: whole hertz, with two decimals only where two rates would
/// otherwise read the same.
pub fn refresh_labels(rates: &[u32]) -> Vec<String> {
    let whole = |mhz: u32| (mhz + 500) / 1000;
    rates
        .iter()
        .map(|&mhz| {
            let ambiguous = rates
                .iter()
                .any(|&other| other != mhz && whole(other) == whole(mhz));
            if ambiguous {
                let centihertz = (mhz + 5) / 10;
                format!("{}.{:02} Hz", centihertz / 100, centihertz % 100)
            } else {
                format!("{} Hz", whole(mhz))
            }
        })
        .collect()
}

/// Every connected output with its applied and staged settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Model {
    topology_epoch: u64,
    displays: Vec<Display>,
    selected: usize,
    applied_primary: usize,
    staged_primary: usize,
    /// Rules for outputs that aren't connected, kept verbatim so Apply doesn't drop them.
    stored_rules: Vec<Value>,
    /// Settings sent with the last Apply that hasn't been committed. Descriptions that arrive
    /// during and after its trial would otherwise replace them, and a reverted change must leave
    /// them staged.
    submitted: Option<Submission>,
}

/// Staged settings as they were sent.
#[derive(Clone, Debug, Default, PartialEq)]
struct Submission {
    outputs: Vec<(Identity, OutputSettings)>,
    primary: Option<Identity>,
}

impl Model {
    /// The model of `topology` with nothing staged and the primary selected.
    pub fn new(topology: Topology) -> Self {
        let mut model = Self::default();
        model.reload(topology);
        model
    }

    /// Takes a newer description of the outputs.
    ///
    /// Outputs that are still connected keep the user's unapplied edits, and the selection stays
    /// on the same output when it is still connected; otherwise the primary is selected.
    pub fn reload(&mut self, topology: Topology) {
        let previous = std::mem::take(&mut self.displays);
        let selected = previous
            .get(self.selected)
            .map(|d| d.description.identity.clone());
        let staged_primary = previous
            .get(self.staged_primary)
            .filter(|_| self.staged_primary != self.applied_primary)
            .map(|d| d.description.identity.clone())
            .or_else(|| self.submitted.as_ref().and_then(|s| s.primary.clone()));
        let submitted = self.submitted.as_ref();
        self.topology_epoch = topology.outputs.topology_epoch;
        self.displays = topology
            .outputs
            .outputs
            .into_iter()
            .take(floaters_ipc::outputs::MAX_OUTPUTS)
            .enumerate()
            .map(|(index, description)| {
                let kept = previous
                    .iter()
                    .find(|d| d.description.identity == description.identity && d.edited())
                    .map(|d| d.staged.clone())
                    .or_else(|| {
                        submitted?
                            .outputs
                            .iter()
                            .find(|(identity, _)| identity == &description.identity)
                            .map(|(_, settings)| settings.clone())
                    });
                let mut staged = kept.unwrap_or_else(|| description.current.clone());
                if staged
                    .mode
                    .as_ref()
                    .is_some_and(|id| !description.modes.iter().any(|m| &m.id == id))
                {
                    staged.mode.clone_from(&description.current.mode);
                }
                let session_size = description
                    .session_output
                    .and_then(|id| topology.session_sizes.get(&id).copied());
                Display {
                    number: index + 1,
                    description,
                    staged,
                    session_size,
                }
            })
            .collect();
        let position = |identity: &Identity| {
            self.displays
                .iter()
                .position(|d| &d.description.identity == identity)
        };
        self.applied_primary = self
            .displays
            .iter()
            .position(|d| d.description.primary)
            .unwrap_or(0);
        self.staged_primary = staged_primary
            .as_ref()
            .and_then(position)
            .unwrap_or(self.applied_primary);
        self.selected = selected
            .as_ref()
            .and_then(position)
            .unwrap_or(self.staged_primary);
        let connected: Vec<&Identity> = self
            .displays
            .iter()
            .map(|d| &d.description.identity)
            .collect();
        self.stored_rules = topology
            .stored_rules
            .into_iter()
            .filter(|rule| {
                serde_json::from_value::<Identity>(rule["identity"].clone())
                    .map_or(true, |identity| !connected.contains(&&identity))
            })
            .collect();
        self.ensure_primary_enabled();
        let rects: Vec<Rect> = self.enabled_rects().into_iter().map(|(_, r)| r).collect();
        if !layout::is_valid(&rects) {
            self.repair();
        }
    }

    /// The topology epoch the descriptions belong to.
    pub const fn topology_epoch(&self) -> u64 {
        self.topology_epoch
    }

    /// Connected outputs in natural connector order.
    pub fn displays(&self) -> &[Display] {
        &self.displays
    }

    /// The index of the selected output; meaningless while no output is connected.
    pub const fn selected_index(&self) -> usize {
        self.selected
    }

    /// The selected output, or `None` while no output is connected.
    pub fn selected(&self) -> Option<&Display> {
        self.displays.get(self.selected)
    }

    /// The index of the output the staged settings make primary.
    pub const fn staged_primary(&self) -> usize {
        self.staged_primary
    }

    /// Selects output `index`; out-of-range indices change nothing.
    pub fn select(&mut self, index: usize) {
        if index < self.displays.len() {
            self.selected = index;
        }
    }

    /// Whether anything staged differs from what the compositor applied.
    pub fn is_dirty(&self) -> bool {
        self.staged_primary != self.applied_primary || self.displays.iter().any(Display::edited)
    }

    /// How many outputs the staged settings enable.
    pub fn enabled_count(&self) -> usize {
        self.displays.iter().filter(|d| d.staged.enabled).count()
    }

    /// Whether output `index` may be turned off: it's on and another output stays on.
    pub fn can_disable(&self, index: usize) -> bool {
        self.displays.get(index).is_some_and(|d| d.staged.enabled) && self.enabled_count() > 1
    }

    /// Turns output `index` on or off. Turning off the last enabled output does nothing.
    ///
    /// Turning off the primary makes the lowest-numbered other enabled output primary. An output
    /// turned on joins the right edge of the desktop.
    pub fn set_enabled(&mut self, index: usize, enabled: bool) {
        let Some(display) = self.displays.get(index) else {
            return;
        };
        if display.staged.enabled == enabled || (!enabled && !self.can_disable(index)) {
            return;
        }
        if enabled {
            let rightmost = self
                .enabled_rects()
                .into_iter()
                .map(|(_, rect)| rect)
                .max_by_key(|r| i64::from(r.x) + i64::from(r.width));
            let display = &mut self.displays[index];
            display.staged.enabled = true;
            if let Some(r) = rightmost {
                display.staged.position = [r.x.saturating_add(r.width), r.y];
            }
        } else {
            self.displays[index].staged.enabled = false;
        }
        self.ensure_primary_enabled();
        self.repair();
    }

    /// Makes output `index` primary, which moves it to the desktop origin. Disabled outputs
    /// can't be primary.
    pub fn set_primary(&mut self, index: usize) {
        if self.displays.get(index).is_some_and(|d| d.staged.enabled) {
            self.staged_primary = index;
            self.normalise();
        }
    }

    /// Drops output `index` at `position`: it stays there when the layout is valid, and
    /// otherwise springs to the nearest valid spot next to the others.
    pub fn move_to(&mut self, index: usize, position: [i32; 2]) {
        let enabled = self.enabled_rects();
        let Some(moved) = enabled.iter().position(|(i, _)| *i == index) else {
            return;
        };
        let Some(anchor) = enabled.iter().position(|(i, _)| *i == self.staged_primary) else {
            return;
        };
        let mut rects: Vec<Rect> = enabled.iter().map(|(_, r)| *r).collect();
        rects[moved] = rects[moved].at(position[0], position[1]);
        let mut rects = layout::settle(&rects, moved, anchor);
        layout::normalise(&mut rects, anchor);
        self.store_rects(&enabled, &rects);
    }

    /// Sets output `index` to mode `id`; unknown ids change nothing.
    pub fn set_mode(&mut self, index: usize, id: &str) {
        let Some(display) = self.displays.get_mut(index) else {
            return;
        };
        if display.description.modes.iter().any(|m| m.id == id) {
            display.staged.mode = Some(id.to_owned());
            display.fit_scale();
            self.repair();
        }
    }

    /// Sets output `index` to the size of `resolution`, at the refresh rate nearest the
    /// current one.
    pub fn set_resolution(&mut self, index: usize, resolution: Resolution) {
        let Some(display) = self.displays.get(index) else {
            return;
        };
        let rate = display.mode().map_or(60_000, |m| m.refresh_mhz);
        let best = display
            .description
            .modes
            .iter()
            .filter(|m| (m.width, m.height) == (resolution.width, resolution.height))
            .min_by_key(|m| (m.refresh_mhz.abs_diff(rate), !m.preferred))
            .map(|m| m.id.clone());
        if let Some(id) = best {
            self.set_mode(index, &id);
        }
    }

    /// Sets output `index`'s rotation.
    pub fn set_transform(&mut self, index: usize, transform: Transform) {
        self.edit(index, |s| s.transform = transform);
    }

    /// Sets output `index` to the scale among [`Display::scales`] nearest `scale`; values that
    /// aren't finite and positive change nothing.
    pub fn set_scale(&mut self, index: usize, scale: f64) {
        if !scale.is_finite() || scale <= 0.0 {
            return;
        }
        if let Some(display) = self.displays.get_mut(index) {
            display.staged.scale = scale;
            display.fit_scale();
            self.repair();
        }
    }

    /// Sets output `index`'s overscan percentage, moving its scale to the nearest one that still
    /// leaves whole logical pixels.
    pub fn set_overscan(&mut self, index: usize, overscan: u8) {
        if let Some(display) = self.displays.get_mut(index) {
            display.staged.overscan = overscan;
            display.fit_scale();
            self.repair();
        }
    }

    /// Turns variable refresh rate on output `index` on or off.
    pub fn set_vrr(&mut self, index: usize, vrr: bool) {
        self.edit(index, |s| s.vrr = vrr);
    }

    /// Turns HDR on output `index` on or off.
    pub fn set_hdr(&mut self, index: usize, hdr: bool) {
        self.edit(index, |s| s.hdr = hdr);
    }

    /// Sets output `index`'s ICC profile path, or none.
    pub fn set_color_profile(&mut self, index: usize, profile: Option<String>) {
        self.edit(index, |s| s.color_profile = profile);
    }

    fn edit(&mut self, index: usize, change: impl FnOnce(&mut OutputSettings)) {
        if let Some(display) = self.displays.get_mut(index) {
            change(&mut display.staged);
            self.repair();
        }
    }

    /// The `config.apply` fields for the staged settings: every rule at once, the rules of
    /// disconnected outputs kept, and the primary.
    pub fn patch(&self) -> BTreeMap<String, Value> {
        let mut rules: Vec<Value> = self.displays.iter().map(Display::rule).collect();
        let room = MAX_RULES.saturating_sub(rules.len());
        rules.extend(self.stored_rules.iter().take(room).cloned());
        let mut fields = BTreeMap::new();
        fields.insert("outputs.rules".to_owned(), Value::Array(rules));
        if let Some(primary) = self.displays.get(self.staged_primary) {
            fields.insert(
                "outputs.primary".to_owned(),
                json!(primary.description.identity),
            );
        }
        fields
    }

    /// Drops every staged edit, after a change the compositor committed and described: what
    /// it reports is now the truth, even where it rounded a value differently.
    pub fn discard_edits(&mut self) {
        self.submitted = None;
        for display in &mut self.displays {
            display.staged = display.description.current.clone();
        }
        self.staged_primary = self.applied_primary;
    }

    /// Remembers the staged settings as sent, so they stay staged until the change commits.
    pub fn remember_submission(&mut self) {
        self.submitted = Some(Submission {
            outputs: self
                .displays
                .iter()
                .map(|d| (d.description.identity.clone(), d.staged.clone()))
                .collect(),
            primary: self
                .displays
                .get(self.staged_primary)
                .map(|d| d.description.identity.clone()),
        });
    }

    /// Records the staged settings as applied, for a fixture with no compositor behind it.
    pub fn mark_applied(&mut self) {
        for (index, display) in self.displays.iter_mut().enumerate() {
            display.description.current = display.staged.clone();
            display.description.primary = index == self.staged_primary;
        }
        self.applied_primary = self.staged_primary;
    }

    /// Enabled outputs' indices and staged rectangles.
    pub fn enabled_rects(&self) -> Vec<(usize, Rect)> {
        self.displays
            .iter()
            .enumerate()
            .filter(|(_, d)| d.staged.enabled)
            .map(|(i, d)| (i, d.rect()))
            .collect()
    }

    /// The output whose centre lies nearest within 45 degrees of the direction `(dx, dy)` from
    /// the selected one, for arrow keys. Directions are unit steps such as `(1, 0)`.
    pub fn neighbour(&self, dx: i32, dy: i32) -> Option<usize> {
        let from = self.selected()?.rect();
        let center = |r: Rect| {
            (
                i64::from(r.x) * 2 + i64::from(r.width),
                i64::from(r.y) * 2 + i64::from(r.height),
            )
        };
        let (fx, fy) = center(from);
        self.displays
            .iter()
            .enumerate()
            .filter(|&(i, _)| i != self.selected)
            .filter_map(|(i, d)| {
                let (x, y) = center(d.rect());
                let (ax, ay) = (x - fx, y - fy);
                let along = ax * i64::from(dx) + ay * i64::from(dy);
                let across = (ax * i64::from(dy) - ay * i64::from(dx)).abs();
                // Within 45 degrees of the arrow's direction.
                (along > 0 && across <= along).then_some((along + 2 * across, i))
            })
            .min()
            .map(|(_, i)| i)
    }

    fn ensure_primary_enabled(&mut self) {
        let primary_on = self
            .displays
            .get(self.staged_primary)
            .is_some_and(|d| d.staged.enabled);
        if !primary_on && let Some(first) = self.displays.iter().position(|d| d.staged.enabled) {
            self.staged_primary = first;
        }
    }

    /// Makes the enabled layout valid around the primary, then puts the primary at the origin.
    fn repair(&mut self) {
        let enabled = self.enabled_rects();
        let Some(anchor) = enabled.iter().position(|(i, _)| *i == self.staged_primary) else {
            return;
        };
        let mut rects: Vec<Rect> = enabled.iter().map(|(_, r)| *r).collect();
        layout::repair(&mut rects, anchor);
        layout::normalise(&mut rects, anchor);
        self.store_rects(&enabled, &rects);
    }

    fn normalise(&mut self) {
        let enabled = self.enabled_rects();
        let Some(anchor) = enabled.iter().position(|(i, _)| *i == self.staged_primary) else {
            return;
        };
        let mut rects: Vec<Rect> = enabled.iter().map(|(_, r)| *r).collect();
        layout::normalise(&mut rects, anchor);
        self.store_rects(&enabled, &rects);
    }

    /// Writes `rects`, in the order of `enabled`, back as staged positions.
    fn store_rects(&mut self, enabled: &[(usize, Rect)], rects: &[Rect]) {
        for ((index, _), rect) in enabled.iter().zip(rects) {
            self.displays[*index].staged.position = [rect.x, rect.y];
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use floaters_ipc::outputs::{OutputSupport, Support};

    pub(crate) fn mode(
        id: &str,
        width: u32,
        height: u32,
        hz: u32,
        preferred: bool,
    ) -> ModeDescription {
        ModeDescription {
            id: id.into(),
            width,
            height,
            refresh_mhz: hz,
            preferred,
            interlaced: false,
        }
    }

    pub(crate) fn support() -> OutputSupport {
        OutputSupport {
            enable: Support::Confirm,
            mode: Support::Confirm,
            position: Support::Live,
            scale: Support::Confirm,
            transform: Support::Confirm,
            overscan: Support::Confirm,
            overscan_max: 10,
            vrr: Support::Confirm,
            hdr: Support::Unsupported {
                reason: "This display doesn't support HDR".into(),
            },
            color_profile: Support::Confirm,
            color_profiles: Vec::new(),
        }
    }

    pub(crate) fn output(
        connector: &str,
        modes: Vec<ModeDescription>,
        position: [i32; 2],
        primary: bool,
    ) -> OutputDescription {
        let mode = modes.iter().find(|m| m.preferred).map(|m| m.id.clone());
        OutputDescription {
            identity: Identity {
                connector: connector.into(),
                make: Some("Make".into()),
                model: Some(format!("Model {connector}")),
                serial: None,
            },
            session_output: None,
            label: format!("Model {connector}"),
            physical_mm: None,
            primary,
            modes,
            current: OutputSettings {
                enabled: true,
                mode,
                position,
                scale: 1.0,
                transform: Transform::Normal,
                overscan: 0,
                vrr: false,
                hdr: false,
                color_profile: None,
            },
            supports: support(),
        }
    }

    /// Three outputs side by side: 2560x1440, 1920x1080 (primary), 1280x1024.
    pub(crate) fn topology() -> Topology {
        Topology {
            outputs: Outputs {
                topology_epoch: 7,
                outputs: vec![
                    output(
                        "DP-1",
                        vec![
                            mode("dp1-a", 2560, 1440, 165_000, true),
                            mode("dp1-b", 2560, 1440, 59_951, false),
                            mode("dp1-c", 2560, 1440, 60_000, false),
                            mode("dp1-d", 1920, 1080, 60_000, false),
                        ],
                        [-2560, 0],
                        false,
                    ),
                    output(
                        "HDMI-A-1",
                        vec![mode("h-a", 1920, 1080, 60_000, true)],
                        [0, 0],
                        true,
                    ),
                    output(
                        "DP-2",
                        vec![mode("dp2-a", 1280, 1024, 75_000, true)],
                        [1920, 0],
                        false,
                    ),
                ],
            },
            stored_rules: vec![
                json!({"identity":{"connector":"DP-9","make":null,"model":null,"serial":null},"enabled":true,"mode":null,"position":[5000,0]}),
                json!({"identity":{"connector":"DP-1","make":"Make","model":"Model DP-1","serial":null},"enabled":true,"mode":null,"position":[-2560,0]}),
            ],
            session_sizes: BTreeMap::new(),
        }
    }

    #[test]
    fn starts_clean_with_the_primary_selected() {
        let model = Model::new(topology());
        assert_eq!(model.selected_index(), 1);
        assert_eq!(model.staged_primary(), 1);
        assert!(!model.is_dirty());
        assert_eq!(model.displays()[0].title(), "1. Model DP-1 (DP-1)");
    }

    #[test]
    fn scales_leave_whole_logical_pixels_and_follow_the_mode() {
        let mut model = Model::new(topology());
        // Output 1 shows 2560x1440, where 1.5 would leave 1706.67 pixels.
        let scales = model.displays()[0].scales();
        assert!(scales.contains(&1.25) && scales.contains(&1.6));
        assert!(!scales.contains(&1.5) && !scales.iter().any(|s| (s - 1.3).abs() < 1e-9));
        model.set_scale(0, 1.3);
        assert!((model.displays()[0].staged.scale - 4.0 / 3.0).abs() < 1e-9);
        assert_eq!(model.displays()[0].rect().width, 1920);
        // 1920x1080 offers 1.5; going back to 2560x1440 moves it to the nearest fitting scale.
        model.set_mode(0, "dp1-d");
        model.set_scale(0, 1.5);
        assert!((model.displays()[0].staged.scale - 1.5).abs() < 1e-9);
        model.set_mode(0, "dp1-a");
        assert!((model.displays()[0].staged.scale - 1.6).abs() < 1e-9);
        assert_eq!(model.displays()[0].rect().width, 1600);
        assert_eq!(
            model.displays()[0].scales()[model.displays()[0].scale_index()],
            model.displays()[0].staged.scale
        );
    }

    #[test]
    fn the_applied_scale_and_rate_stay_where_they_were_while_others_are_staged() {
        let mut model = Model::new(topology());
        let applied = |model: &Model| {
            let display = &model.displays()[0];
            let scale = display.scales()[display.applied_scale_index()];
            let rate = display.applied_refresh_index();
            (scale, rate.map(|at| display.refresh_modes()[at].id.clone()))
        };
        model.set_scale(0, 1.6);
        model.set_mode(0, "dp1-b");
        assert_eq!(applied(&model), (1.0, Some("dp1-a".into())));
        model.set_mode(0, "dp1-d");
        assert_eq!(applied(&model), (1.0, None), "1080p has no 165 Hz");
    }

    #[test]
    fn the_last_enabled_output_stays_on() {
        let mut model = Model::new(topology());
        model.set_enabled(0, false);
        model.set_enabled(2, false);
        assert!(!model.can_disable(1));
        model.set_enabled(1, false);
        assert!(model.displays()[1].staged.enabled);
        assert_eq!(model.enabled_count(), 1);
    }

    #[test]
    fn disabling_the_primary_promotes_the_lowest_numbered_enabled_output() {
        let mut model = Model::new(topology());
        model.set_enabled(1, false);
        assert_eq!(model.staged_primary(), 0);
        assert_eq!(model.displays()[0].staged.position, [0, 0]);
        let rects: Vec<Rect> = model.enabled_rects().into_iter().map(|(_, r)| r).collect();
        assert!(layout::is_valid(&rects), "{rects:?}");
    }

    #[test]
    fn enabling_an_output_joins_the_right_edge() {
        let mut model = Model::new(topology());
        model.set_enabled(0, false);
        model.set_enabled(0, true);
        assert_eq!(model.displays()[0].staged.position, [3200, 0]);
    }

    #[test]
    fn moving_settles_and_keeps_the_primary_at_the_origin() {
        let mut model = Model::new(topology());
        model.move_to(2, [600, 1300]);
        assert_eq!(model.displays()[2].staged.position, [600, 1080]);
        assert_eq!(model.displays()[1].staged.position, [0, 0]);
        model.set_primary(0);
        assert_eq!(model.displays()[0].staged.position, [0, 0]);
        assert_eq!(model.displays()[1].staged.position, [2560, 0]);
        assert!(model.is_dirty());
    }

    #[test]
    fn size_changes_repair_the_layout() {
        let mut model = Model::new(topology());
        model.set_scale(0, 2.0);
        assert_eq!(model.displays()[0].rect(), Rect::new(-1280, 0, 1280, 720));
        model.set_transform(1, Transform::Rotate90);
        let rects: Vec<Rect> = model.enabled_rects().into_iter().map(|(_, r)| r).collect();
        assert!(layout::is_valid(&rects), "{rects:?}");
        assert_eq!(rects[1], Rect::new(0, 0, 1080, 1920));
    }

    #[test]
    fn resolutions_and_rates() {
        let model = Model::new(topology());
        let dp1 = &model.displays()[0];
        let labels: Vec<String> = dp1.resolutions().iter().map(Resolution::label).collect();
        assert_eq!(labels, ["2560 × 1440 (recommended)", "1920 × 1080"]);
        let rates: Vec<u32> = dp1.refresh_modes().iter().map(|m| m.refresh_mhz).collect();
        assert_eq!(rates, [59_951, 60_000, 165_000]);
        assert_eq!(refresh_labels(&rates), ["59.95 Hz", "60.00 Hz", "165 Hz"]);
        assert_eq!(refresh_labels(&[60_000, 75_000]), ["60 Hz", "75 Hz"]);
    }

    #[test]
    fn changing_resolution_keeps_the_nearest_rate() {
        let mut model = Model::new(topology());
        model.set_mode(0, "dp1-c");
        model.set_resolution(
            0,
            Resolution {
                width: 1920,
                height: 1080,
                preferred: false,
            },
        );
        assert_eq!(model.displays()[0].staged.mode.as_deref(), Some("dp1-d"));
        assert_eq!(model.displays()[0].rect().width, 1920);
    }

    #[test]
    fn the_patch_replaces_every_rule_and_keeps_disconnected_ones() {
        let mut model = Model::new(topology());
        model.set_vrr(2, true);
        let patch = model.patch();
        let rules = patch["outputs.rules"]
            .as_array()
            .expect("rules are an array");
        assert_eq!(rules.len(), 4, "three connected and the stored DP-9 rule");
        assert_eq!(rules[2]["vrr"], json!(true));
        assert!(rules[0].get("vrr").is_none(), "defaults are left out");
        assert_eq!(rules[3]["identity"]["connector"], "DP-9");
        assert_eq!(rules[1]["position"], json!([0, 0]));
        assert_eq!(patch["outputs.primary"]["connector"], "HDMI-A-1");
    }

    #[test]
    fn reload_keeps_edits_and_selection() {
        let mut model = Model::new(topology());
        model.select(2);
        model.set_overscan(2, 5);
        let mut newer = topology();
        newer.outputs.topology_epoch = 8;
        newer.outputs.outputs.remove(0);
        model.reload(newer);
        assert_eq!(model.displays().len(), 2);
        assert_eq!(model.selected().map(|d| d.number), Some(2));
        assert_eq!(model.displays()[1].staged.overscan, 5);
        assert!(model.is_dirty());
    }

    #[test]
    fn a_reverted_change_stays_staged() {
        let mut model = Model::new(topology());
        model.set_overscan(1, 5);
        model.set_primary(1);
        let sent = model.patch();
        model.remember_submission();
        // During the trial the compositor describes the change as current.
        let mut trial = topology();
        trial.outputs.topology_epoch = 8;
        for (index, output) in trial.outputs.outputs.iter_mut().enumerate() {
            output.current = model.displays()[index].staged.clone();
            output.primary = index == 1;
        }
        model.reload(trial);
        assert!(!model.is_dirty());
        // The revert describes the old settings again.
        let mut reverted = topology();
        reverted.outputs.topology_epoch = 9;
        model.reload(reverted);
        assert_eq!(model.displays()[1].staged.overscan, 5);
        assert!(model.is_dirty());
        assert_eq!(model.patch(), sent);
    }

    #[test]
    fn reload_selects_the_primary_when_the_selection_disappears() {
        let mut model = Model::new(topology());
        model.select(0);
        let mut newer = topology();
        newer.outputs.outputs.remove(0);
        model.reload(newer);
        assert_eq!(
            model
                .selected()
                .map(|d| d.description.identity.connector.as_str()),
            Some("HDMI-A-1")
        );
    }

    #[test]
    fn mark_applied_cleans_the_model() {
        let mut model = Model::new(topology());
        model.set_primary(2);
        model.mark_applied();
        assert!(!model.is_dirty());
        assert!(model.displays()[2].description.primary);
    }

    #[test]
    fn arrow_keys_find_neighbours() {
        let mut model = Model::new(topology());
        assert_eq!(model.neighbour(1, 0), Some(2));
        assert_eq!(model.neighbour(-1, 0), Some(0));
        assert_eq!(model.neighbour(0, 1), None);
        model.select(0);
        assert_eq!(model.neighbour(-1, 0), None);
    }

    #[test]
    fn hostile_descriptions_stay_bounded() {
        let mut topology = topology();
        let template = topology.outputs.outputs[1].clone();
        topology.outputs.outputs = vec![template; 40];
        topology.outputs.outputs[0].current.position = [i32::MAX, i32::MIN];
        let model = Model::new(topology);
        assert_eq!(model.displays().len(), floaters_ipc::outputs::MAX_OUTPUTS);
        let rects: Vec<Rect> = model.enabled_rects().into_iter().map(|(_, r)| r).collect();
        assert!(layout::is_valid(&rects));
    }
}
