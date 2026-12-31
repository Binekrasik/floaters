//! The two sound popups above the status area: a volume slider for one device, which appears when
//! the output's volume changes or the wheel turns the microphone, and a panel with a slider and a
//! mute button for each default device. An arrow beside a slider turns the panel's page to the
//! applications on that device, each with a slider and a mute button of its own.
//!
//! One popup is open at a time, so opening either closes the other. The volume slider takes no
//! keyboard focus and leaves [`VOLUME_SHOWN`] after the last change, unless the pointer is over
//! it. The panel behaves like a menu: it takes the keyboard and closes on `Escape` or a click
//! elsewhere. Both show the levels in [`crate::status::Status`], which a moving slider updates
//! at once, before the audio server answers.
mod apps;
mod view;

pub(crate) use view::APP_ICON;

use crate::{
    app::{Shell, SurfaceRole},
    model::locale::Strings,
    popup::{TOOLTIP_DELAY, popup_layer_spec, rounded_rect_region},
    runtime::{
        DisplayId, InputRegionUpdate, LayerKeyboard, PaintOutput, ShellContext, SurfaceId,
        TimerAction, TimerId,
        input::{KeyEvent, PointerEvent, Scroll},
        surface_protocols::BlurRequest,
    },
    status::{
        self,
        audio::{AudioEvent, AudioRequest, Device, LOUDEST_APP, Level},
    },
    ui::{
        a11y::{self, A11yTarget, BuiltTree, TreeBuilder},
        glass,
        layout::{self, PopupSurface, SHADOW_MARGIN},
        panel_motion::{self, PanelMotion},
        widget_host::WidgetHost,
    },
};
use accesskit::{Action, Node, Role};
use apps::App;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use thornyui::{
    Bounds, Rect, Scene, TextSystem,
    theme::{PANEL_RADIUS, Transparency},
};
use thornyui_widgets::{
    ScrollSource, ScrollUnit,
    widgets::{SLIDER_PUSH_TIME, SLIDER_REACH, SliderEnd},
};
use view::{AppPage, DevicePage, Frame, Traces, panel_size, rows, view};

/// Namespace of the volume slider. The compositor slides it in as it does window previews.
const VOLUME_NAMESPACE: &str = "floaters-volume";
/// Namespace of the panel, which slides in too and closes like a menu.
const PANEL_NAMESPACE: &str = "floaters-sound";
/// How long the volume slider stays after the last change.
const VOLUME_SHOWN: Duration = Duration::from_millis(1500);
/// Width of the volume slider at the default text size. Any wider and the screen's edge would keep
/// it from centring above its icon, and from gliding between the two icons.
const VOLUME_WIDTH: u32 = 220;
/// Width of the panel at the default text size.
const PANEL_WIDTH: u32 = 308;
/// Space between a popup's edge and what it shows, and between the icon, the slider, the percentage
/// and the next row.
const SPACE: u32 = 12;
/// Space between a popup's edge and its rows, which reach past their sliders as drawn.
const ROW_PADDING: u32 = SPACE - SLIDER_REACH;
/// How far a mute button reaches past its icon, into the space around it.
const BUTTON_REACH: u32 = 6;
/// How far assistive technology moves a slider at a time, in percent.
const A11Y_STEP: u8 = 2;
/// How far a touchpad scrolls per volume step, in logical pixels: what one wheel notch sends.
const STEP_PIXELS: f32 = 15.0;
/// The most steps one scroll event takes, enough to cross the whole range.
const MAX_STEPS: u8 = 50;
/// How long scrolling that went on past an end of the range has to pause for the slider's handle to
/// come back. The notches of a wheel turned steadily are closer together.
const PUSH_PAUSE: Duration = Duration::from_millis(150);
/// How long a volume key that is down keeps the slider's handle out until it repeats, which takes
/// the compositor 400 ms at first. The handle comes back sooner once it says the key was let go of.
const KEY_REPEATS_WITHIN: Duration = Duration::from_millis(550);
/// How long the compositor slides a new popup in. A push moves its handle after that, where the user
/// can see it.
const SLIDE_IN: Duration = Duration::from_millis(160);

/// What the widgets send.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SoundMessage {
    Volume(Device, u8),
    ToggleMute(Device),
    /// Lists the applications on a device.
    ShowApps(Device),
    /// Returns from them to the devices.
    Back,
    /// Sets the volume of the application with this key.
    AppVolume(Device, String, u8),
    ToggleAppMute(Device, String),
}

/// Which popup is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// One device's slider, shown because its volume changed.
    Volume(Device),
    /// The panel with both devices and their mute buttons.
    Panel,
    /// The panel with the applications on one device.
    Apps(Device),
}

impl Kind {
    const fn namespace(self) -> &'static str {
        match self {
            Self::Volume(_) => VOLUME_NAMESPACE,
            Self::Panel | Self::Apps(_) => PANEL_NAMESPACE,
        }
    }

    const fn is_panel(self) -> bool {
        matches!(self, Self::Panel | Self::Apps(_))
    }

    /// The device whose applications show.
    const fn apps_device(self) -> Option<Device> {
        match self {
            Self::Apps(device) => Some(device),
            Self::Volume(_) | Self::Panel => None,
        }
    }

    const fn width(self) -> u32 {
        match self {
            Self::Volume(_) => VOLUME_WIDTH,
            Self::Panel | Self::Apps(_) => PANEL_WIDTH,
        }
    }
}

/// The levels in percent from before the user began changing them in a popup, for its sliders to
/// mark.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Previous {
    output: Option<u16>,
    microphone: Option<u16>,
}

impl Previous {
    fn of(status: &status::Status) -> Self {
        let mut previous = Self::default();
        for device in [Device::Sink, Device::Source] {
            previous.set(device, status.level(device));
        }
        previous
    }

    const fn get(self, device: Device) -> Option<u16> {
        match device {
            Device::Sink => self.output,
            Device::Source => self.microphone,
        }
    }

    fn set(&mut self, device: Device, level: Option<Level>) {
        let percent = level.map(|level| level.percent);
        match device {
            Device::Sink => self.output = percent,
            Device::Source => self.microphone = percent,
        }
    }
}

/// The panel's page turning between the devices and the applications on one of them, for as long as
/// the popup's [`PanelMotion`] runs.
#[derive(Clone, Copy)]
struct PageTurn {
    /// The device whose applications come or go.
    device: Device,
    /// How far the applications had come in when the turn began, from 0 to 1.
    from: f32,
}

struct SoundPopup {
    id: u64,
    kind: Kind,
    previous: Previous,
    /// The levels of the listed applications from when they first showed, by their keys.
    previous_apps: HashMap<String, u16>,
    display: DisplayId,
    surface: SurfaceId,
    placement: PopupSurface,
    /// The volume slider's running glide to another device's icon, or the panel's to the size of
    /// its other page. Meanwhile `placement` covers the old and new places.
    motion: Option<PanelMotion>,
    turn: Option<PageTurn>,
    shaped: bool,
    host: WidgetHost<SoundMessage>,
    /// The surface's size and scale in the last frame.
    size: (u32, u32),
    scale: f32,
    pointer_inside: bool,
    /// The application whose icon is under the pointer.
    hovered_app: Option<String>,
    /// The element the next frame gives the keyboard to.
    focus: Option<&'static str>,
}

