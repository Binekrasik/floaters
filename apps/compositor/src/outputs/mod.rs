//! Output layout policy: what each connected output should show, and whether a backend can
//! change it.
//!
//! Backends describe connected outputs as [`OutputDescription`]s, including which settings
//! they can change ([`Support`]). [`resolve`] turns the `[outputs]` table of a configuration
//! document into a [`Plan`] for that topology and checks the layout rules: one enabled output at
//! least, no overlap, every output reachable through 64 logical pixels of shared edge, and an
//! explicit primary at the desktop origin. [`classify`] compares two plans and says whether the
//! change applies at once, needs a confirmed trial, or is unsupported.
//!
//! Everything here is pure; backends implement [`OutputBackend`] to apply a plan.
mod apply;
pub(crate) mod color;
pub(crate) mod edid;
pub(crate) mod layout;
pub(crate) mod lid;
pub(crate) mod modes;
#[cfg(test)]
mod tests;

use crate::config::schema::{self, Identity, OutputPolicy, Scale, Transform, error};
use floaters_core::Rect;
use floaters_ipc::config::Diagnostic;
pub(crate) use floaters_ipc::outputs::{
    ModeDescription, OutputDescription, OutputSettings, OutputSupport, Support,
};
use std::cmp::Ordering;

/// Connected outputs in natural connector order, as the active backend reports them.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Topology {
    pub(crate) outputs: Vec<OutputDescription>,
}
impl Topology {
    /// Sorts outputs into natural connector order (`DP-2` before `DP-10`).
    pub(crate) fn new(mut outputs: Vec<OutputDescription>) -> Self {
        outputs.sort_by(|a, b| natural_order(&a.identity.connector, &b.identity.connector));
        Self { outputs }
    }
    fn get(&self, connector: &str) -> Option<&OutputDescription> {
        self.outputs
            .iter()
            .find(|output| output.identity.connector == connector)
    }
    /// Connector names in order; a change in this list is a hotplug.
    pub(crate) fn connectors(&self) -> impl Iterator<Item = &str> {
        self.outputs
            .iter()
            .map(|output| output.identity.connector.as_str())
    }
}

/// Resolved settings for every connected output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    /// One entry per connected output, in topology order.
    pub(crate) outputs: Vec<Planned>,
    /// Connector of the primary output, which sits at the desktop origin.
    pub(crate) primary: Option<String>,
}

/// Settings of one output in a [`Plan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Planned {
    pub(crate) connector: String,
    pub(crate) enabled: bool,
    /// The mode the output uses while enabled.
    pub(crate) mode: Option<ModeDescription>,
    pub(crate) position: (i32, i32),
    pub(crate) scale: Scale,
    pub(crate) transform: Transform,
    pub(crate) overscan: u8,
    pub(crate) vrr: bool,
    pub(crate) hdr: bool,
    pub(crate) color_profile: Option<String>,
}
impl Planned {
    /// The output's logical desktop rectangle, or `None` while disabled.
    pub(crate) fn logical(&self) -> Option<Rect> {
        if !self.enabled {
            return None;
        }
        let mode = self.mode.as_ref()?;
        let (width, height) = layout::logical_size(
            (mode.width, mode.height),
            self.overscan,
            self.transform,
            self.scale,
        )?;
        Rect::new(self.position.0, self.position.1, width, height).ok()
    }
    pub(crate) fn settings(&self) -> OutputSettings {
        OutputSettings {
            enabled: self.enabled,
            mode: self.mode.as_ref().map(|mode| mode.id.clone()),
            position: [self.position.0, self.position.1],
            scale: self.scale.factor(),
            transform: self.transform,
            overscan: self.overscan,
            vrr: self.vrr,
            hdr: self.hdr,
            color_profile: self.color_profile.clone(),
        }
    }
}
impl Plan {
    pub(crate) fn get(&self, connector: &str) -> Option<&Planned> {
        self.outputs
            .iter()
            .find(|output| output.connector == connector)
    }
    /// The plan a topology is showing now, from each output's current settings.
    ///
    /// Settings a backend reports outside the schema's range fall back to their defaults.
    pub(crate) fn current(topology: &Topology, primary: Option<&str>) -> Self {
        let outputs: Vec<Planned> = topology
            .outputs
            .iter()
            .map(|output| {
                let current = &output.current;
                Planned {
                    connector: output.identity.connector.clone(),
                    enabled: current.enabled,
                    mode: current
                        .mode
                        .as_ref()
                        .and_then(|id| output.modes.iter().find(|mode| &mode.id == id))
                        .cloned(),
                    position: (current.position[0], current.position[1]),
                    scale: Scale::try_from(current.scale).unwrap_or_default(),
                    transform: current.transform,
                    overscan: current.overscan,
                    vrr: current.vrr,
                    hdr: current.hdr,
                    color_profile: current.color_profile.clone(),
                }
            })
            .collect();
        let primary = primary
            .filter(|connector| {
                outputs
                    .iter()
                    .any(|output| output.connector == *connector && output.enabled)
            })
            .map(str::to_owned)
            .or_else(|| implicit_primary(&outputs));
        Self { outputs, primary }
    }
    /// Descriptions for `config.outputs`, with `current` and `primary` taken from this plan.
    pub(crate) fn describe(&self, topology: &Topology) -> Vec<OutputDescription> {
        topology
            .outputs
            .iter()
            .map(|output| {
                let mut output = output.clone();
                if let Some(planned) = self.get(&output.identity.connector) {
                    output.current = planned.settings();
                }
                output.primary = self.primary.as_deref() == Some(&output.identity.connector);
                output
            })
            .collect()
    }
}

