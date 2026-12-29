//! Raw Wayland transactions for the per-surface popup requests: dismissal, focus and previews.
use crate::{overlays::preview, protocols::shell_surface, state::tests::*};
use floaters_ipc::MAX_PREVIEW_CARDS;
use smithay::{
    output::{Output, PhysicalProperties, Subpixel},
    utils::{Point, Size},
};

// Objects 1 to 5 belong to `client_surface`; Wayland needs new IDs to arrive in sequence.
const SURFACE: u32 = 4;
const LAYER_SHELL: u32 = 6;
const EFFECTS_MANAGER: u32 = 7;
const LAYER_SURFACE: u32 = 8;
const EFFECTS: u32 = 9;

const SET_KEYBOARD_FOCUS: u32 = 6;
const DISMISS: u32 = 7;
const CLEAR_PREVIEWS: u32 = 4;
const ADD_PREVIEW: u32 = 5;

const TOP_LAYER: u32 = 2;
const OVERLAY_LAYER: u32 = 3;

struct Popup {
    wire: UnixStream,
    surface: WlSurface,
}

impl Popup {
    /// An overlay layer surface in `namespace` with an effects object, on its own wire.
    fn new(
        display: &mut Display<State>,
        state: &mut State,
        namespace: &str,
    ) -> anyhow::Result<Self> {
        Self::on_layer(display, state, namespace, OVERLAY_LAYER)
    }

    fn on_layer(
        display: &mut Display<State>,
        state: &mut State,
        namespace: &str,
        layer: u32,
    ) -> anyhow::Result<Self> {
        let (mut wire, surface, globals) = client_surface(display, state)?;
        bind_global(&mut wire, &globals, "zwlr_layer_shell_v1", 4, LAYER_SHELL)?;
        bind_global(
            &mut wire,
            &globals,
            "floaters_shell_surface_manager_v1",
            1,
            EFFECTS_MANAGER,
        )?;
        let mut text = namespace.as_bytes().to_vec();
        text.push(0);
        let length = u32::try_from(text.len())?;
        text.resize(text.len().next_multiple_of(4), 0);
        let size = 28 + u32::try_from(text.len())?;
        // get_layer_surface: new id, surface, no output, layer, namespace.
        let mut request = words(&[
            LAYER_SHELL,
            size << 16,
            LAYER_SURFACE,
            SURFACE,
            0,
            layer,
            length,
        ]);
        request.extend_from_slice(&text);
        wire.write_all(&request)?;
        // A surface anchored to no edges must say how big it is before it commits.
        wire.write_all(&words(&[LAYER_SURFACE, 16 << 16, 300, 220]))?;
        wire.write_all(&words(&[EFFECTS_MANAGER, (16 << 16) | 1, EFFECTS, SURFACE]))?;
        display.dispatch_clients(state)?;
        Ok(Self { wire, surface })
    }

    fn request(&mut self, opcode: u32, arguments: &[u32]) -> anyhow::Result<()> {
        let size = 8 + 4 * u32::try_from(arguments.len())?;
        let mut message = words(&[EFFECTS, (size << 16) | opcode]);
        message.extend_from_slice(&words(arguments));
        self.wire.write_all(&message)?;
        Ok(())
    }

    fn commit(&mut self) -> anyhow::Result<()> {
        self.wire.write_all(&words(&[SURFACE, (8 << 16) | 6]))?;
        Ok(())
    }
}

fn state_with_output(
    display: &Display<State>,
) -> anyhow::Result<(EventLoop<'static, State>, State)> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let output = Output::new(
        "test".to_owned(),
        PhysicalProperties {
            size: Size::from((0, 0)),
            subpixel: Subpixel::Unknown,
            make: "test".to_owned(),
            model: "test".to_owned(),
        },
    );
    state.test_layer_output = Some((
        floaters_core::OutputId(1),
        Rect::new(0, 0, 1280, 720)?,
        output,
    ));
    Ok((event_loop, state))
}

fn popup_entry<'a>(state: &'a State, popup: &Popup) -> &'a crate::protocols::layers::Layer {
    state
        .layers
        .iter()
        .find(|entry| entry.surface.wl_surface() == &popup.surface)
        .expect("the popup's layer exists")
}

