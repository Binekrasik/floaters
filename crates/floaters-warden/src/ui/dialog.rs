//! The dialog: one layout shared by every step, styled after the Windows 10 credential dialogs.
//!
//! From top to bottom: a colored band naming the kind of request, the requester, the step's
//! title, body and fields, a collapsed details section and the buttons. The grant button stays
//! disabled for [`ARM_DELAY`] after each step appears, counted from `activated` for the first
//! step, so an Enter or click meant for something else cannot approve it. Escape always cancels.
use super::password::password_field;
use crate::{
    hub::Snapshot,
    prompt::{Action, Choice, Fields, Kind, Step},
    secret::SecretString,
};
use std::{cell::RefCell, rc::Rc, time::Duration};
use thornyui_app::{
    App, AppContext, AppEvent, Element, Key, TimerId, WidgetExt as _, WindowId,
    thornyui::{FontWeight, Rgba, Theme, ThemeOptions, Transparency, rgba, theme::ColorScheme},
    widgets::{
        Align, Insets, button, checkbox, container, hstack, multiline_text, radio, spacer, text,
        vstack,
    },
};

/// How long the grant button stays disabled after a step appears.
pub const ARM_DELAY: Duration = Duration::from_millis(500);
/// The dialog's logical width.
pub const WIDTH: f32 = 440.0;
/// The name of the element whose height the surface takes.
pub const CARD: &str = "card";
const SECRET_FIELD: &str = "secret";

/// What the dialog hands back to the runtime: the step revision it answers, and the action.
pub type Outbox = Rc<RefCell<Vec<(u64, Action)>>>;

/// Messages of the dialog.
#[derive(Clone, Debug)]
pub enum Message {
    /// The source replaced the step.
    Step(Box<Snapshot>),
    /// The compositor activated the prompt.
    Activated,
    /// The grant delay passed.
    Arm,
    /// Grant or submit.
    Submit,
    /// Deny, cancel or Escape.
    Cancel,
    /// A row of a pick step was selected.
    Pick(String),
    /// A choice changed: its ID and the selected option or `"true"`/`"false"`.
    Choice(String, String),
    /// The details section opened or closed.
    Details,
    /// A secret field changed.
    Edited,
    /// Caps Lock or the keyboard layout changed.
    Keyboard {
        /// Whether Caps Lock is on.
        caps_lock: bool,
        /// The active layout's name.
        layout: Option<String>,
    },
}

/// The dialog's state.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent pieces of dialog state"
)]
pub struct Dialog {
    snapshot: Snapshot,
    theme: Theme,
    activated: bool,
    armed: bool,
    arm_timer: Option<TimerId>,
    secret: Rc<RefCell<SecretString>>,
    confirmation: Rc<RefCell<SecretString>>,
    choices: Vec<(String, String)>,
    pick: Option<String>,
    details: bool,
    mismatch: bool,
    caps_lock: bool,
    layout: Option<String>,
    outbox: Outbox,
}

impl Dialog {
    /// A dialog showing `snapshot`, handing actions to `outbox`.
    pub fn new(snapshot: Snapshot, outbox: Outbox) -> Self {
        let mut dialog = Self {
            snapshot,
            theme: Theme::new(ThemeOptions {
                scheme: ColorScheme::Dark,
                transparency: Transparency::Opaque,
                ..ThemeOptions::default()
            }),
            activated: false,
            armed: false,
            arm_timer: None,
            secret: Rc::default(),
            confirmation: Rc::default(),
            choices: Vec::new(),
            pick: None,
            details: false,
            mismatch: false,
            caps_lock: false,
            layout: None,
            outbox,
        };
        dialog.reset_fields();
        dialog
    }

    fn reset_fields(&mut self) {
        self.secret.borrow_mut().clear();
        self.confirmation.borrow_mut().clear();
        self.mismatch = false;
        self.choices = match &self.snapshot.step {
            Step::Confirm { choices, .. } => choices.iter().map(initial).collect(),
            Step::Secret { choice, .. } => choice.iter().map(initial).collect(),
            _ => Vec::new(),
        };
        self.pick = match &self.snapshot.step {
            Step::Pick {
                selected, options, ..
            } => selected
                .clone()
                .or_else(|| options.first().map(|option| option.id.clone())),
            _ => None,
        };
    }

    /// Starts the grant delay for the step on screen.
    fn disarm(&mut self, cx: &mut AppContext<'_, Message>) {
        self.armed = false;
        if let Some(timer) = self.arm_timer.take() {
            cx.cancel_timer(timer);
        }
        if self.activated {
            self.arm_timer = Some(cx.after(ARM_DELAY, Message::Arm));
        }
        if matches!(self.snapshot.step, Step::Secret { .. }) {
            cx.focus(WindowId::MAIN, SECRET_FIELD);
        }
    }

    fn send(&self, action: Action) {
        self.outbox
            .borrow_mut()
            .push((self.snapshot.revision, action));
    }