impl SoundPopup {
    /// The panel as drawn at `now`, surface-local.
    fn panel_at(&self, now: Instant) -> Rect {
        let target = self.placement.panel;
        self.motion
            .map_or(target, |motion| motion.panel_at(target, now))
    }

    /// How far the applications have come in over the devices at `now`, from 0 to 1.
    fn turned(&self, now: Instant) -> f32 {
        let target = f32::from(u8::from(self.kind.apps_device().is_some()));
        match (self.motion, self.turn) {
            (Some(motion), Some(turn)) => turn.from + (target - turn.from) * motion.progress(now),
            _ => target,
        }
    }

    /// The device whose applications show, also on their way out.
    fn apps_device(&self) -> Option<Device> {
        let leaving = self.turn.map(|turn| turn.device);
        self.kind.apps_device().or(leaving)
    }

    /// Remembers the levels of `apps` that haven't been listed since the page was opened.
    fn remember_apps(&mut self, apps: &[App]) {
        for app in apps {
            self.previous_apps
                .entry(app.key.clone())
                .or_insert(app.level.percent);
        }
    }
}

/// The shell's sound popup state.
#[derive(Default)]
pub(crate) struct SoundState {
    popup: Option<SoundPopup>,
    next_id: u64,
    hide_timer: Option<TimerId>,
    /// The device a volume key or the wheel turned last and on which display, for the change it
    /// causes.
    stepped: Option<(Device, DisplayId)>,
    scrolled: Scrolled,
    overshoot: Overshoot,
}

/// Scrolling or a volume key that tries to turn a device past an end of its range, which holds its
/// slider's handle a little past that end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Push {
    device: Device,
    end: SliderEnd,
    /// When the handle leaves the end.
    from: Instant,
    /// When it comes back, unless more scrolling prolongs the push. Without any, that is as soon as
    /// it got there.
    until: Instant,
    /// Until when more scrolling belongs to the push. The handle may already be on its way back.
    prolonged_by: Instant,
    /// Until when a volume key that is still down keeps the handle out, whatever `until` says.
    key_down_until: Option<Instant>,
}

impl Push {
    /// When the handle comes back as things stand.
    fn ends(&self) -> Instant {
        self.key_down_until
            .map_or(self.until, |until| until.max(self.until))
    }
}

/// The end of the range that turning a device up or down leads to, if it is there at `level`.
fn end_reached(level: Level, up: bool) -> Option<SliderEnd> {
    if up {
        (level.percent >= 100).then_some(SliderEnd::Finish)
    } else {
        (level.percent == 0).then_some(SliderEnd::Start)
    }
}

/// The last push, which may be over.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Overshoot(Option<Push>);

impl Overshoot {
    /// Notes scrolling on `device` at `level`, up or down, that adds up to `steps` whole steps with
    /// what came before. Less than one prolongs a push but doesn't start or end one.
    fn scrolled(&mut self, device: Device, level: Level, steps: u8, up: bool, now: Instant) {
        let end = end_reached(level, up);
        let prolonged_by = now + PUSH_PAUSE;
        match &mut self.0 {
            Some(push)
                if push.device == device && Some(push.end) == end && now < push.prolonged_by =>
            {
                push.until = push.until.max(prolonged_by);
                push.prolonged_by = push.until;
            }
            _ if steps > 0 => {
                self.0 = end.map(|end| Push {
                    device,
                    end,
                    from: now,
                    until: now + SLIDER_PUSH_TIME,
                    prolonged_by,
                    key_down_until: None,
                });
            }
            _ => {}
        }
    }

    /// Notes that a volume key was pressed or repeated for `device` at `level`. Tapping it, as
    /// headphone wheels do, counts like a notch of a mouse wheel; holding it holds the handle.
    fn key_pressed(&mut self, device: Device, level: Level, up: bool, now: Instant) {
        let repeats = self.0.is_some_and(|push| {
            push.device == device
                && Some(push.end) == end_reached(level, up)
                && push.key_down_until.is_some_and(|until| now < until)
        });
        if !repeats {
            self.scrolled(device, level, 1, up, now);
        }
        if let Some(push) = &mut self.0 {
            push.key_down_until = Some(now + KEY_REPEATS_WITHIN);
        }
    }

    /// The volume key is up again.
    fn key_released(&mut self) {
        if let Some(push) = &mut self.0 {
            push.key_down_until = None;
        }
    }

    /// The fingers lifted, so the handle comes back at once.
    fn lifted(&mut self, now: Instant) {
        if let Some(push) = &mut self.0 {
            push.until = push.until.min(now.max(push.from + SLIDER_PUSH_TIME));
            push.prolonged_by = push.until;
        }
    }

    /// Puts off a push on `device` that a popup opened at `now` for, until that has slid in.
    fn wait_for_popup(&mut self, device: Device, now: Instant) {
        if let Some(push) = &mut self.0
            && push.device == device
            && now < push.ends()
        {
            push.from = now + SLIDE_IN;
            push.until = push.until.max(push.from + SLIDER_PUSH_TIME);
            push.prolonged_by = push.prolonged_by.max(push.until);
        }
    }

    /// The device whose handle is past an end at `now`, and that end.
    fn at(&self, now: Instant) -> Option<(Device, SliderEnd)> {
        self.0
            .filter(|push| (push.from..push.ends()).contains(&now))
            .map(|push| (push.device, push.end))
    }

    /// When a handle next leaves an end or comes back.
    fn next_change(&self, now: Instant) -> Option<Instant> {
        let push = self.0?;
        [push.from, push.ends()].into_iter().find(|&at| now < at)
    }
}

/// Scrolling over a sound icon that hasn't added up to a whole step yet.
#[derive(Default)]
struct Scrolled {
    device: Option<Device>,
    /// The part of a step left over, from -1 to 1; positive turns the volume down.
    rest: f32,
}

impl Scrolled {
    /// Adds `scroll` over `device` and returns the whole steps it completes and whether they go
    /// up. Another device, the other direction or the end of a gesture starts over.
    ///
    /// Touchpads scroll naturally, so their deltas follow the content and point down when the
    /// fingers move up. The volume follows the fingers instead.
    fn steps(&mut self, device: Device, scroll: &Scroll) -> (u8, bool) {
        let delta = match scroll.unit {
            ScrollUnit::Lines => scroll.delta_y,
            ScrollUnit::Pixels => scroll.delta_y / STEP_PIXELS,
        };
        let delta = if scroll.source == ScrollSource::Finger {
            -delta
        } else {
            delta
        };
        if self.device != Some(device) || self.rest * delta < 0.0 {
            self.rest = 0.0;
        }
        self.device = Some(device);
        let total = self.rest + delta;
        self.rest = if scroll.stop_y { 0.0 } else { total.fract() };
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to 0..=MAX_STEPS first"
        )]
        let steps = total.abs().clamp(0.0, f32::from(MAX_STEPS)) as u8;
        (steps, total < 0.0)
    }
}

impl SoundState {
    /// Whether the panel is open on `display`.
    pub(crate) fn panel_open(&self, display: DisplayId) -> bool {
        self.panel_display() == Some(display)
    }

    /// Where the panel is open.
    pub(crate) fn panel_display(&self) -> Option<DisplayId> {
        self.popup
            .as_ref()
            .filter(|popup| popup.kind.is_panel())
            .map(|popup| popup.display)
    }

