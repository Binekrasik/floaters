//! The compositor's own prompts: a window that stopped answering, a shortage of open files, and
//! leaving the session. Only one shows at a time, on one output.
//!
//! They are [`Dialog`]s, so they work while the shell and every client hang. While one shows, the
//! desktop gets no input.
use super::dialog::{Dialog, Tone, View, action, arrangement};
use crate::{
    config::schema::LayerBlur,
    outputs::layout::ScenePlacement,
    scene::{
        SceneElement,
        blur::{BackdropKey, Backdrops},
    },
    session::{
        logout,
        secure::{SNAPSHOT_BLUR, SNAPSHOT_DIM, SNAPSHOT_SATURATION},
    },
    state::State,
};
use floaters_core::{OutputId, Rect, WindowId};
use floaters_vulkan::{BlurSettings, VulkanRenderer};
use smithay::{
    backend::renderer::element::{
        Kind,
        solid::{SolidColorBuffer, SolidColorRenderElement},
    },
    utils::{Physical, Rectangle},
};
use std::{collections::HashMap, time::Instant};

/// The width of a prompt's card in logical pixels, where its output has the room.
const WIDTH: u32 = 440;
/// How dark the desktop behind the logging out screen is when nothing blurs it.
const UNBLURRED_DIM: f32 = 0.6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    /// Wait for an unresponsive window, acknowledge a warning or stay in the session.
    Dismiss,
    /// Force an unresponsive window to quit, log out, or stop waiting for apps to close.
    Confirm,
}

/// What the prompt is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PromptKind {
    /// The focused window's application stopped answering.
    Unresponsive(WindowId),
    /// The compositor came within [`crate::runtime::fd_limit::RESERVE`] descriptors of its limit.
    FileLimit,
    /// The user pressed the exit shortcut.
    Exit,
    /// The session waits for its apps to close; see [`crate::session::logout`].
    Logout,
}

impl PromptKind {
    /// Whether the prompt is about leaving the session. It then answers before the display
    /// confirmation card and shows above it.
    pub(crate) fn leaves_session(self) -> bool {
        matches!(self, Self::Exit | Self::Logout)
    }

    /// What Enter does while no button has the focus.
    pub(crate) fn default_choice(self) -> Option<Choice> {
        match self {
            Self::Unresponsive(_) | Self::FileLimit => Some(Choice::Dismiss),
            Self::Exit => Some(Choice::Confirm),
            // Another Enter after the one that logs out must not throw away unsaved work.
            Self::Logout => None,
        }
    }
}

pub(crate) struct Prompt {
    pub(crate) kind: PromptKind,
    /// The output the prompt is centred on.
    pub(crate) output: OutputId,
    pub(crate) rect: Rect,
    pub(crate) dialog: Dialog<Choice>,
    /// What darkens each output behind the logging out screen, kept so damage tracking sees one
    /// unchanging element.
    dims: HashMap<OutputId, SolidColorBuffer>,
}

impl Prompt {
    /// What the prompt draws on `output`, front to back. `size` is the output's logical size.
    pub(crate) fn elements(
        &mut self,
        renderer: &mut VulkanRenderer,
        output: OutputId,
        size: (i32, i32),
        placement: ScenePlacement,
        blur: &LayerBlur,
        backdrops: &mut Backdrops,
    ) -> Vec<SceneElement> {
        let settings = blur.settings();
        let screen = self.kind == PromptKind::Logout;
        let mut elements = Vec::new();
        if output == self.output {
            let blur = settings.map(|settings| (BackdropKey::Prompt, settings));
            elements = self
                .dialog
                .elements(renderer, self.rect, placement, blur, backdrops);
        }
        if screen {
            let dim = if settings.is_some() {
                SNAPSHOT_DIM
            } else {
                UNBLURRED_DIM
            };
            let color = [0.0, 0.0, 0.0, dim];
            let buffer = self
                .dims
                .entry(output)
                .or_insert_with(|| SolidColorBuffer::new(size, color));
            buffer.update(size, color);
            elements.push(
                SolidColorRenderElement::from_buffer(buffer, (0, 0), 1.0, 1.0, Kind::Unspecified)
                    .into(),
            );
            if settings.is_some()
                && let Some(settings) = screen_blur()
            {
                let region = Rectangle::<i32, Physical>::from_size(size.into());
                elements.extend(
                    backdrops
                        .element(BackdropKey::LogoutScreen, region, 0.0, settings, 1.0)
                        .map(SceneElement::from),
                );
            }
        }
        elements
    }
}