    fn submit(&mut self) {
        if !self.armed {
            return;
        }
        let action = match &self.snapshot.step {
            Step::Confirm { .. } => Action::Submit(Fields {
                secret: None,
                choices: self.choices.clone(),
            }),
            Step::Secret {
                new_with_confirmation,
                ..
            } => {
                if *new_with_confirmation && *self.secret.borrow() != *self.confirmation.borrow() {
                    self.mismatch = true;
                    return;
                }
                self.confirmation.borrow_mut().clear();
                Action::Submit(Fields {
                    secret: Some(self.secret.borrow_mut().take()),
                    choices: self.choices.clone(),
                })
            }
            Step::Pick { .. } => match &self.pick {
                Some(pick) => Action::Pick(pick.clone()),
                None => return,
            },
            Step::Progress { .. } | Step::QrCode { .. } => return,
        };
        // One answer per step: the next step arms the button again.
        self.armed = false;
        self.send(action);
    }

    fn band_color(&self) -> Rgba {
        match self.snapshot.prompt.kind {
            Kind::Admin => rgba(0x0063_b1ff),
            Kind::Keyring => rgba(0x00_7a73ff),
            Kind::Permission => rgba(0x6b_3fa0ff),
            Kind::Passphrase => rgba(0x4a_5459ff),
            Kind::Passkey => rgba(0x10_7c10ff),
        }
    }

    fn fields(&self) -> Vec<Element<Message>> {
        let theme = &self.theme;
        let mut fields = Vec::new();
        match &self.snapshot.step {
            Step::Confirm { choices, .. } => {
                fields.extend(choices.iter().map(|choice| self.choice(choice)));
            }
            Step::Secret {
                label,
                echo,
                new_with_confirmation,
                error,
                choice,
                ..
            } => {
                fields.push(text(label.clone()).color(theme.text_secondary).into());
                fields.push(
                    password_field(Rc::clone(&self.secret), *echo)
                        .placeholder(label.clone())
                        .on_edit(Message::Edited)
                        .on_submit(Message::Submit)
                        .name(SECRET_FIELD),
                );
                if *new_with_confirmation {
                    fields.push(text("Type it again").color(theme.text_secondary).into());
                    fields.push(
                        password_field(Rc::clone(&self.confirmation), false)
                            .placeholder("Confirm")
                            .on_edit(Message::Edited)
                            .on_submit(Message::Submit)
                            .into(),
                    );
                }
                let mut warnings = Vec::new();
                if self.mismatch {
                    warnings.push(String::from("The two entries don't match."));
                } else if let Some(error) = error {
                    warnings.push(error.clone());
                }
                for warning in warnings {
                    fields.push(multiline_text(warning).color(theme.destructive).into());
                }
                if !*echo {
                    let mut status = Vec::new();
                    if self.caps_lock {
                        status.push(String::from("Caps Lock is on"));
                    }
                    if let Some(layout) = &self.layout {
                        status.push(format!("Keyboard: {layout}"));
                    }
                    if !status.is_empty() {
                        let color = if self.caps_lock {
                            theme.warning
                        } else {
                            theme.text_secondary
                        };
                        fields.push(text(status.join(" · ")).size(12.0).color(color).into());
                    }
                }
                fields.extend(choice.iter().map(|choice| self.choice(choice)));
            }
            Step::Pick { options, .. } => {
                for option in options {
                    let label = match &option.detail {
                        Some(detail) => format!("{} ({detail})", option.label),
                        None => option.label.clone(),
                    };
                    fields.push(
                        radio(label, self.pick.as_deref() == Some(option.id.as_str()))
                            .on_select(Message::Pick(option.id.clone()))
                            .into(),
                    );
                }
            }
            Step::Progress { .. } => {}
            Step::QrCode { data, .. } => {
                fields.push(
                    multiline_text(format!(
                        "A QR code of {} bytes belongs here. Drawing QR codes isn't built yet.",
                        data.len()
                    ))
                    .color(theme.text_secondary)
                    .into(),
                );
            }
        }
        fields
    }

    fn choice(&self, choice: &Choice) -> Element<Message> {
        let selected = self
            .choices
            .iter()
            .find(|(id, _)| *id == choice.id)
            .map_or(choice.initial.as_str(), |(_, option)| option.as_str());
        if choice.options.is_empty() {
            let id = choice.id.clone();
            return checkbox(choice.label.clone(), selected == "true")
                .on_toggle(move |on| Message::Choice(id.clone(), on.to_string()))
                .into();
        }
        let mut rows = vec![Element::from(text(choice.label.clone()))];
        rows.extend(choice.options.iter().map(|(option, label)| {
            Element::from(
                radio(label.clone(), selected == option)
                    .on_select(Message::Choice(choice.id.clone(), option.clone())),
            )
        }));
        vstack(rows).spacing(4.0).into()
    }