    /// Whether either popup is open.
    pub(crate) fn is_open(&self) -> bool {
        self.popup.is_some()
    }

    /// The open popup's surface.
    pub(crate) fn surface(&self) -> Option<SurfaceId> {
        self.popup.as_ref().map(|popup| popup.surface)
    }

    fn with_id(&mut self, id: u64) -> Option<&mut SoundPopup> {
        self.popup.as_mut().filter(|popup| popup.id == id)
    }
}

impl Shell {
    /// Shows what a new reading of a device changed, sliding the volume in when something
    /// adjusted the output or the wheel turned the microphone. Programs that adjust the
    /// microphone, as calls do all the time, don't bring it up. `before` is the level the device
    /// showed until now.
    pub(crate) fn sound_changed(
        &mut self,
        event: AudioEvent,
        before: Option<Level>,
        cx: &mut ShellContext<'_>,
    ) {
        let level = self.status.level(event.device);
        if !event.adjusted
            && level != before
            && let Some(popup) = &mut self.sound.popup
        {
            // Another device took this one's place, so the old one's level means nothing on it.
            popup.previous.set(event.device, level);
        }
        self.refresh_sound_popup(cx);
        if !event.adjusted || event.level.is_none() {
            return;
        }
        let device = event.device;
        let stepped_on = self
            .sound
            .stepped
            .take_if(|(stepped, _)| *stepped == device)
            .map(|(_, display)| display);
        if self.sound.panel_display().is_some()
            || (device == Device::Source && stepped_on.is_none())
        {
            return;
        }
        let Some(display) = stepped_on.or_else(|| self.sound_display(cx)) else {
            return;
        };
        let kind = Kind::Volume(device);
        match &self.sound.popup {
            Some(popup) if popup.display == display => {
                if popup.kind != kind {
                    // The slider under the pointer stays the one it is.
                    if popup.pointer_inside {
                        return;
                    }
                    self.glide_sound_popup(kind, display, cx);
                    self.mark_previous(device, before);
                }
            }
            _ => {
                self.open_sound_popup(kind, display, cx);
                self.mark_previous(device, before);
                self.sound.overshoot.wait_for_popup(device, Instant::now());
            }
        }
        self.schedule_volume_hide(cx);
    }

    /// Has the open popup mark `level` as the one `device` had before.
    fn mark_previous(&mut self, device: Device, level: Option<Level>) {
        if let Some(popup) = &mut self.sound.popup {
            popup.previous.set(device, level);
        }
    }

    /// Asks for one step of `device`'s volume because of a key or the wheel on `display`.
    pub(crate) fn step_volume(&mut self, device: Device, up: bool, display: Option<DisplayId>) {
        self.request_from(AudioRequest::Step { device, up }, device, display);
    }

    /// Mutes or unmutes `device` because of a key on `display`.
    pub(crate) fn toggle_mute(&mut self, device: Device, display: Option<DisplayId>) {
        self.request_from(AudioRequest::ToggleMute(device), device, display);
    }

    /// Sends a request for `device`, whose slider then shows on `display`.
    fn request_from(&mut self, request: AudioRequest, device: Device, display: Option<DisplayId>) {
        if self.requests.audio(request).is_some() {
            self.sound.stepped = display
                .filter(|display| self.panels.contains_key(display))
                .map(|display| (device, display));
        }
    }

    /// Turns the device whose icon is under the pointer in `display`'s sound section, at `slot`.
    pub(crate) fn sound_scrolled(
        &mut self,
        display: DisplayId,
        slot: Rect,
        scroll: &Scroll,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(density) = self
            .panels
            .get(&display)
            .map(|panel| panel.density(self.bar_density()))
        else {
            return;
        };
        let rtl = self.theme.is_rtl();
        let Some(device) = status::device_at(&self.status, density, slot, rtl, scroll.x) else {
            return;
        };
        let (steps, up) = self.sound.scrolled.steps(device, scroll);
        let now = Instant::now();
        if let Some(level) = self.status.level(device) {
            let overshoot = &mut self.sound.overshoot;
            overshoot.scrolled(device, level, steps, up, now);
        }
        if scroll.stop_y {
            self.sound.overshoot.lifted(now);
        }
        self.repaint_sound_popup(cx);
        for _ in 0..steps {
            self.step_volume(device, up, Some(display));
        }
    }

    /// Turns the output one step because a volume key was pressed or repeats on `display`.
    pub(crate) fn volume_key_pressed(
        &mut self,
        up: bool,
        display: Option<DisplayId>,
        cx: &mut ShellContext<'_>,
    ) {
        let device = Device::Sink;
        if let Some(level) = self.status.level(device) {
            let now = Instant::now();
            self.sound.overshoot.key_pressed(device, level, up, now);
        }
        self.repaint_sound_popup(cx);
        self.step_volume(device, up, display);
    }

    /// Lets go of the slider's handle, which a held volume key may keep past an end.
    pub(crate) fn volume_key_released(&mut self, cx: &mut ShellContext<'_>) {
        self.sound.overshoot.key_released();
        self.repaint_sound_popup(cx);
    }

    /// Draws the open popup again, to show a change of the overshoot.
    fn repaint_sound_popup(&self, cx: &mut ShellContext<'_>) {
        if let Some(popup) = &self.sound.popup {
            cx.mark_dirty(popup.surface);
        }
    }

    /// Where a change made without a key or the wheel shows: with the focused window, or on the first output.
    fn sound_display(&self, cx: &ShellContext<'_>) -> Option<DisplayId> {
        let focused = self.snapshot.focused;
        self.snapshot
            .windows
            .iter()
            .find(|window| Some(window.id) == focused)
            .and_then(|window| self.display_of_output(window.output, cx))
            .into_iter()
            .chain(cx.displays().iter().map(|display| display.id))
            .find(|display| self.panels.contains_key(display))
    }

    /// Opens the panel above `display`'s sound section, or closes it when it is open there.
    /// `keyboard` gives the first slider the keyboard.
    pub(crate) fn toggle_sound_panel(
        &mut self,
        display: DisplayId,
        keyboard: bool,
        cx: &mut ShellContext<'_>,
    ) {
        if self.sound.panel_open(display) {
            self.close_sound_popup(cx);
            return;
        }
        self.close_all_menus(cx);
        self.close_picker(cx);
        self.close_tray_drawer(cx);
        self.open_sound_popup(Kind::Panel, display, cx);
        // Loaded ahead, so the applications don't show without them at first.
        self.queue_sound_app_icons(cx);
        if keyboard
            && let Some(popup) = &mut self.sound.popup
            && let Some((device, _)) = rows(popup.kind, &self.status).first()
        {
            popup.focus = Some(view::slider_name(*device));
        }
    }