fn mark_mapped(state: &mut State, popup: &Popup) {
    state
        .layers
        .iter_mut()
        .find(|entry| entry.surface.wl_surface() == &popup.surface)
        .expect("the popup's layer exists")
        .mapped = true;
}

fn interactive(state: &State, popup: &Popup) -> bool {
    popup_entry(state, popup).is_interactive()
}

#[test]
fn dismissing_a_submenu_leaves_its_parent_and_repeating_changes_nothing() -> anyhow::Result<()> {
    let mut display = Display::<State>::new()?;
    let (_event_loop, mut state) = state_with_output(&display)?;
    let mut root = Popup::new(&mut display, &mut state, "floaters-menu")?;
    let mut submenu = Popup::new(&mut display, &mut state, "floaters-menu")?;
    let mut replacement = Popup::new(&mut display, &mut state, "floaters-menu")?;
    for popup in [&root, &submenu, &replacement] {
        mark_mapped(&mut state, popup);
    }

    submenu.request(DISMISS, &[])?;
    display.dispatch_clients(&mut state)?;
    assert!(interactive(&state, &root), "the root menu stays open");
    assert!(!interactive(&state, &submenu), "the submenu starts closing");
    assert!(
        interactive(&state, &replacement),
        "the newest surface survives"
    );

    submenu.request(DISMISS, &[])?;
    display.dispatch_clients(&mut state)?;
    assert!(
        interactive(&state, &root),
        "a repeated request stays on its surface"
    );
    assert!(interactive(&state, &replacement));

    root.request(DISMISS, &[])?;
    display.dispatch_clients(&mut state)?;
    assert!(!interactive(&state, &root));
    assert!(interactive(&state, &replacement));
    replacement.request(DISMISS, &[])?;
    display.dispatch_clients(&mut state)?;
    assert!(!interactive(&state, &replacement));
    Ok(())
}

#[test]
fn a_stale_pickers_release_leaves_focus_with_its_replacement() -> anyhow::Result<()> {
    let mut display = Display::<State>::new()?;
    let (_event_loop, mut state) = state_with_output(&display)?;
    let mut old = Popup::new(&mut display, &mut state, "floaters-picker")?;
    let mut new = Popup::new(&mut display, &mut state, "floaters-picker")?;
    for popup in [&old, &new] {
        mark_mapped(&mut state, popup);
    }
    old.request(SET_KEYBOARD_FOCUS, &[1])?;
    new.request(SET_KEYBOARD_FOCUS, &[1])?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(state.shell_focus.as_ref(), Some(&new.surface));

    old.request(SET_KEYBOARD_FOCUS, &[0])?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        state.shell_focus.as_ref(),
        Some(&new.surface),
        "only the holder can release focus"
    );

    new.request(SET_KEYBOARD_FOCUS, &[0])?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(state.shell_focus, None);
    new.request(SET_KEYBOARD_FOCUS, &[0])?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        state.shell_focus, None,
        "repeating a release changes nothing"
    );
    Ok(())
}