/// The blur behind the logging out screen, as strong as behind a secure prompt.
fn screen_blur() -> Option<BlurSettings> {
    let (size, passes) = SNAPSHOT_BLUR;
    BlurSettings::new(size, passes, SNAPSHOT_SATURATION, 1.0, [0.0; 3])
        .inspect_err(|error| tracing::warn!(?error, "blur the logging out screen"))
        .ok()
}

/// A prompt of a title, an explanation and buttons.
fn message(
    title: String,
    body: &'static str,
    buttons: Vec<(&'static str, Tone, Choice)>,
) -> View<Choice> {
    Box::new(move |theme| {
        let buttons = buttons
            .iter()
            .map(|(label, tone, choice)| action(label, *tone, *choice))
            .collect();
        arrangement(theme, &title, body, None, buttons)
    })
}

impl State {
    /// What a prompt about `kind` says.
    fn prompt_view(&self, kind: PromptKind) -> View<Choice> {
        match kind {
            PromptKind::Unresponsive(id) => {
                let title = self
                    .windows
                    .get(&id)
                    .map(|window| window.surface.metadata().0)
                    .filter(|title| !title.is_empty())
                    .map_or_else(
                        || "An app isn't responding".to_owned(),
                        |title| format!("“{title}” isn't responding"),
                    );
                message(
                    title,
                    "You can wait for it, or force it to quit and lose unsaved work.",
                    vec![
                        ("Wait", Tone::Primary, Choice::Dismiss),
                        ("Force quit", Tone::Destructive, Choice::Confirm),
                    ],
                )
            }
            PromptKind::FileLimit => message(
                "Out of open files".to_owned(),
                "Some apps may have lost their windows. Closing apps you don't need helps.",
                vec![("OK", Tone::Primary, Choice::Dismiss)],
            ),
            PromptKind::Exit => message(
                "Log out?".to_owned(),
                if self.windows.is_empty() {
                    "This ends your session."
                } else {
                    "Your open apps will be asked to close, so you can save your work first."
                },
                vec![
                    ("Cancel", Tone::Plain, Choice::Dismiss),
                    ("Log out", Tone::Primary, Choice::Confirm),
                ],
            ),
            PromptKind::Logout => logout::view(self.logout.as_ref()),
        }
    }

    /// A prompt about `kind` on `output`, or `None` when that can't show it.
    fn prompt_on(&self, kind: PromptKind, output: OutputId) -> Option<Prompt> {
        let area = self.policy.output_bounds(output)?;
        let mut dialog = Dialog::new(self.look.appearance(), WIDTH, self.prompt_view(kind));
        Some(Prompt {
            kind,
            output,
            rect: dialog.place(area)?,
            dialog,
            dims: HashMap::new(),
        })
    }

    /// The output for a prompt about the whole desktop: the one in use, or the primary one.
    fn desktop_prompt_output(&self) -> Option<OutputId> {
        [self.shortcut_output(), self.policy.primary_output()]
            .into_iter()
            .flatten()
            .find(|output| self.policy.output_bounds(*output).is_some())
    }

    /// Shows a prompt about the whole desktop; `false` when no output can show it.
    pub(crate) fn show_desktop_prompt(&mut self, kind: PromptKind) -> bool {
        let prompt = self
            .desktop_prompt_output()
            .and_then(|output| self.prompt_on(kind, output));
        let shows = prompt.is_some();
        if shows {
            self.show_prompt(prompt);
        }
        shows
    }

    /// Asks whether to log out; `false` when no output can show the question.
    pub(crate) fn show_exit_prompt(&mut self) -> bool {
        if self.session_prompt_open() {
            return true;
        }
        self.cancel_screenshot();
        self.finish_keyboard_layout(false);
        self.show_desktop_prompt(PromptKind::Exit)
    }

    /// Whether a prompt about leaving the session shows.
    pub(crate) fn session_prompt_open(&self) -> bool {
        self.recovery_prompt
            .as_ref()
            .is_some_and(|prompt| prompt.kind.leaves_session())
    }

    /// Replaces the prompt, taking input from the desktop while one shows.
    fn show_prompt(&mut self, prompt: Option<Prompt>) {
        self.recovery_prompt = prompt;
        if self.recovery_prompt.is_some() {
            self.look.refresh();
            self.finish_switcher(false);
            self.dismiss_overview();
            // On a locked session the pointer belongs to the lock screen above the prompt.
            if !self.is_locked() {
                self.cancel_pointer_input();
            }
            self.dialog_motion();
        }
        self.reconcile_focus();
        if self.recovery_prompt.is_none() {
            self.motion(self.pointer_location, self.clock.now().as_millis());
        }
        self.request_redraw();
    }

    /// Follows the windows and outputs the prompt depends on, and opens or closes the prompt
    /// about an unresponsive window.
    pub(crate) fn refresh_recovery_prompt(&mut self, now: Instant) {
        self.refresh_logout();
        if let Some(prompt) = &self.recovery_prompt
            && !matches!(prompt.kind, PromptKind::Unresponsive(_))
        {
            // These stay until answered, so they follow their output and leave one that is gone.
            let output = Some(prompt.output)
                .filter(|output| self.policy.output_bounds(*output).is_some())
                .or_else(|| self.desktop_prompt_output());
            if let Some(output) = output {
                self.centre_prompt(output);
            }
            return;
        }
        let next = self
            .policy
            .focused()
            .filter(|id| {
                self.policy.is_visible(*id)
                    && self
                        .windows
                        .get(id)
                        .is_some_and(|window| window.probe.prompts(now))
            })
            .and_then(|id| Some((id, self.policy.window(id)?.output())));
        match (next, &self.recovery_prompt) {
            (None, None) => {}
            (Some((id, output)), Some(prompt)) if prompt.kind == PromptKind::Unresponsive(id) => {
                self.centre_prompt(output);
            }
            _ => {
                let prompt = next
                    .and_then(|(id, output)| self.prompt_on(PromptKind::Unresponsive(id), output));
                self.show_prompt(prompt);
            }
        }
    }

    /// Centres the prompt on its output again after its content changed.
    pub(crate) fn recentre_prompt(&mut self) {
        if let Some(output) = self.recovery_prompt.as_ref().map(|prompt| prompt.output) {
            self.centre_prompt(output);
        }
    }

    /// Centres the prompt on `output`, if it isn't there already.
    fn centre_prompt(&mut self, output: OutputId) {
        let Some(area) = self.policy.output_bounds(output) else {
            return;
        };
        if let Some(prompt) = &mut self.recovery_prompt
            && let Some(rect) = prompt.dialog.place(area)
            && (output, rect) != (prompt.output, prompt.rect)
        {
            prompt.output = output;
            prompt.rect = rect;
            self.dialog_motion();
            self.request_redraw();
        }
    }

    /// Closes the prompt: an unresponsive window gets more time, a warning is acknowledged, and
    /// the session goes on.
    pub(crate) fn recovery_wait(&mut self) {
        // Nothing takes back that the session is already ending.
        if self.logout.as_ref().is_some_and(logout::Logout::is_ending) {
            return;
        }
        if let Some(prompt) = self.recovery_prompt.take() {
            match prompt.kind {
                PromptKind::Unresponsive(id) => {
                    if let Some(window) = self.windows.get_mut(&id) {
                        window.probe.wait(Instant::now());
                    }
                }
                PromptKind::Logout => self.logout = None,
                PromptKind::FileLimit | PromptKind::Exit => {}
            }
            // A window that stopped answering meanwhile gets its prompt now.
            self.refresh_recovery_prompt(Instant::now());
            self.reconcile_focus();
            self.motion(self.pointer_location, self.clock.now().as_millis());
            self.request_redraw();
        }
    }

    /// Does what the user chose on the prompt.
    pub(crate) fn answer_prompt(&mut self, choice: Choice) {
        let Some(kind) = self.recovery_prompt.as_ref().map(|prompt| prompt.kind) else {
            return;
        };
        match (kind, choice) {
            (PromptKind::Exit, Choice::Confirm) => self.log_out(),
            (PromptKind::Logout, Choice::Confirm) => self.exit_anyway(),
            (PromptKind::Unresponsive(id), Choice::Confirm) => {
                self.disconnect_window(id);
                self.recovery_wait();
            }
            (PromptKind::FileLimit, Choice::Confirm) | (_, Choice::Dismiss) => {
                self.recovery_wait();
            }
        }
    }
}