    fn open_sound_popup(&mut self, kind: Kind, display: DisplayId, cx: &mut ShellContext<'_>) {
        self.close_sound_popup(cx);
        self.hide_bar_tooltip(cx);
        let Some(placement) = self.sound_placement(kind, display, cx) else {
            return;
        };
        let shaped = self.shaped_panels() && self.theme.transparency != Transparency::Opaque;
        let radius = if shaped { PANEL_RADIUS } else { 0 };
        let keyboard = match kind {
            Kind::Volume(_) => LayerKeyboard::None,
            Kind::Panel | Kind::Apps(_) => LayerKeyboard::Exclusive,
        };
        let surface = cx.open_layer(popup_layer_spec(
            display,
            kind.namespace(),
            placement.surface,
            keyboard,
            Some(rounded_rect_region(placement.panel, radius)),
            self.strings().a11y_sound.clone(),
            true,
            true,
        ));
        self.sound.next_id = self.sound.next_id.wrapping_add(1);
        let id = self.sound.next_id;
        self.surface_roles.insert(surface, SurfaceRole::Sound(id));
        self.sound.popup = Some(SoundPopup {
            id,
            kind,
            previous: Previous::of(&self.status),
            previous_apps: HashMap::new(),
            display,
            surface,
            placement,
            motion: None,
            turn: None,
            shaped,
            host: WidgetHost::new(
                self.surface_theme(display, kind.namespace(), cx),
                self.preferences.reduced_motion,
            ),
            size: (placement.surface.width, placement.surface.height),
            scale: 1.0,
            pointer_inside: false,
            hovered_app: None,
            focus: None,
        });
        self.refresh_status_tiles(cx);
    }

    pub(crate) fn close_sound_popup(&mut self, cx: &mut ShellContext<'_>) {
        if let Some(popup) = self.sound.popup.take() {
            if popup.kind.is_panel() {
                self.hide_sound_tooltip(cx);
            }
            self.dismiss_surface(popup.surface, cx);
            self.refresh_status_tiles(cx);
        }
    }

    /// Closes the panel and leaves a volume slider alone.
    pub(crate) fn close_sound_panel(&mut self, cx: &mut ShellContext<'_>) {
        if self.sound.panel_display().is_some() {
            self.close_sound_popup(cx);
        }
    }

    /// Forgets the popup when the compositor closed its surface.
    pub(crate) fn sound_window_closed(&mut self, surface: SurfaceId, cx: &mut ShellContext<'_>) {
        if self
            .sound
            .popup
            .take_if(|popup| popup.surface == surface)
            .is_some()
        {
            self.hide_sound_tooltip(cx);
            self.refresh_status_tiles(cx);
        }
    }

    /// Lets each taskbar light its sound section while the panel is open above it.
    fn refresh_status_tiles(&self, cx: &mut ShellContext<'_>) {
        for panel in self.panels.values() {
            cx.mark_dirty(panel.surface);
        }
    }

    /// Hides the volume slider unless the pointer is using it.
    pub(crate) fn volume_hide_due(&mut self, cx: &mut ShellContext<'_>) {
        self.sound.hide_timer = None;
        if self
            .sound
            .popup
            .as_ref()
            .is_some_and(|popup| matches!(popup.kind, Kind::Volume(_)) && !popup.pointer_inside)
        {
            self.close_sound_popup(cx);
        }
    }

    fn schedule_volume_hide(&mut self, cx: &mut ShellContext<'_>) {
        if let Some(timer) = self.sound.hide_timer.take() {
            cx.cancel_timer(timer);
        }
        self.sound.hide_timer = Some(cx.schedule_after(VOLUME_SHOWN, TimerAction::VolumeHide));
    }

    /// Turns the open popup into `kind`'s. A volume slider glides over to its own icon as window
    /// previews do between applications, and the panel to the size of its other page. Reduced
    /// motion moves it at once.
    fn glide_sound_popup(&mut self, kind: Kind, display: DisplayId, cx: &mut ShellContext<'_>) {
        let Some(settled) = self.sound_placement(kind, display, cx) else {
            return;
        };
        let animate = !self.preferences.reduced_motion;
        let Some(popup) = &mut self.sound.popup else {
            return;
        };
        popup.kind = kind;
        if animate {
            let now = Instant::now();
            let drawn = popup.panel_at(now);
            let (motion, covering) = PanelMotion::start(popup.placement, drawn, settled, now);
            popup.motion = Some(motion);
            popup.placement = covering;
            cx.schedule_after(panel_motion::DURATION, TimerAction::SoundSettle(popup.id));
        } else {
            popup.motion = None;
            popup.placement = settled;
        }
        cx.place_layer(popup.surface, popup.placement.surface);
    }

    /// Turns the panel's page to the applications on `device`, if there are any. `keyboard` gives
    /// the way back the keyboard.
    pub(crate) fn show_sound_apps(
        &mut self,
        device: Device,
        keyboard: bool,
        cx: &mut ShellContext<'_>,
    ) {
        let apps = self.sound_apps(device);
        if apps.is_empty() {
            return;
        }
        self.turn_sound_page(Kind::Apps(device), keyboard.then_some(view::BACK), cx);
        if let Some(popup) = &mut self.sound.popup {
            popup.previous_apps.clear();
            popup.remember_apps(&apps);
        }
    }

    /// Turns the page back from the applications to the devices. `keyboard` gives the arrow that
    /// led to them the keyboard.
    pub(crate) fn leave_sound_apps(&mut self, keyboard: bool, cx: &mut ShellContext<'_>) {
        let popup = self.sound.popup.as_ref();
        if let Some(device) = popup.and_then(|popup| popup.kind.apps_device()) {
            let focus = keyboard.then(|| view::arrow_name(device));
            self.turn_sound_page(Kind::Panel, focus, cx);
        }
    }

    /// Slides the page of `kind` in over the one that shows.
    fn turn_sound_page(
        &mut self,
        kind: Kind,
        focus: Option<&'static str>,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(popup) = self
            .sound
            .popup
            .as_ref()
            .filter(|popup| popup.kind.is_panel())
        else {
            return;
        };
        let device = kind.apps_device().or(popup.kind.apps_device());
        let from = popup.turned(Instant::now());
        let display = popup.display;
        self.hide_sound_tooltip(cx);
        self.glide_sound_popup(kind, display, cx);
        if let Some(popup) = &mut self.sound.popup {
            popup.turn = device.map(|device| PageTurn { device, from });
            popup.focus = focus;
            cx.mark_dirty(popup.surface);
        }
    }

    /// The applications on `device`.
    fn sound_apps(&self, device: Device) -> Vec<App> {
        apps::grouped(
            self.status.streams(device),
            &self.catalog,
            &self.snapshot.windows,
        )
    }

    /// The icons of all applications with sound.
    pub(crate) fn sound_app_icons(&self) -> impl Iterator<Item = String> {
        [Device::Sink, Device::Source]
            .into_iter()
            .flat_map(|device| self.sound_apps(device))
            .map(|app| app.icon)
    }

    /// Loads the icons the open panel's applications need.
    fn queue_sound_app_icons(&mut self, cx: &mut ShellContext<'_>) {
        let panel = self.sound.panel_display();
        if let Some(scale) = panel.and_then(|display| Some(self.panels.get(&display)?.scale)) {
            let icons: Vec<String> = self.sound_app_icons().collect();
            self.queue_icons(icons, APP_ICON, scale, cx);
        }
    }

    /// Shows in the open panel that applications began or stopped using a device, or that one's
    /// volume or icon changed.
    pub(crate) fn sound_apps_changed(&mut self, cx: &mut ShellContext<'_>) {
        if self.sound.panel_display().is_none() {
            return;
        }
        self.queue_sound_app_icons(cx);
        let listed = self
            .sound
            .popup
            .as_ref()
            .and_then(|popup| popup.kind.apps_device());
        if let Some(device) = listed {
            let apps = self.sound_apps(device);
            let hovered_left = self.sound.popup.as_mut().is_some_and(|popup| {
                popup.remember_apps(&apps);
                let hovered = popup.hovered_app.as_ref();
                hovered.is_some_and(|key| apps.iter().all(|app| app.key != *key))
            });
            if hovered_left {
                self.hide_sound_tooltip(cx);
            }
        }
        self.refresh_sound_popup(cx);
    }