#[test]
fn only_focusable_layers_may_take_focus_and_a_dead_surface_forgets_it() -> anyhow::Result<()> {
    let mut display = Display::<State>::new()?;
    let (_event_loop, mut state) = state_with_output(&display)?;
    let mut menu = Popup::new(&mut display, &mut state, "floaters-menu")?;
    menu.request(SET_KEYBOARD_FOCUS, &[1])?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        state.shell_focus, None,
        "menus hold exclusive grabs instead"
    );

    let mut taskbar = Popup::new(&mut display, &mut state, "floaters-taskbar")?;
    taskbar.request(SET_KEYBOARD_FOCUS, &[1])?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(state.shell_focus.as_ref(), Some(&taskbar.surface));
    // Destroying the layer surface must release the focus it held.
    taskbar
        .wire
        .write_all(&words(&[LAYER_SURFACE, (8 << 16) | 7]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(state.shell_focus, None);
    Ok(())
}

#[test]
fn previews_belong_to_the_surface_that_committed_them() -> anyhow::Result<()> {
    let mut display = Display::<State>::new()?;
    let (_event_loop, mut state) = state_with_output(&display)?;
    let mut old = Popup::new(&mut display, &mut state, "floaters-picker")?;
    let mut new = Popup::new(&mut display, &mut state, "floaters-picker")?;
    let slot = |window: u32, x: u32| [0, window, x, 0, 274, 150, 255];
    let window_ids = |surface: &WlSurface| -> Vec<u64> {
        shell_surface::previews(surface)
            .iter()
            .map(|slot| slot.window)
            .collect()
    };

    old.request(CLEAR_PREVIEWS, &[])?;
    old.request(ADD_PREVIEW, &slot(7, 0))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        window_ids(&old.surface),
        Vec::<u64>::new(),
        "previews wait for the commit that draws their cards"
    );
    old.commit()?;
    new.request(CLEAR_PREVIEWS, &[])?;
    new.request(ADD_PREVIEW, &slot(9, 10))?;
    new.commit()?;
    display.dispatch_clients(&mut state)?;

    assert_eq!(window_ids(&old.surface), vec![7]);
    assert_eq!(window_ids(&new.surface), vec![9]);

    // Dismissing the old picker neither moves its images nor touches its replacement's.
    mark_mapped(&mut state, &old);
    old.request(DISMISS, &[])?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(window_ids(&old.surface), vec![7]);
    assert_eq!(window_ids(&new.surface), vec![9]);

    new.request(CLEAR_PREVIEWS, &[])?;
    new.commit()?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(window_ids(&new.surface), Vec::<u64>::new());
    assert_eq!(window_ids(&old.surface), vec![7]);
    Ok(())
}

#[test]
fn a_surface_cannot_hold_more_previews_than_the_bound() -> anyhow::Result<()> {
    let mut display = Display::<State>::new()?;
    let (_event_loop, mut state) = state_with_output(&display)?;
    let mut picker = Popup::new(&mut display, &mut state, "floaters-picker")?;
    for window in 0..=u32::try_from(MAX_PREVIEW_CARDS)? {
        picker.request(ADD_PREVIEW, &[0, window, 0, 0, 1, 1, 255])?;
    }
    picker.commit()?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    let events = drain(&mut picker.wire)?;
    let error = events
        .as_chunks::<4>()
        .0
        .iter()
        .any(|word| u32::from_ne_bytes(*word) == EFFECTS);
    assert!(error, "the client receives a protocol error");
    assert!(shell_surface::previews(&picker.surface).len() <= MAX_PREVIEW_CARDS);
    Ok(())
}

#[test]
fn preview_opacity_saturates_at_opaque() -> anyhow::Result<()> {
    let mut display = Display::<State>::new()?;
    let (_event_loop, mut state) = state_with_output(&display)?;
    let mut picker = Popup::new(&mut display, &mut state, "floaters-picker")?;
    picker.request(ADD_PREVIEW, &[0, 1, 0, 0, 10, 10, 128])?;
    picker.request(ADD_PREVIEW, &[0, 2, 0, 0, 10, 10, 1000])?;
    picker.commit()?;
    display.dispatch_clients(&mut state)?;
    let opacities: Vec<u8> = shell_surface::previews(&picker.surface)
        .iter()
        .map(|slot| slot.opacity)
        .collect();
    assert_eq!(opacities, [128, 255]);
    Ok(())
}

#[test]
fn picker_slots_ignore_other_namespaces() -> anyhow::Result<()> {
    let mut display = Display::<State>::new()?;
    let (_event_loop, mut state) = state_with_output(&display)?;
    let mut menu = Popup::new(&mut display, &mut state, "floaters-menu")?;
    menu.request(ADD_PREVIEW, &[0, 1, 0, 0, 1, 1, 255])?;
    menu.commit()?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        preview::picker_slots(popup_entry(&state, &menu), Point::from((0, 0))),
        Vec::new()
    );
    assert!(!state.previews_shown());
    Ok(())
}

#[test]
fn whole_surface_blur_can_be_restored_after_opaque_mode() -> anyhow::Result<()> {
    let mut display = Display::<State>::new()?;
    let (_event_loop, mut state) = state_with_output(&display)?;
    let mut panel = Popup::new(&mut display, &mut state, "floaters-taskbar")?;
    panel.request(2, &[])?;
    panel.commit()?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        shell_surface::effects(&panel.surface).blur,
        shell_surface::Blur::Disabled
    );
    panel.request(8, &[])?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        shell_surface::effects(&panel.surface).blur,
        shell_surface::Blur::Disabled
    );
    panel.commit()?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        shell_surface::effects(&panel.surface).blur,
        shell_surface::Blur::Surface
    );
    Ok(())
}