/// How a configuration change to outputs applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Class {
    /// Nothing about the outputs changes.
    Unchanged,
    /// Applies at once.
    Live,
    /// Applies in a trial the user confirms on the compositor's card.
    Confirm,
}

/// Applies plans to the outputs a backend owns.
pub(crate) trait OutputBackend {
    /// Every connected output, disabled ones included, with its modes, current settings and
    /// what can change. A connector left out counts as unplugged: [`resolve`] ignores its rules,
    /// so it can't be turned on again.
    fn describe(&self) -> Vec<OutputDescription>;
    /// Changes device state (enablement, mode, position, transform and the rest) to match
    /// `plan`. A plan only reaches this after [`classify`] accepted it against
    /// [`Self::describe`], so settings the backend reports as unsupported are unchanged.
    ///
    /// # Errors
    /// Returns a diagnostic when the device rejects the change. The backend leaves every output
    /// as it was before the call.
    fn apply(&mut self, plan: &Plan) -> Result<(), Diagnostic>;
}

/// Connectors described in `before` that `after` no longer describes.
pub(crate) fn lost_connectors(before: &Topology, after: &Topology) -> Vec<String> {
    before
        .connectors()
        .filter(|connector| after.get(connector).is_none())
        .map(str::to_owned)
        .collect()
}

/// Orders connector names with embedded numbers compared by value.
pub(crate) fn natural_order(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let digits = |s: &[u8]| s.iter().take_while(|c| c.is_ascii_digit()).count();
                let (na, nb) = (digits(a), digits(b));
                let (da, ra) = a.split_at(na);
                let (db, rb) = b.split_at(nb);
                let (sa, sb) = (strip_zeros(da), strip_zeros(db));
                let order = sa.len().cmp(&sb.len()).then_with(|| sa.cmp(sb));
                if order != Ordering::Equal {
                    return order;
                }
                a = ra;
                b = rb;
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(y);
                }
                a = a.get(1..).unwrap_or_default();
                b = b.get(1..).unwrap_or_default();
            }
        }
    }
}

fn strip_zeros(digits: &[u8]) -> &[u8] {
    let start = digits
        .iter()
        .position(|c| *c != b'0')
        .unwrap_or(digits.len());
    digits.get(start..).unwrap_or_default()
}

/// Whether `rule` names `output`. An exact identity always matches; a unique EDID serial also
/// matches on another connector, so a monitor keeps its settings when it moves ports.
fn identity_match(rule: &Identity, output: &Identity, serial_unique: bool) -> Option<u8> {
    if rule == output {
        return Some(2);
    }
    (serial_unique
        && output.serial.is_some()
        && rule.serial == output.serial
        && rule.make == output.make
        && rule.model == output.model)
        .then_some(1)
}

fn matching<'a, T>(
    items: &'a [T],
    identity: impl Fn(&T) -> &Identity,
    output: &OutputDescription,
    topology: &Topology,
) -> Result<Option<&'a T>, Diagnostic> {
    let serial_unique = output.identity.serial.is_some()
        && topology
            .outputs
            .iter()
            .filter(|other| {
                other.identity.serial == output.identity.serial
                    && other.identity.make == output.identity.make
                    && other.identity.model == output.identity.model
            })
            .count()
            == 1;
    let mut best: Option<(u8, &T)> = None;
    let mut ambiguous = false;
    for item in items {
        if let Some(rank) = identity_match(identity(item), &output.identity, serial_unique) {
            match best {
                Some((current, _)) if current > rank => {}
                Some((current, _)) if current == rank => ambiguous = true,
                _ => {
                    best = Some((rank, item));
                    ambiguous = false;
                }
            }
        }
    }
    if ambiguous {
        return Err(error(
            "ambiguous_output",
            "outputs.rules",
            format!("More than one rule matches {}", output.identity.connector),
        ));
    }
    Ok(best.map(|(_, item)| item))
}