    /// Fits the popup's surface to its panel once its glide has ended.
    pub(crate) fn settle_sound_popup(&mut self, id: u64, cx: &mut ShellContext<'_>) {
        if let Some(popup) = self.sound.with_id(id)
            && let Some(motion) = popup
                .motion
                .take_if(|motion| !motion.is_moving(Instant::now()))
        {
            popup.turn = None;
            popup.placement = motion.settled;
            cx.place_layer(popup.surface, popup.placement.surface);
        }
    }

    /// Where a popup goes: centred above its device's icon, or the speaker for the panel, inside
    /// the work area. `None` when it would have nothing to show, as without the device whose
    /// applications it lists.
    fn sound_placement(
        &self,
        kind: Kind,
        display: DisplayId,
        cx: &ShellContext<'_>,
    ) -> Option<PopupSurface> {
        let rows = match kind {
            Kind::Volume(_) | Kind::Panel => {
                let rows = rows(kind, &self.status).len();
                (rows > 0).then_some(rows)?
            }
            Kind::Apps(device) => {
                self.status.level(device)?;
                self.sound_apps(device).len()
            }
        };
        let bar = self.panels.get(&display)?;
        let density = bar.density(self.bar_density());
        let work_area = self.work_area(display, cx)?;
        let (output_width, output_height) = self.output_size(display, cx)?;
        let rtl = self.theme.is_rtl();
        let device = match kind {
            Kind::Volume(device) => device,
            Kind::Panel | Kind::Apps(_) => Device::Sink,
        };
        // A bar too narrow for the status area leaves the popup at the end the area belongs to.
        let centre = bar.bar.sound.map_or_else(
            || if rtl { 0 } else { work_area.right() },
            |slot| status::icon_centre(&self.status, device, density, slot, rtl),
        );
        let (width, height) = panel_size(kind, &self.theme, rows);
        let panel = layout::menu_above(work_area, centre.saturating_sub(width / 2), width, height);
        let shaped = self.shaped_panels() && self.theme.transparency != Transparency::Opaque;
        let margin = if shaped { SHADOW_MARGIN } else { 0 };
        Some(layout::popup_surface(
            panel,
            margin,
            output_width,
            output_height,
        ))
    }

    /// Fits the open popup to the devices and applications there are and redraws it. Applications
    /// give way to the devices when theirs is gone.
    fn refresh_sound_popup(&mut self, cx: &mut ShellContext<'_>) {
        if let Some(popup) = &mut self.sound.popup
            && let Some(device) = popup.kind.apps_device()
            && self.status.level(device).is_none()
        {
            popup.kind = Kind::Panel;
            popup.turn = None;
            self.hide_sound_tooltip(cx);
        }
        let Some((kind, display)) = self
            .sound
            .popup
            .as_ref()
            .map(|popup| (popup.kind, popup.display))
        else {
            return;
        };
        let Some(placement) = self.sound_placement(kind, display, cx) else {
            self.close_sound_popup(cx);
            return;
        };
        if let Some(popup) = &mut self.sound.popup {
            let settled = popup
                .motion
                .map_or(popup.placement, |motion| motion.settled);
            if settled != placement {
                popup.motion = None;
                popup.turn = None;
                popup.placement = placement;
                cx.place_layer(popup.surface, placement.surface);
            }
            cx.mark_dirty(popup.surface);
        }
    }

    pub(crate) fn sound_pointer(
        &mut self,
        id: u64,
        event: PointerEvent,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(popup) = self.sound.with_id(id) else {
            return;
        };
        let left = matches!(event, PointerEvent::Leave);
        popup.pointer_inside = !left;
        popup.host.pointer(event, cx.text_mut());
        if popup.host.needs_paint() {
            cx.mark_dirty(popup.surface);
        }
        if left && matches!(popup.kind, Kind::Volume(_)) {
            self.schedule_volume_hide(cx);
        }
        self.track_hovered_app(event, cx);
        self.sound_messages(id, false, cx);
    }

    /// Starts and ends the tooltip that names the application whose icon is under the pointer.
    fn track_hovered_app(&mut self, event: PointerEvent, cx: &mut ShellContext<'_>) {
        let point = match event {
            PointerEvent::Enter { x, y } | PointerEvent::Motion { x, y } => Some((x, y)),
            PointerEvent::Leave | PointerEvent::Scroll(_) => None,
            // The pointer stays on the icon, which now needs no tooltip.
            PointerEvent::Press { .. } | PointerEvent::Release { .. } => {
                self.cancel_tooltip_timer(cx);
                self.hide_bar_tooltip(cx);
                return;
            }
        };
        let Some(popup) = self.sound.popup.as_ref() else {
            return;
        };
        let hovered = point
            .zip(popup.kind.apps_device())
            .and_then(|((x, y), device)| {
                self.sound_apps(device).into_iter().find(|app| {
                    let name = view::app_button_name(&app.key);
                    let shown = popup.host.visible_bounds_of(&name);
                    shown.is_some_and(|bounds| bounds.contains(x, y))
                })
            })
            .map(|app| app.key);
        if hovered == popup.hovered_app {
            return;
        }
        let id = popup.id;
        self.hide_sound_tooltip(cx);
        if hovered.is_some() {
            let shows = TimerAction::SoundTooltip(id);
            self.tooltip_timer = Some(cx.schedule_after(TOOLTIP_DELAY, shows));
        }
        if let Some(popup) = &mut self.sound.popup {
            popup.hovered_app = hovered;
        }
    }

    /// Names the application under the pointer above its icon.
    pub(crate) fn show_sound_tooltip(&mut self, id: u64, cx: &mut ShellContext<'_>) {
        let Some(popup) = self.sound.popup.as_ref().filter(|popup| popup.id == id) else {
            return;
        };
        let (Some(key), Some(device)) = (&popup.hovered_app, popup.kind.apps_device()) else {
            return;
        };
        let icon = popup.host.visible_bounds_of(&view::app_button_name(key));
        let app = self
            .sound_apps(device)
            .into_iter()
            .find(|app| app.key == *key);
        if let (Some(icon), Some(app)) = (icon.map(whole_rect), app) {
            let surface = popup.placement.surface;
            let anchor = Rect::new(
                surface.x + icon.x,
                surface.y + icon.y,
                icon.width,
                icon.height,
            );
            self.show_tooltip_above(popup.display, app.name, anchor, cx);
        }
    }

    /// Ends the tooltip in the panel and the wait for one.
    fn hide_sound_tooltip(&mut self, cx: &mut ShellContext<'_>) {
        if let Some(popup) = &mut self.sound.popup {
            popup.hovered_app = None;
        }
        self.cancel_tooltip_timer(cx);
        self.hide_bar_tooltip(cx);
    }