#[test]
fn start_brings_the_taskbar_back_over_a_fullscreen_window() -> anyhow::Result<()> {
    let mut display = Display::<State>::new()?;
    let (_event_loop, mut state) = state_with_output(&display)?;
    let output = floaters_core::OutputId(1);
    let bounds = Rect::new(0, 0, 1280, 720)?;
    state.policy.add_output(output, bounds)?;
    let workspace = state.policy.workspace();
    let window = state.policy.create_window(output, workspace, bounds)?;

    let mut layer = |namespace| -> anyhow::Result<Popup> {
        let mut popup = Popup::on_layer(&mut display, &mut state, namespace, TOP_LAYER)?;
        popup.commit()?;
        display.dispatch_clients(&mut state)?;
        mark_mapped(&mut state, &popup);
        Ok(popup)
    };
    let taskbar = layer("floaters-taskbar")?;
    let panel = layer("other-panel")?;
    let visible = |state: &State, popup: &Popup| {
        crate::protocols::layers::layer_visible(
            popup_entry(state, popup),
            &state.layers,
            &state.policy,
        )
    };
    assert!(visible(&state, &taskbar));

    state.policy.set_fullscreen(window, true)?;
    assert!(!visible(&state, &taskbar));

    let mut start = Popup::new(&mut display, &mut state, "floaters-launcher")?;
    assert!(
        !visible(&state, &taskbar),
        "Start has nothing to show before it maps"
    );
    mark_mapped(&mut state, &start);
    assert!(visible(&state, &taskbar));
    assert!(!visible(&state, &panel), "other panels stay covered");

    start.request(DISMISS, &[])?;
    display.dispatch_clients(&mut state)?;
    assert!(!interactive(&state, &start));
    assert!(
        visible(&state, &taskbar),
        "the taskbar stays while Start fades out"
    );
    state.close_shell_popups();
    assert!(!visible(&state, &taskbar));
    Ok(())
}

#[test]
fn volume_keys_go_to_the_shell_only_while_it_has_a_taskbar() -> anyhow::Result<()> {
    use floaters_ipc::ShellShortcut::{VolumeDown, VolumeReleased, VolumeUp};
    use smithay::backend::input::KeyState;

    let mut display = Display::<State>::new()?;
    let (mut event_loop, mut state) = state_with_output(&display)?;
    let press = |state: &mut State, code: u32| {
        state.keyboard_input(code.into(), KeyState::Pressed, 0);
    };
    let release = |state: &mut State, code: u32| {
        state.keyboard_input(code.into(), KeyState::Released, 0);
    };
    press(&mut state, 123);
    release(&mut state, 123);
    assert!(state.shell_shortcuts.is_empty(), "applications get the key");

    let mut taskbar = Popup::on_layer(&mut display, &mut state, "floaters-taskbar", TOP_LAYER)?;
    taskbar.commit()?;
    display.dispatch_clients(&mut state)?;
    mark_mapped(&mut state, &taskbar);
    press(&mut state, 123);
    release(&mut state, 123);
    press(&mut state, 122);
    let sent = |state: &State| -> Vec<floaters_ipc::ShellShortcut> {
        state
            .shell_shortcuts
            .iter()
            .map(|event| event.shortcut)
            .collect()
    };
    assert_eq!(sent(&state), [VolumeUp, VolumeReleased, VolumeDown]);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while state.shell_shortcuts.len() < 5 && std::time::Instant::now() < deadline {
        event_loop.dispatch(Some(std::time::Duration::from_millis(50)), &mut state)?;
    }
    assert_eq!(
        sent(&state),
        [VolumeUp, VolumeReleased, VolumeDown, VolumeDown, VolumeDown],
        "a held key repeats"
    );
    release(&mut state, 122);
    while state.key_repeat.is_some() && std::time::Instant::now() < deadline {
        event_loop.dispatch(Some(std::time::Duration::from_millis(50)), &mut state)?;
    }
    assert_eq!(state.shell_shortcuts.len(), 6, "release ends the repeats");
    assert_eq!(sent(&state).last(), Some(&VolumeReleased));
    Ok(())
}