/// The mode an output uses without a rule naming one.
///
/// Televisions list a mode once per picture aspect ratio. Those entries share an id, and the
/// first of them is the one every lookup by id finds.
pub(crate) fn select_mode(
    modes: &[ModeDescription],
    policy: OutputPolicy,
) -> Option<&ModeDescription> {
    let preferred = modes
        .iter()
        .find(|mode| mode.preferred)
        .or_else(|| modes.first())?;
    let selected = match policy {
        OutputPolicy::Preferred => Some(preferred),
        OutputPolicy::MaxRefreshRate => modes
            .iter()
            .filter(|mode| {
                (mode.width, mode.height, mode.interlaced)
                    == (preferred.width, preferred.height, preferred.interlaced)
            })
            .max_by_key(|mode| (mode.refresh_mhz, mode.id == preferred.id)),
    }?;
    modes.iter().find(|mode| mode.id == selected.id)
}

fn implicit_primary(outputs: &[Planned]) -> Option<String> {
    outputs
        .iter()
        .find(|output| output.enabled && output.position == (0, 0))
        .or_else(|| outputs.iter().find(|output| output.enabled))
        .map(|output| output.connector.clone())
}

/// Resolves the `[outputs]` table against the connected outputs.
///
/// Rules for disconnected outputs are ignored here; [`schema::validate`](crate::config::schema) already checked their
/// types and bounds. Outputs without a rule are enabled with the policy's mode and placed to the
/// right of the rightmost enabled output, top-aligned with it.
///
/// # Errors
/// `ambiguous_output` when two rules match one output, `unknown_mode` for a mode the output
/// doesn't advertise, `out_of_range` for a scale that leaves fractional logical pixels, `invalid_primary` for a disabled or misplaced explicit primary, and the
/// layout errors of [`layout::validate`].
pub(crate) fn resolve(outputs: &schema::Outputs, topology: &Topology) -> Result<Plan, Diagnostic> {
    let mut planned = Vec::with_capacity(topology.outputs.len());
    let mut unplaced = Vec::new();
    for output in &topology.outputs {
        let rule = matching(&outputs.rules, |rule| &rule.identity, output, topology)?;
        let mode = match rule.and_then(|rule| rule.mode.as_ref()) {
            Some(id) => Some(
                output
                    .modes
                    .iter()
                    .find(|mode| &mode.id == id)
                    .cloned()
                    .ok_or_else(|| {
                        error(
                            "unknown_mode",
                            "outputs.rules.mode",
                            format!("{} doesn't offer that mode", output.label),
                        )
                    })?,
            ),
            None => select_mode(&output.modes, outputs.policy).cloned(),
        };
        if rule.is_none() {
            unplaced.push(planned.len());
        }
        planned.push(Planned {
            connector: output.identity.connector.clone(),
            enabled: rule.is_none_or(|rule| rule.enabled) && mode.is_some(),
            mode,
            position: rule.map_or((0, 0), |rule| (rule.position[0], rule.position[1])),
            scale: rule.map_or(Scale::ONE, |rule| rule.scale),
            transform: rule.map_or(Transform::Normal, |rule| rule.transform),
            overscan: rule.map_or(0, |rule| rule.overscan),
            vrr: rule.is_some_and(|rule| rule.vrr),
            hdr: rule.is_some_and(|rule| rule.hdr),
            color_profile: rule.and_then(|rule| rule.color_profile.clone()),
        });
    }
    place_unruled(&mut planned, &unplaced);
    for (output, plan) in topology.outputs.iter().zip(&planned) {
        if !plan.enabled || plan.scale == Scale::ONE {
            continue;
        }
        let fits = plan.mode.as_ref().is_some_and(|mode| {
            layout::drawn_size((mode.width, mode.height), plan.overscan, plan.transform)
                .is_some_and(|(width, height)| {
                    floaters_ipc::outputs::scale_fits(width, height, plan.scale.units())
                })
        });
        if !fits {
            return Err(error(
                "out_of_range",
                "outputs.rules.scale",
                format!(
                    "That scale doesn't divide {} into whole pixels",
                    output.label
                ),
            ));
        }
    }
    let primary = resolve_primary(outputs.primary.as_ref(), &planned, topology)?;
    layout::validate(&planned)?;
    Ok(Plan {
        outputs: planned,
        primary,
    })
}