    fn buttons(&self) -> Element<Message> {
        let (grant, deny) = match &self.snapshot.step {
            Step::Confirm {
                grant_label,
                deny_label,
                ..
            } => (Some(grant_label.clone()), deny_label.clone()),
            Step::Secret { submit_label, .. } => {
                (Some(submit_label.clone()), String::from("Cancel"))
            }
            Step::Pick { .. } => (Some(String::from("Continue")), String::from("Cancel")),
            Step::Progress { .. } | Step::QrCode { .. } => (None, String::from("Cancel")),
        };
        let mut row = vec![Element::from(spacer())];
        if !deny.is_empty() {
            row.push(button(deny).on_press(Message::Cancel).into());
        }
        if let Some(grant) = grant {
            let mut grant = button(grant).primary();
            if self.armed {
                grant = grant.on_press(Message::Submit);
            }
            row.push(grant.into());
        }
        hstack(row).spacing(8.0).into()
    }

    fn details(&self) -> Vec<Element<Message>> {
        let prompt = &self.snapshot.prompt;
        let mut rows: Vec<(String, String)> = prompt.details.clone();
        if let Some(sandbox) = &prompt.requester.sandbox_id {
            rows.push((String::from("Sandbox"), sandbox.clone()));
        }
        if let Some(pid) = prompt.requester_pid {
            rows.push((String::from("Process"), pid.to_string()));
        }
        if rows.is_empty() {
            return Vec::new();
        }
        let toggle = if self.details {
            "Hide details"
        } else {
            "Show details"
        };
        let mut elements = vec![
            hstack([
                Element::from(button(toggle).on_press(Message::Details)),
                spacer().into(),
            ])
            .into(),
        ];
        if self.details {
            elements.extend(rows.into_iter().map(|(key, value)| {
                Element::from(
                    multiline_text(format!("{key}: {value}"))
                        .size(12.0)
                        .color(self.theme.text_secondary),
                )
            }));
        }
        elements
    }
}

fn initial(choice: &Choice) -> (String, String) {
    (choice.id.clone(), choice.initial.clone())
}

fn step_body(step: &Step) -> &str {
    match step {
        Step::Confirm { body, .. }
        | Step::Secret { body, .. }
        | Step::Pick { body, .. }
        | Step::Progress { body, .. }
        | Step::QrCode { body, .. } => body,
    }
}

impl App for Dialog {
    type Message = Message;

    fn update(&mut self, message: Message, cx: &mut AppContext<'_, Message>) {
        match message {
            Message::Step(snapshot) => {
                self.snapshot = *snapshot;
                self.reset_fields();
                self.disarm(cx);
            }
            Message::Activated => {
                if !self.activated {
                    self.activated = true;
                    self.disarm(cx);
                }
            }
            Message::Arm => {
                self.arm_timer = None;
                self.armed = true;
            }
            Message::Submit => self.submit(),
            Message::Cancel => self.send(Action::Cancel),
            Message::Pick(id) => self.pick = Some(id),
            Message::Choice(id, option) => {
                match self.choices.iter_mut().find(|(choice, _)| *choice == id) {
                    Some((_, selected)) => *selected = option,
                    None => self.choices.push((id, option)),
                }
            }
            Message::Details => self.details = !self.details,
            Message::Edited => self.mismatch = false,
            Message::Keyboard { caps_lock, layout } => {
                self.caps_lock = caps_lock;
                self.layout = layout;
            }
        }
    }

    fn view(&self, _window: WindowId) -> Element<Message> {
        let theme = &self.theme;
        let prompt = &self.snapshot.prompt;
        let white = rgba(0xffff_ffff);
        let band = container(hstack([
            Element::from(
                text(prompt.kind.label())
                    .weight(FontWeight::BOLD)
                    .color(white),
            ),
            spacer().into(),
        ]))
        .padding(Insets::symmetric(12.0, 20.0))
        .background(self.band_color());
        let mut body = vec![
            Element::from(text(prompt.requester.name.clone()).color(theme.text_secondary)),
            text(self.snapshot.step.title().to_owned())
                .size(20.0)
                .weight(FontWeight::MEDIUM)
                .into(),
        ];
        let explanation = step_body(&self.snapshot.step);
        if !explanation.is_empty() {
            body.push(multiline_text(explanation.to_owned()).into());
        }
        body.extend(self.fields());
        body.extend(self.details());
        body.push(self.buttons());
        let card = vstack([
            Element::from(band),
            vstack(body).spacing(12.0).padding(20.0).into(),
        ])
        .align(Align::Stretch);
        let card = container(card)
            .width(WIDTH)
            .background(theme.menu_fill)
            .border(1.0, theme.outline)
            .radius(8.0)
            .clip(true)
            .name(CARD);
        // The spacer takes whatever height the surface has beyond the card, so the card keeps
        // its natural height and the runtime can size the surface to it.
        vstack([card, spacer().into()]).into()
    }

    fn event(&self, _window: WindowId, event: &AppEvent) -> Option<Message> {
        match event {
            AppEvent::Key(key) if key.pressed && !key.repeat => match key.key {
                Key::Escape => Some(Message::Cancel),
                Key::Enter => Some(Message::Submit),
                _ => None,
            },
            _ => None,
        }
    }

    fn theme(&self, _window: WindowId) -> Theme {
        self.theme.clone()
    }
}
