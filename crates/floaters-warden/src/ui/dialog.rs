//! The dialog: one card layout shared by every step, in the `thornyui` dark theme.
//!
//! From top to bottom: a header with the kind's mark, the kind and the requester, which moves
//! the dialog when dragged; the step's title, body and fields; a collapsed details section; and
//! a footer with the buttons. The close button in the top right corner cancels, as Escape does. A password step with an [`Identity`] names the account it is for
//! and opens a list of the other accounts that may answer, plus "Other user", whose name the
//! user types. Hidden secrets show the keyboard layout at the end of their field, and a click
//! there switches to the next layout.
//!
//! The grant button stays disabled for [`ARM_DELAY`] after each step appears, counted from
//! `activated` for the first step, so an Enter or click meant for something else cannot approve
//! it. Escape always cancels.
use super::{
    password::password_field,
    widgets::{RowRole, account_row, frame, icons, mark},
};
use crate::{
    hub::Snapshot,
    prompt::{Action, Choice, Fields, Identity, Kind, Step},
    secret::SecretString,
};
use std::{cell::RefCell, rc::Rc, time::Duration};
use thornyui_app::{
    App, AppContext, AppEvent, Element, Key, TimerId, WidgetExt as _, WindowId,
    thornyui::{
        FontWeight, Icon, Rgba, Theme, ThemeOptions, Transparency, rgba, theme::ColorScheme,
    },
    widgets::{
        Align, Insets, WindowControl, button, checkbox, container, disclosure, drag_area, hstack,
        icon, multiline_text, radio, spacer, text, text_input, vstack, window_button,
    },
};

/// How long the grant button stays disabled after a step appears.
pub const ARM_DELAY: Duration = Duration::from_millis(500);
/// The card's logical width.
const CARD_WIDTH: f32 = 440.0;
/// The transparent space around the card for its shadow.
const MARGIN: f32 = 28.0;
/// The surface's logical width: the card and its shadow.
pub const WIDTH: f32 = CARD_WIDTH + 2.0 * MARGIN;
/// The name of the element whose height the surface takes.
pub const CARD: &str = "card";
/// Horizontal padding inside the card.
const PADDING: f32 = 24.0;
/// The close button's cell in the top right corner.
const CLOSE_WIDTH: f32 = 46.0;
const CLOSE_HEIGHT: f32 = 36.0;
const SECRET_FIELD: &str = "secret";
const OTHER_FIELD: &str = "other-user";
/// The footer's shade over the card fill.
const FOOTER_SHADE: u32 = 0x0000_0033;

/// What the dialog hands back to the runtime.
#[derive(Debug, Default)]
pub struct Outgoing {
    /// Answers for the hub: the step revision each answers, and the action.
    pub actions: Vec<(u64, Action)>,
    /// The keyboard layout the user switched to, for the compositor.
    pub layout: Option<u32>,
}

/// Where the dialog puts what it hands back to the runtime.
pub type Outbox = Rc<RefCell<Outgoing>>;

/// A keyboard layout of the keymap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The layout's name, such as "English (US)".
    pub name: String,
    /// Its short name for the switcher, such as "US".
    pub code: String,
}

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
    /// The account list opened or closed.
    Accounts,
    /// A listed account was picked, or "Other user" for `None`.
    Account(Option<String>),
    /// The typed account name changed.
    OtherName(String),
    /// The layout switcher was clicked.
    NextLayout,
    /// Caps Lock or the keyboard layouts changed.
    Keyboard {
        /// Whether Caps Lock is on.
        caps_lock: bool,
        /// The keymap's layouts.
        layouts: Vec<Layout>,
        /// The index of the active layout.
        active: usize,
    },
}

/// Who answers a password step with an [`Identity`].
#[derive(Clone, Debug, PartialEq, Eq)]
enum Picked {
    /// A listed account.
    Listed(String),
    /// An account whose name the user types.
    Other(String),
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
    picked: Option<Picked>,
    accounts: bool,
    details: bool,
    mismatch: bool,
    caps_lock: bool,
    layouts: Vec<Layout>,
    layout: usize,
    outbox: Outbox,
}