    pub(crate) fn sound_key(&mut self, id: u64, event: &KeyEvent, cx: &mut ShellContext<'_>) {
        let Some(popup) = self.sound.with_id(id) else {
            return;
        };
        if event.key == "escape" && event.widget.pressed {
            if popup.kind.apps_device().is_some() {
                self.leave_sound_apps(true, cx);
            } else {
                self.close_sound_popup(cx);
            }
            return;
        }
        popup.host.key(event, cx.text_mut());
        if popup.host.needs_paint() {
            cx.mark_dirty(popup.surface);
        }
        self.sound_messages(id, true, cx);
    }

    /// Runs the messages the widgets sent, then shows them what came of it. `keyboard` says whether
    /// a key made them.
    fn sound_messages(&mut self, id: u64, keyboard: bool, cx: &mut ShellContext<'_>) {
        let messages = self
            .sound
            .with_id(id)
            .map(|popup| popup.host.take_messages())
            .unwrap_or_default();
        if messages.is_empty() {
            return;
        }
        for message in messages {
            match message {
                SoundMessage::Volume(device, percent) => {
                    self.set_volume(device, percent, cx);
                }
                SoundMessage::ToggleMute(device) => {
                    self.requests.audio(AudioRequest::ToggleMute(device));
                }
                SoundMessage::ShowApps(device) => self.show_sound_apps(device, keyboard, cx),
                SoundMessage::Back => self.leave_sound_apps(keyboard, cx),
                SoundMessage::AppVolume(device, app, percent) => {
                    self.set_app_volume(device, &app, percent, cx);
                }
                SoundMessage::ToggleAppMute(device, app) => self.toggle_app_mute(device, &app, cx),
            }
        }
        self.sound_rebuild(id, Instant::now());
    }

    /// Sets `device` to `percent`, showing it before the server answers.
    fn set_volume(&mut self, device: Device, percent: u8, cx: &mut ShellContext<'_>) {
        let request = AudioRequest::SetVolume { device, percent };
        let Some(serial) = self.requests.audio(request) else {
            return;
        };
        self.status.expect_volume(device, percent, serial);
        self.refresh_panels(cx);
        self.refresh_sound_popup(cx);
    }

    fn sound_app(&self, device: Device, key: &str) -> Option<App> {
        self.sound_apps(device)
            .into_iter()
            .find(|app| app.key == key)
    }

    /// Sets all streams of an application on `device` to `percent`, showing it before the server
    /// answers.
    fn set_app_volume(
        &mut self,
        device: Device,
        key: &str,
        percent: u8,
        cx: &mut ShellContext<'_>,
    ) {
        let Some(app) = self.sound_app(device, key) else {
            return;
        };
        let request = AudioRequest::SetAppVolume {
            device,
            streams: app.streams.clone(),
            percent,
        };
        if let Some(serial) = self.requests.audio(request) {
            self.status
                .expect_app_volume(device, &app.streams, percent, serial);
            self.refresh_sound_popup(cx);
        }
    }

    /// Mutes all streams of an application on `device`, or unmutes them if they all are muted,
    /// showing it before the server answers.
    pub(crate) fn toggle_app_mute(&mut self, device: Device, key: &str, cx: &mut ShellContext<'_>) {
        let Some(app) = self.sound_app(device, key) else {
            return;
        };
        let muted = !app.level.muted;
        let request = AudioRequest::SetAppMuted {
            device,
            streams: app.streams.clone(),
            muted,
        };
        if let Some(serial) = self.requests.audio(request) {
            self.status
                .expect_app_muted(device, &app.streams, muted, serial);
            self.refresh_sound_popup(cx);
        }
    }

    /// Runs an assistive technology's `action` on an application's slider.
    pub(crate) fn sound_app_slider_a11y(
        &mut self,
        device: Device,
        key: &str,
        action: Action,
        cx: &mut ShellContext<'_>,
    ) {
        if let Some(app) = self.sound_app(device, key)
            && let Some(percent) = a11y_step(app.level, LOUDEST_APP, action)
        {
            self.set_app_volume(device, key, percent, cx);
        }
    }

    /// Runs an assistive technology's `action` on `device`'s slider.
    pub(crate) fn sound_slider_a11y(
        &mut self,
        device: Device,
        action: Action,
        cx: &mut ShellContext<'_>,
    ) {
        if let Some(level) = self.status.level(device)
            && let Some(percent) = a11y_step(level, 100, action)
        {
            self.set_volume(device, percent, cx);
        }
    }

    /// Toggles mute for an assistive technology's click on `device`'s button.
    pub(crate) fn sound_mute_a11y(&mut self, device: Device) {
        self.requests.audio(AudioRequest::ToggleMute(device));
    }

    /// Rebuilds the popup's widgets from the levels, so input before the next frame meets them,
    /// with the panel as drawn at `now`.
    fn sound_rebuild(&mut self, id: u64, now: Instant) {
        let Some(popup) = self.sound.popup.as_ref().filter(|popup| popup.id == id) else {
            return;
        };
        let theme = self.surface_theme_for_display(popup.display, popup.kind.namespace());
        // While the applications show, the devices are at most on their way in or out.
        let devices = match popup.kind {
            Kind::Volume(_) => popup.kind,
            Kind::Panel | Kind::Apps(_) => Kind::Panel,
        };
        let with_apps: Vec<Device> = [Device::Sink, Device::Source]
            .into_iter()
            .filter(|&device| !self.status.streams(device).is_empty())
            .collect();
        let apps = popup.apps_device().map(|device| {
            let apps = self.sound_apps(device).into_iter().map(|app| {
                let image = self.app_icon(&app.icon, APP_ICON, popup.scale);
                (app, image)
            });
            (device, apps.collect::<Vec<_>>())
        });
        let apps = apps.as_ref().map(|(device, apps)| AppPage {
            device: *device,
            apps,
            previous: &popup.previous_apps,
            // A low screen may leave less room than they take.
            height: match popup.kind {
                Kind::Apps(_) => popup.placement.panel.height,
                Kind::Volume(_) | Kind::Panel => {
                    panel_size(Kind::Apps(*device), &theme, apps.len()).1
                }
            },
        });
        let root = view(
            &DevicePage {
                kind: devices,
                rows: &rows(devices, &self.status),
                traces: Traces {
                    previous: popup.previous,
                    pushed: self.sound.overshoot.at(now),
                },
                with_apps: &with_apps,
            },
            apps.as_ref(),
            &Frame {
                size: popup.size,
                panel: popup.panel_at(now),
                turned: popup.turned(now),
            },
            &theme,
            self.strings(),
        );
        let reduced_motion = self.preferences.reduced_motion;
        if let Some(popup) = self.sound.with_id(id) {
            popup
                .host
                .view(root, &theme, popup.size, popup.scale, reduced_motion);
        }
    }