/// Places outputs without a rule, in order, to the right of the rightmost placed output.
fn place_unruled(planned: &mut [Planned], unplaced: &[usize]) {
    let mut placed = vec![true; planned.len()];
    for index in unplaced {
        if let Some(flag) = placed.get_mut(*index) {
            *flag = false;
        }
    }
    for &index in unplaced {
        let anchor = planned
            .iter()
            .zip(&placed)
            .filter(|(_, placed)| **placed)
            .filter_map(|(output, _)| output.logical())
            .max_by_key(|rect| {
                (
                    i64::from(rect.x()) + i64::from(rect.width()),
                    -i64::from(rect.y()),
                )
            });
        let position = anchor.map_or((0, 0), |rect| {
            (
                i32::try_from(i64::from(rect.x()) + i64::from(rect.width())).unwrap_or(i32::MAX),
                rect.y(),
            )
        });
        if let Some(output) = planned.get_mut(index) {
            output.position = position;
        }
        if let Some(flag) = placed.get_mut(index) {
            *flag = true;
        }
    }
}

fn resolve_primary(
    primary: Option<&Identity>,
    planned: &[Planned],
    topology: &Topology,
) -> Result<Option<String>, Diagnostic> {
    let primary = match primary {
        Some(identity) => {
            let named = topology
                .outputs
                .iter()
                .map(|output| {
                    matching(std::slice::from_ref(identity), |id| id, output, topology)
                        .map(|found| found.map(|_| output.identity.connector.clone()))
                })
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .flatten()
                .next();
            if let Some(connector) = &named {
                let output = planned
                    .iter()
                    .find(|output| &output.connector == connector)
                    .expect("named primary is connected");
                if !output.enabled {
                    return Err(error(
                        "invalid_primary",
                        "outputs.primary",
                        "The main display must be enabled",
                    ));
                }
                if output.position != (0, 0) {
                    return Err(error(
                        "invalid_primary",
                        "outputs.primary",
                        "The main display must sit at the desktop origin (0, 0)",
                    ));
                }
            }
            named.or_else(|| implicit_primary(planned))
        }
        None => implicit_primary(planned),
    };
    Ok(primary)
}

fn require(support: &Support, field: &str) -> Result<Class, Diagnostic> {
    match support {
        Support::Live => Ok(Class::Live),
        Support::Confirm => Ok(Class::Confirm),
        Support::Unsupported { reason } => Err(error("unsupported", field, reason.clone())),
    }
}

/// Classifies the change from `current` to `candidate` against what each output supports.
///
/// # Errors
/// `unsupported` naming the first field an output cannot change, with the backend's reason.
pub(crate) fn classify(
    current: &Plan,
    candidate: &Plan,
    topology: &Topology,
) -> Result<Class, Diagnostic> {
    let mut class = Class::Unchanged;
    let mut raise = |next: Class| class = class.max(next);
    if current.primary != candidate.primary {
        for connector in [&current.primary, &candidate.primary].into_iter().flatten() {
            if let Some(output) = topology.get(connector) {
                raise(require(&output.supports.position, "outputs.primary")?);
            }
        }
    }
    for after in &candidate.outputs {
        let Some(output) = topology.get(&after.connector) else {
            continue;
        };
        let Some(before) = current.get(&after.connector) else {
            continue;
        };
        let supports = &output.supports;
        if before.enabled != after.enabled {
            raise(require(&supports.enable, "outputs.rules.enabled")?);
        }
        if !after.enabled {
            continue;
        }
        if before.mode != after.mode && (before.enabled || before.mode.is_some()) {
            raise(require(&supports.mode, "outputs.rules.mode")?);
        }
        if before.enabled && before.position != after.position {
            raise(require(&supports.position, "outputs.rules.position")?);
        }
        if before.scale != after.scale {
            raise(require(&supports.scale, "outputs.rules.scale")?);
        }
        if before.transform != after.transform {
            raise(require(&supports.transform, "outputs.rules.transform")?);
        }
        if before.overscan != after.overscan {
            raise(require(&supports.overscan, "outputs.rules.overscan")?);
        }
        if after.overscan > supports.overscan_max {
            return Err(error(
                "out_of_range",
                "outputs.rules.overscan",
                format!(
                    "{} allows at most {} percent of overscan",
                    output.label, supports.overscan_max
                ),
            ));
        }
        if before.vrr != after.vrr {
            raise(require(&supports.vrr, "outputs.rules.vrr")?);
        }
        if before.hdr != after.hdr {
            raise(require(&supports.hdr, "outputs.rules.hdr")?);
        }
        if before.color_profile != after.color_profile {
            raise(require(
                &supports.color_profile,
                "outputs.rules.color_profile",
            )?);
        }
    }
    Ok(class)
}