impl Dialog {
    /// A dialog showing `snapshot`, handing what the user did to `outbox`.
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
            picked: None,
            accounts: false,
            details: false,
            mismatch: false,
            caps_lock: false,
            layouts: Vec::new(),
            layout: 0,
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
        // The account the source now authenticates is the picked one, whichever the user chose
        // before; a refused typed name comes back as the same identity with an error.
        let identity = self.identity().cloned();
        self.picked = match (identity, self.picked.take()) {
            (Some(identity), Some(Picked::Other(name))) if name != identity.user => {
                Some(Picked::Other(name))
            }
            (Some(identity), _) => Some(Picked::Listed(identity.user)),
            (None, _) => None,
        };
        self.accounts = false;
    }

    fn identity(&self) -> Option<&Identity> {
        match &self.snapshot.step {
            Step::Secret { identity, .. } => identity.as_ref(),
            _ => None,
        }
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
        self.focus_field(cx);
    }

    /// Focuses the field the user types into next.
    fn focus_field(&self, cx: &mut AppContext<'_, Message>) {
        match (&self.snapshot.step, &self.picked) {
            (Step::Secret { .. }, Some(Picked::Other(name))) if name.is_empty() => {
                cx.focus(WindowId::MAIN, OTHER_FIELD);
            }
            (Step::Secret { .. }, _) => cx.focus(WindowId::MAIN, SECRET_FIELD),
            _ => {}
        }
    }

    fn send(&self, action: Action) {
        self.outbox
            .borrow_mut()
            .actions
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
                user: None,
            }),
            Step::Secret {
                new_with_confirmation,
                ..
            } => {
                if *new_with_confirmation && *self.secret.borrow() != *self.confirmation.borrow() {
                    self.mismatch = true;
                    return;
                }
                let user = match &self.picked {
                    Some(Picked::Listed(name)) => Some(name.clone()),
                    Some(Picked::Other(name)) if name.trim().is_empty() => return,
                    Some(Picked::Other(name)) => Some(name.trim().to_owned()),
                    None => None,
                };
                self.confirmation.borrow_mut().clear();
                Action::Submit(Fields {
                    secret: Some(self.secret.borrow_mut().take()),
                    choices: self.choices.clone(),
                    user,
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

    /// The header mark's icon and color for the prompt's kind.
    fn mark(&self) -> (Icon, Rgba) {
        match self.snapshot.prompt.kind {
            Kind::Admin => (icons::SHIELD, rgba(0xd9_7b2bff)),
            Kind::Keyring => (icons::KEY, rgba(0x1f_9a8eff)),
            Kind::Permission => (icons::LOCK, rgba(0x7b_5cc9ff)),
            Kind::Passphrase => (icons::KEY, rgba(0x55_6a78ff)),
            Kind::Passkey => (icons::KEY, rgba(0x2e_9446ff)),
        }
    }

    fn header(&self) -> Element<Message> {
        let theme = &self.theme;
        let prompt = &self.snapshot.prompt;
        let (glyph, color) = self.mark();
        let row = hstack([
            mark(glyph, color),
            vstack([
                Element::from(
                    text(prompt.kind.label())
                        .size(12.0)
                        .color(theme.text_secondary),
                ),
                text(prompt.requester.name.clone())
                    .weight(FontWeight::SEMIBOLD)
                    .into(),
            ])
            .spacing(2.0)
            .into(),
            spacer().into(),
        ])
        .spacing(12.0)
        .align(Align::Center);
        let title = drag_area(container(row).padding(Insets {
            top: 20.0,
            right: 0.0,
            bottom: 8.0,
            left: PADDING,
        }));
        // The close button sits in the corner as in a window's title bar; it cancels like
        // Escape, through close_requested.
        let close = container(window_button(WindowControl::Close))
            .width(CLOSE_WIDTH)
            .height(CLOSE_HEIGHT);
        hstack([Element::from(title), close.into()]).into()
    }

    /// The account the password is for, the list of the others and the typed name.
    fn accounts(&self, identity: &Identity) -> Vec<Element<Message>> {
        let unnamed = matches!(&self.picked, Some(Picked::Other(name)) if name.trim().is_empty());
        let (name, detail) = match &self.picked {
            Some(Picked::Other(_)) if unnamed => (
                String::from("Other user"),
                String::from("Type the user name below"),
            ),
            Some(Picked::Other(name)) => (name.trim().to_owned(), String::from("Other user")),
            Some(Picked::Listed(name)) => (name.clone(), account_detail(name)),
            None => (identity.user.clone(), account_detail(&identity.user)),
        };
        let mut current = account_row(
            name,
            detail,
            RowRole::Current {
                open: self.accounts,
            },
        )
        .on_press(Message::Accounts);
        if unnamed {
            current = current.unnamed();
        }
        let mut elements = vec![current.into()];
        if self.accounts {
            let mut rows: Vec<Element<Message>> = identity
                .users
                .iter()
                .map(|user| {
                    let picked = self.picked == Some(Picked::Listed(user.clone()));
                    account_row(user.clone(), String::new(), RowRole::Choice { picked })
                        .on_press(Message::Account(Some(user.clone())))
                        .into()
                })
                .collect();
            let other = matches!(self.picked, Some(Picked::Other(_)));
            rows.push(
                account_row(
                    "Other user",
                    String::new(),
                    RowRole::Other { picked: other },
                )
                .on_press(Message::Account(None))
                .into(),
            );
            elements.push(
                container(vstack(rows).spacing(2.0))
                    .padding(4.0)
                    .border(1.0, self.theme.control_border)
                    .radius(6.0)
                    .into(),
            );
        }
        if let Some(Picked::Other(name)) = &self.picked {
            elements.push(
                text_input("User name", name.clone())
                    .on_input(Message::OtherName)
                    .on_submit(Message::Submit)
                    .name(OTHER_FIELD),
            );
        }
        elements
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
                identity,
                ..
            } => {
                if let Some(identity) = identity {
                    fields.extend(self.accounts(identity));
                }
                let mut field = password_field(Rc::clone(&self.secret), *echo)
                    .placeholder(label.clone())
                    .on_edit(Message::Edited)
                    .on_submit(Message::Submit);
                if !*echo && let Some(layout) = self.layouts.get(self.layout) {
                    let next = (self.layouts.len() > 1).then_some(Message::NextLayout);
                    field = field.layout(layout.code.clone(), next);
                }
                fields.push(field.name(SECRET_FIELD));
                if *new_with_confirmation {
                    fields.push(
                        password_field(Rc::clone(&self.confirmation), false)
                            .placeholder("Type it again")
                            .on_edit(Message::Edited)
                            .on_submit(Message::Submit)
                            .into(),
                    );
                }
                if !*echo && self.caps_lock {
                    fields.push(notice(icons::CAPS_LOCK, "Caps Lock is on", theme.warning));
                }
                if self.mismatch {
                    fields.push(notice(
                        icons::ALERT,
                        "The two entries don't match.",
                        theme.destructive,
                    ));
                } else if let Some(error) = error {
                    fields.push(notice(icons::ALERT, error, theme.destructive));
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

    fn footer(&self) -> Element<Message> {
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
        container(hstack(row).spacing(8.0))
            .padding(Insets::symmetric(16.0, PADDING))
            .background(rgba(FOOTER_SHADE))
            .into()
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
        let mut elements = vec![
            hstack([
                Element::from(disclosure("Details", self.details).on_toggle(|_| Message::Details)),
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

/// A line of `color` text after `glyph`, for warnings and errors.
fn notice(glyph: Icon, message: &str, color: Rgba) -> Element<Message> {
    hstack([
        Element::from(icon(glyph, 16.0).color(color)),
        multiline_text(message.to_owned())
            .size(13.0)
            .color(color)
            .into(),
    ])
    .spacing(8.0)
    .align(Align::Center)
    .into()
}

/// The line under an account's name.
fn account_detail(name: &str) -> String {
    if name == "root" {
        String::from("Superuser account")
    } else {
        String::from("Local account")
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
            Message::Accounts => self.accounts = !self.accounts,
            Message::Account(user) => {
                self.picked = Some(match user {
                    Some(user) => Picked::Listed(user),
                    None => Picked::Other(String::new()),
                });
                self.accounts = false;
                self.focus_field(cx);
            }
            Message::OtherName(name) => {
                if let Some(Picked::Other(typed)) = &mut self.picked {
                    *typed = name;
                }
            }
            Message::NextLayout => {
                if !self.layouts.is_empty() {
                    let next = (self.layout + 1) % self.layouts.len();
                    if let Ok(next) = u32::try_from(next) {
                        self.outbox.borrow_mut().layout = Some(next);
                    }
                }
            }
            Message::Keyboard {
                caps_lock,
                layouts,
                active,
            } => {
                self.caps_lock = caps_lock;
                self.layouts = layouts;
                self.layout = active;
            }
        }
    }

    fn view(&self, _window: WindowId) -> Element<Message> {
        let theme = &self.theme;
        let mut body = vec![Element::from(
            text(self.snapshot.step.title().to_owned())
                .size(20.0)
                .weight(FontWeight::SEMIBOLD),
        )];
        let explanation = step_body(&self.snapshot.step);
        if !explanation.is_empty() {
            body.push(
                multiline_text(explanation.to_owned())
                    .color(theme.text_secondary)
                    .into(),
            );
        }
        let fields = self.fields();
        if !fields.is_empty() {
            body.push(
                container(vstack(fields).spacing(10.0).align(Align::Stretch))
                    .padding(Insets {
                        top: 6.0,
                        right: 0.0,
                        bottom: 0.0,
                        left: 0.0,
                    })
                    .into(),
            );
        }
        body.extend(self.details());
        let card = frame(
            vstack([
                self.header(),
                container(vstack(body).spacing(8.0).align(Align::Stretch))
                    .padding(Insets {
                        top: 8.0,
                        right: PADDING,
                        bottom: 20.0,
                        left: PADDING,
                    })
                    .into(),
                self.footer(),
            ])
            .align(Align::Stretch),
        );
        let card = container(container(card).width(CARD_WIDTH))
            .padding(MARGIN)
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

    /// The close button cancels the prompt; the window stays until the source ends it.
    fn close_requested(&mut self, _window: WindowId) -> bool {
        self.send(Action::Cancel);
        false
    }
}