    /// Paints the popup and builds its accessibility tree.
    pub(crate) fn paint_sound(
        &mut self,
        id: u64,
        logical_size: (u32, u32),
        scale: f32,
        scene: &mut Scene,
        text: &mut TextSystem,
    ) -> PaintOutput {
        let Some(popup) = self.sound.with_id(id) else {
            return PaintOutput::default();
        };
        popup.size = logical_size;
        popup.scale = scale;
        let now = Instant::now();
        let gliding = popup.motion.is_some_and(|motion| motion.is_moving(now));
        let (display, kind, panel, shaped) =
            (popup.display, popup.kind, popup.panel_at(now), popup.shaped);
        let theme = self.surface_theme_for_display(display, kind.namespace());
        let radius = if shaped { PANEL_RADIUS } else { 0 };
        if shaped {
            glass::popup_shadow(scene, panel, radius);
        }
        glass::panel(scene, panel, &theme, theme.menu_fill, radius);
        let blur = if theme.transparency == Transparency::Opaque {
            BlurRequest::Off
        } else {
            self.popup_blur(panel, radius, shaped)
        };
        self.sound_rebuild(id, now);
        let Some(popup) = self.sound.with_id(id) else {
            return PaintOutput::default();
        };
        if let Some(name) = popup.focus.take() {
            popup.host.focus_named(name, text);
        }
        let frame = popup.host.paint(scene, text);
        let tree = self.sound_tree(logical_size, panel);
        PaintOutput {
            blur: Some(blur),
            reduced_motion: self.preferences.reduced_motion,
            animating: frame.animating || gliding,
            repaint_at: self
                .sound
                .overshoot
                .next_change(now)
                .into_iter()
                .chain(frame.repaint_at)
                .min(),
            input_region: InputRegionUpdate::Set(Some(rounded_rect_region(panel, radius))),
            a11y: tree,
            ..PaintOutput::default()
        }
    }

    fn sound_tree(&self, logical_size: (u32, u32), panel: Rect) -> Option<BuiltTree> {
        let popup = self.sound.popup.as_ref()?;
        let strings = self.strings();
        let mut tree = TreeBuilder::new(strings.a11y_sound.clone(), logical_size);
        let group_id = tree.alloc();
        tree.add_root_child(group_id);
        let mut children = Vec::new();
        let mut add = |node: Node, target| {
            let id = tree.alloc();
            tree.push(id, node);
            tree.bind_target(id, target);
            children.push(id);
        };
        for (device, level) in rows(popup.kind, &self.status) {
            if let Some(bounds) = popup.host.bounds_of(view::button_name(device)) {
                let label = view::button_label(strings, device, level.muted);
                add(button_node(label, bounds), A11yTarget::SoundMute(device));
            }
            if let Some(bounds) = popup.host.bounds_of(view::slider_name(device)) {
                let label = match device {
                    Device::Sink => strings.volume.as_str(),
                    Device::Source => strings.microphone.as_str(),
                };
                let mut node = slider_node(strings, label, level, 100, bounds);
                if matches!(popup.kind, Kind::Volume(_)) {
                    a11y::set_live_polite(&mut node);
                }
                add(node, A11yTarget::SoundSlider(device));
            }
            if let Some(bounds) = popup.host.bounds_of(view::arrow_name(device))
                && !self.status.streams(device).is_empty()
            {
                let label = view::apps_title(strings, device);
                add(button_node(label, bounds), A11yTarget::SoundApps(device));
            }
        }
        if let Some(device) = popup.kind.apps_device() {
            if let Some(bounds) = popup.host.bounds_of(view::BACK) {
                add(button_node(&strings.back, bounds), A11yTarget::SoundBack);
            }
            for app in self.sound_apps(device) {
                let button = view::app_button_name(&app.key);
                if let Some(bounds) = popup.host.visible_bounds_of(&button) {
                    let template = if app.level.muted {
                        &strings.unmute_app
                    } else {
                        &strings.mute_app
                    };
                    let label = Strings::fill(template, &[("app", &app.name)]);
                    let target = A11yTarget::SoundAppMute(device, app.key.clone());
                    add(button_node(&label, bounds), target);
                }
                let slider = view::app_slider_name(&app.key);
                if let Some(bounds) = popup.host.visible_bounds_of(&slider) {
                    let node = slider_node(strings, &app.name, app.level, LOUDEST_APP, bounds);
                    add(node, A11yTarget::SoundAppSlider(device, app.key));
                }
            }
        }
        let mut group = a11y::node(Role::Group, strings.a11y_sound.clone(), panel);
        group.set_children(children);
        tree.push(group_id, group);
        Some(tree.finish())
    }
}

/// Where an assistive technology's `action` takes a slider at `level` that ends at `loudest`.
fn a11y_step(level: Level, loudest: u8, action: Action) -> Option<u8> {
    let percent = u8::try_from(level.percent).unwrap_or(u8::MAX).min(loudest);
    match action {
        Action::Increment => Some(percent.saturating_add(A11Y_STEP).min(loudest)),
        Action::Decrement => Some(percent.saturating_sub(A11Y_STEP)),
        _ => None,
    }
}

fn button_node(label: &str, bounds: Bounds) -> Node {
    let mut node = a11y::node(Role::Button, label, whole_rect(bounds));
    a11y::clickable(&mut node);
    node
}

/// A slider from 0 to `loudest` percent.
fn slider_node(strings: &Strings, label: &str, level: Level, loudest: u8, bounds: Bounds) -> Node {
    let mut node = a11y::node(Role::Slider, label, whole_rect(bounds));
    node.set_min_numeric_value(0.0);
    node.set_max_numeric_value(f64::from(loudest));
    node.set_numeric_value(f64::from(level.percent));
    node.set_value(status::percent(strings, level.percent));
    node.add_action(Action::Increment);
    node.add_action(Action::Decrement);
    node
}