/// Support for a setting no backend implements yet.
pub(crate) fn unsupported(reason: &str) -> Support {
    Support::Unsupported {
        reason: reason.to_owned(),
    }
}

/// Support with every setting unsupported for `reason`.
pub(crate) fn unsupported_all(reason: &str) -> OutputSupport {
    OutputSupport {
        enable: unsupported(reason),
        mode: unsupported(reason),
        position: unsupported(reason),
        scale: unsupported(reason),
        transform: unsupported(reason),
        overscan: unsupported(reason),
        overscan_max: 0,
        vrr: unsupported(reason),
        hdr: unsupported("This display doesn't support HDR"),
        color_profile: unsupported(reason),
        color_profiles: Vec::new(),
    }
}

/// Mode id for outputs without DRM timings: `WIDTHxHEIGHT@MILLIHERTZ`.
pub(crate) fn mode_id(width: u32, height: u32, refresh_mhz: u32) -> String {
    format!("{width}x{height}@{refresh_mhz}")
}

/// Settings of an upright, unscaled output.
pub(crate) fn plain_settings(
    enabled: bool,
    mode: Option<String>,
    position: (i32, i32),
) -> OutputSettings {
    OutputSettings {
        enabled,
        mode,
        position: [position.0, position.1],
        scale: 1.0,
        transform: Transform::Normal,
        overscan: 0,
        vrr: false,
        hdr: false,
        color_profile: None,
    }
}

/// A backend whose outputs exist only in memory, for coordinator and layout tests.
#[cfg(test)]
pub(crate) struct FakeBackend {
    pub(crate) outputs: Vec<OutputDescription>,
    /// The next [`OutputBackend::apply`] fails with this diagnostic.
    pub(crate) fail: Option<Diagnostic>,
}
#[cfg(test)]
impl FakeBackend {
    /// Outputs `DP-1` (2560x1440 at 60 and 165 Hz) and `HDMI-A-1` (1920x1080 at 60 Hz) side by
    /// side. Position changes are live; enabling and mode changes need confirmation.
    pub(crate) fn two_outputs() -> Self {
        let mode = |width, height, hz: u32, preferred| ModeDescription {
            id: mode_id(width, height, hz * 1000),
            width,
            height,
            refresh_mhz: hz * 1000,
            preferred,
            interlaced: false,
        };
        let output = |connector: &str, modes: Vec<ModeDescription>, x| {
            let mut supports = unsupported_all("Not on this test backend");
            supports.position = Support::Live;
            supports.enable = Support::Confirm;
            supports.mode = Support::Confirm;
            OutputDescription {
                identity: Identity {
                    connector: connector.into(),
                    make: None,
                    model: None,
                    serial: None,
                },
                session_output: None,
                label: connector.into(),
                physical_mm: None,
                primary: false,
                current: plain_settings(true, modes.first().map(|mode| mode.id.clone()), (x, 0)),
                modes,
                supports,
            }
        };
        Self {
            outputs: vec![
                output(
                    "DP-1",
                    vec![mode(2560, 1440, 60, true), mode(2560, 1440, 165, false)],
                    0,
                ),
                output("HDMI-A-1", vec![mode(1920, 1080, 60, true)], 2560),
            ],
            fail: None,
        }
    }
}
#[cfg(test)]
impl OutputBackend for FakeBackend {
    fn describe(&self) -> Vec<OutputDescription> {
        self.outputs.clone()
    }
    fn apply(&mut self, plan: &Plan) -> Result<(), Diagnostic> {
        if let Some(diagnostic) = self.fail.take() {
            return Err(diagnostic);
        }
        for planned in &plan.outputs {
            if let Some(output) = self
                .outputs
                .iter_mut()
                .find(|output| output.identity.connector == planned.connector)
            {
                output.current = planned.settings();
            }
        }
        Ok(())
    }
}