fn whole_rect(bounds: Bounds) -> Rect {
    Rect::new(
        layout::whole_pixels(bounds.x),
        layout::whole_pixels(bounds.y),
        layout::whole_pixels(bounds.width),
        layout::whole_pixels(bounds.height),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::Status;

    fn level(percent: u16) -> Level {
        Level {
            percent,
            muted: false,
        }
    }

    fn status() -> Status {
        let mut status = Status::default();
        status.volume = Some(level(40));
        status.microphone = Some(level(70));
        status
    }

    fn scroll(source: ScrollSource, unit: ScrollUnit, delta_y: f32, stop_y: bool) -> Scroll {
        Scroll {
            x: 0.0,
            y: 0.0,
            delta_x: 0.0,
            delta_y,
            unit,
            source,
            stop_x: false,
            stop_y,
            time_ms: 0,
        }
    }

    #[test]
    fn scrolling_adds_up_to_whole_steps() {
        let mut scrolled = Scrolled::default();
        let mut lines = |device, delta| {
            scrolled.steps(
                device,
                &scroll(ScrollSource::Wheel, ScrollUnit::Lines, delta, false),
            )
        };
        assert_eq!(lines(Device::Sink, -1.0), (1, true));
        assert_eq!(lines(Device::Sink, 2.0), (2, false));
        assert_eq!(lines(Device::Sink, 0.75).0, 0);
        assert_eq!(lines(Device::Sink, 0.5), (1, false));
        assert_eq!(lines(Device::Sink, -0.75).0, 0, "turning back starts over");
        assert_eq!(lines(Device::Source, -0.5).0, 0, "so does another device");
        assert_eq!(lines(Device::Source, -0.5), (1, true));
        assert_eq!(lines(Device::Sink, f32::MAX), (MAX_STEPS, false));
    }

    #[test]
    fn scrolling_past_an_end_keeps_the_handle_out_until_it_pauses() {
        let mut overshoot = Overshoot::default();
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let (full, empty) = (level(100), level(0));
        let output = Some((Device::Sink, SliderEnd::Finish));
        overshoot.scrolled(Device::Sink, level(98), 1, true, at(0));
        assert_eq!(overshoot.at(at(0)), None, "it only gets there");
        overshoot.scrolled(Device::Sink, full, 0, true, at(10));
        assert_eq!(overshoot.at(at(10)), None, "not a whole step yet");
        let there = 100 + u64::try_from(SLIDER_PUSH_TIME.as_millis()).expect("short");
        // One notch, then more, the first of them just after the handle turned back.
        for (millis, steps, back) in [
            (100, 1, there),
            (there + 20, 1, there + 170),
            (300, 0, 450),
            (440, 2, 590),
        ] {
            overshoot.scrolled(Device::Sink, full, steps, true, at(millis));
            assert_eq!(overshoot.at(at(millis)), output);
            assert_eq!(overshoot.at(at(back - 1)), output);
            assert_eq!(overshoot.next_change(at(millis)), Some(at(back)));
        }
        assert_eq!(overshoot.at(at(590)), None, "the scrolling paused");
        assert_eq!(overshoot.next_change(at(590)), None);
        overshoot.scrolled(Device::Sink, full, 0, true, at(600));
        assert_eq!(overshoot.at(at(600)), None, "less than a step starts none");

        overshoot.scrolled(Device::Sink, full, 1, true, at(1000));
        overshoot.scrolled(Device::Sink, full, 0, false, at(1010));
        assert_eq!(overshoot.at(at(1010)), output, "a finger trembles");
        overshoot.scrolled(Device::Sink, full, 1, false, at(1020));
        assert_eq!(overshoot.at(at(1020)), None, "turning back is fine");
        overshoot.scrolled(Device::Source, empty, 1, false, at(1030));
        let other = Some((Device::Source, SliderEnd::Start));
        assert_eq!(overshoot.at(at(1030)), other);
        overshoot.scrolled(Device::Source, level(140), 1, true, at(1040));
        let above = Some((Device::Source, SliderEnd::Finish));
        assert_eq!(overshoot.at(at(1040)), above, "set by a program");
    }

    #[test]
    fn the_handle_comes_back_once_the_fingers_lift() {
        let mut overshoot = Overshoot::default();
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        overshoot.scrolled(Device::Sink, level(100), 1, true, at(0));
        overshoot.scrolled(Device::Sink, level(100), 1, true, at(140));
        overshoot.lifted(at(200));
        assert_eq!(overshoot.at(at(200)), None);
        overshoot.scrolled(Device::Sink, level(100), 0, true, at(210));
        overshoot.lifted(at(220));
        assert_eq!(overshoot.at(at(220)), None, "it stays over");
        overshoot.scrolled(Device::Sink, level(100), 1, true, at(500));
        overshoot.lifted(at(510));
        let shows = |millis| overshoot.at(at(millis)).is_some();
        assert!(shows(510) && shows(609) && !shows(610), "a flick shows too");
    }

    #[test]
    fn a_held_volume_key_keeps_the_handle_out_until_it_is_let_go_of() {
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let press = |overshoot: &mut Overshoot, percent, up, millis| {
            overshoot.key_pressed(Device::Sink, level(percent), up, at(millis));
        };
        let mut overshoot = Overshoot::default();
        press(&mut overshoot, 98, true, 0);
        assert_eq!(overshoot.at(at(0)), None, "it only gets there");
        // The compositor repeats a held key after 400 ms and then every 80.
        for millis in [100, 500, 580, 660] {
            press(&mut overshoot, 100, true, millis);
            let output = Some((Device::Sink, SliderEnd::Finish));
            assert!((millis..millis + 450).all(|time| overshoot.at(at(time)) == output));
        }
        overshoot.key_released();
        assert_eq!(overshoot.at(at(670)), None, "back at once");

        // A tap, and quick ones as from a headphone's wheel.
        press(&mut overshoot, 0, false, 1000);
        overshoot.key_released();
        let there = Some((Device::Sink, SliderEnd::Start));
        assert_eq!(overshoot.at(at(1000)), there);
        assert_eq!(
            overshoot.next_change(at(1000)),
            Some(at(1000) + SLIDER_PUSH_TIME)
        );
        for millis in [1100, 1220, 1340] {
            press(&mut overshoot, 0, false, millis);
            overshoot.key_released();
            assert!((millis..millis + 149).all(|time| overshoot.at(at(time)) == there));
        }
        assert_eq!(overshoot.at(at(1490)), None);

        press(&mut overshoot, 100, true, 2000);
        press(&mut overshoot, 100, false, 2010);
        assert_eq!(overshoot.at(at(2010)), None, "the other key turns it back");
        press(&mut overshoot, 100, true, 3000);
        assert_eq!(overshoot.at(at(3550)), None, "a release that never came");
    }

    #[test]
    fn a_new_popup_slides_in_before_its_handle_moves() {
        let mut overshoot = Overshoot::default();
        let start = Instant::now();
        overshoot.scrolled(Device::Sink, level(100), 1, true, start);
        let pushed = overshoot;
        let opened = start + Duration::from_millis(10);
        overshoot.wait_for_popup(Device::Source, opened);
        overshoot.wait_for_popup(Device::Sink, start + Duration::from_secs(2));
        assert_eq!(overshoot, pushed, "another device, or long over");
        overshoot.lifted(opened);
        overshoot.wait_for_popup(Device::Sink, opened);
        assert_eq!(overshoot.at(opened), None);
        let there = opened + SLIDE_IN;
        assert_eq!(overshoot.next_change(opened), Some(there));
        assert!(overshoot.at(there).is_some());
        assert_eq!(overshoot.next_change(there), Some(there + SLIDER_PUSH_TIME));
    }

    #[test]
    fn a_touchpad_steps_by_distance_until_the_fingers_lift() {
        let mut scrolled = Scrolled::default();
        let mut pixels = |delta, stop| {
            scrolled.steps(
                Device::Sink,
                &scroll(ScrollSource::Finger, ScrollUnit::Pixels, delta, stop),
            )
        };
        assert_eq!(pixels(10.0, false).0, 0);
        assert_eq!(pixels(10.0, false), (1, true), "fingers moving up");
        assert_eq!(pixels(9.0, false).0, 0);
        assert_eq!(pixels(0.0, true).0, 0);
        assert_eq!(pixels(10.0, false).0, 0);
        assert_eq!(pixels(-20.0, false), (1, false), "fingers moving down");
    }

    #[test]
    fn a_wheel_without_notches_keeps_its_direction() {
        let pixels = |delta| {
            Scrolled::default().steps(
                Device::Sink,
                &scroll(ScrollSource::Wheel, ScrollUnit::Pixels, delta, false),
            )
        };
        assert_eq!(pixels(-15.0), (1, true));
        assert_eq!(pixels(15.0), (1, false));
    }

    #[test]
    fn the_volume_slider_shows_one_device_and_the_panel_both() {
        let devices = |kind, status: &Status| -> Vec<Device> {
            rows(kind, status)
                .into_iter()
                .map(|(device, _)| device)
                .collect()
        };
        assert_eq!(
            devices(Kind::Volume(Device::Sink), &status()),
            [Device::Sink]
        );
        assert_eq!(
            devices(Kind::Volume(Device::Source), &status()),
            [Device::Source]
        );
        assert_eq!(
            devices(Kind::Panel, &status()),
            [Device::Sink, Device::Source]
        );
        let mut no_output = status();
        no_output.volume = None;
        assert_eq!(devices(Kind::Volume(Device::Sink), &no_output), []);
        assert_eq!(devices(Kind::Panel, &no_output), [Device::Source]);
    }
}
