//! Publish output work areas on the X root window. X11 clients such as Steam and other Chromium
//! and GTK apps place notifications and popups inside them, clear of panels.
use super::screen_change::ScreenChange;
use crate::config::schema::Scale;
use anyhow::{Context, Result};
use floaters_core::{Rect, WindowManager};
use smithay::{
    reexports::x11rb::{
        self,
        connection::Connection,
        protocol::xproto::{
            Atom, AtomEnum, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, PropMode,
            StackMode, Window, WindowClass,
        },
        rust_connection::RustConnection,
        wrapper::ConnectionExt as _,
    },
    utils::{Logical, Point},
};

/// Work areas in X11 root coordinates, which start at the desktop's top left corner and are
/// multiplied by the X11 scale. X11 clients see a single desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkAreas {
    /// `_NET_WORKAREA`: the primary output's work area. Chromium applies this rectangle only to
    /// the one output that contains it, which keeps other outputs whole.
    primary: [u32; 4],
    /// `_GTK_WORKAREAS_D0`: one rectangle per output, read by GTK and Chromium in preference
    /// to `_NET_WORKAREA`.
    outputs: Vec<u32>,
}

impl WorkAreas {
    /// `None` without outputs.
    pub(crate) fn new(
        policy: &WindowManager,
        scale: Scale,
        origin: Point<i32, Logical>,
    ) -> Option<Self> {
        let primary = policy.work_area(policy.primary_output()?)?;
        let outputs = policy
            .outputs()
            .filter_map(|output| policy.work_area(output))
            .flat_map(|rect| cardinals(rect, scale, origin))
            .collect();
        Some(Self {
            primary: cardinals(primary, scale, origin),
            outputs,
        })
    }
}

/// `rect` in X11 coordinates, as the CARDINAL fields X11 encodes them in.
fn cardinals(rect: Rect, scale: Scale, origin: Point<i32, Logical>) -> [u32; 4] {
    let rect = crate::protocols::xdg_output::client_rect(rect, origin, scale.factor());
    [
        rect.x().cast_unsigned(),
        rect.y().cast_unsigned(),
        rect.width(),
        rect.height(),
    ]
}

/// A connection to the private X server for root-window properties that smithay's XWM does not
/// manage. Updates only queue requests, so the compositor never waits on Xwayland after setup.
pub(crate) struct RootProperties {
    connection: RustConnection,
    root: Window,
    /// Full-desktop override-redirect `InputOnly` shield mapped above X11 clients during
    /// compositor drags so moving a window off Xwayland's resting root pointer cannot
    /// synthesize `EnterNotify` on covered X11 windows underneath.
    shield: Window,
    net_workarea: Atom,
    gtk_workareas: Atom,
    published: Option<WorkAreas>,
    shield_mapped: bool,
    /// Tells clients that only watch `RandR` to re-read the work areas.
    screen_change: Option<ScreenChange>,
}

impl RootProperties {
    /// Connects and advertises the work area hints. Runs once Xwayland is ready, after the XWM
    /// has written `_NET_SUPPORTED`, which this extends.
    pub(super) fn connect(display_number: u32) -> Result<Self> {
        let (connection, screen) =
            smithay::reexports::x11rb::connect(Some(&format!(":{display_number}")))
                .context("connect to private X server for work areas")?;
        let root = connection
            .setup()
            .roots
            .get(screen)
            .context("X11 screen missing")?
            .root;
        let names = [
            "_NET_SUPPORTED",
            "_NET_WORKAREA",
            "_GTK_WORKAREAS",
            "_GTK_WORKAREAS_D0",
            "_NET_NUMBER_OF_DESKTOPS",
            "_NET_CURRENT_DESKTOP",
        ];
        let cookies = names
            .iter()
            .map(|name| connection.intern_atom(false, name.as_bytes()))
            .collect::<Result<Vec<_>, _>>()?;
        let atoms = cookies
            .into_iter()
            .map(|cookie| cookie.reply().map(|reply| reply.atom))
            .collect::<Result<Vec<_>, _>>()
            .context("intern work area atoms")?;
        let [
            supported,
            net_workarea,
            gtk_supported,
            gtk_workareas,
            desktops,
            current,
        ] = atoms[..]
        else {
            unreachable!("one atom per name");
        };
        connection.change_property32(
            PropMode::APPEND,
            root,
            supported,
            AtomEnum::ATOM,
            &[net_workarea, gtk_supported, desktops, current],
        )?;
        connection.change_property32(
            PropMode::REPLACE,
            root,
            desktops,
            AtomEnum::CARDINAL,
            &[1],
        )?;
        connection.change_property32(PropMode::REPLACE, root, current, AtomEnum::CARDINAL, &[0])?;
        let shield = connection
            .generate_id()
            .context("allocate X11 drag shield window id")?;
        connection.create_window(
            0,
            shield,
            root,
            0,
            0,
            32_767,
            32_767,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().override_redirect(1),
        )?;
        connection.flush().context("flush work area hints")?;
        let screen_change = ScreenChange::spawn(display_number)
            .inspect_err(|error| tracing::warn!(?error, "announce X11 work area changes"))
            .ok();
        Ok(Self {
            connection,
            root,
            shield,
            net_workarea,
            gtk_workareas,
            published: None,
            shield_mapped: false,
            screen_change,
        })
    }

    pub(super) fn is_shield(&self, window: Window) -> bool {
        self.shield == window
    }

    fn drain_incoming(&self) {
        while self.connection.poll_for_event().ok().flatten().is_some() {}
    }

    /// Maps the `InputOnly` shield above every X11 window while a compositor drag runs, so
    /// moving an X11 window off Xwayland's resting root pointer cannot deliver `EnterNotify`
    /// or `XI_Enter` to covered X11 windows underneath.
    pub(super) fn grab_pointer(&mut self) -> Result<()> {
        if self.shield_mapped {
            return Ok(());
        }
        self.drain_incoming();
        self.connection.configure_window(
            self.shield,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        )?;
        self.connection.map_window(self.shield)?;
        self.connection.flush().context("flush X11 drag shield")?;
        self.shield_mapped = true;
        Ok(())
    }

    /// Unmaps the `InputOnly` shield after a compositor drag ends, optionally warping the X11
    /// root pointer to the final compositor location first so unmapping enters the current X11
    /// target directly.
    pub(super) fn ungrab_pointer(&mut self, warp: Option<(i16, i16)>) -> Result<()> {
        if !self.shield_mapped {
            return Ok(());
        }
        self.drain_incoming();
        if let Some((x, y)) = warp {
            self.connection
                .warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, x, y)?;
        }
        self.connection.unmap_window(self.shield)?;
        self.connection
            .flush()
            .context("flush X11 drag shield unmap")?;
        self.shield_mapped = false;
        Ok(())
    }

    /// Writes the areas unless they are already on the root window. The per-output areas go
    /// first, so a client woken by the `_NET_WORKAREA` change reads both new values. `primary`
    /// names the output that becomes the `RandR` primary.
    pub(super) fn publish(&mut self, areas: WorkAreas, primary: Option<&str>) -> Result<()> {
        if self.published.as_ref() == Some(&areas) {
            return Ok(());
        }
        self.connection.change_property32(
            PropMode::REPLACE,
            self.root,
            self.gtk_workareas,
            AtomEnum::CARDINAL,
            &areas.outputs,
        )?;
        self.connection.change_property32(
            PropMode::REPLACE,
            self.root,
            self.net_workarea,
            AtomEnum::CARDINAL,
            &areas.primary,
        )?;
        self.connection.flush().context("flush work areas")?;
        self.published = Some(areas);
        if let Some(screen_change) = &self.screen_change {
            screen_change.announce(primary.map(ToOwned::to_owned));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use floaters_core::OutputId;

    #[test]
    fn work_areas_hold_the_primary_output_and_every_output() {
        let mut policy = WindowManager::new(1);
        let origin = (-1024, -200).into();
        assert_eq!(WorkAreas::new(&policy, Scale::ONE, origin), None);
        policy
            .add_output(OutputId(1), Rect::new(-1024, -200, 1024, 1280).unwrap())
            .unwrap();
        policy
            .add_output_with_work_area(
                OutputId(2),
                Rect::new(0, 0, 1920, 1080).unwrap(),
                Rect::new(0, 0, 1920, 1040).unwrap(),
            )
            .unwrap();
        assert_eq!(
            WorkAreas::new(&policy, Scale::ONE, origin),
            Some(WorkAreas {
                primary: [1024, 200, 1920, 1040],
                outputs: vec![0, 0, 1024, 1280, 1024, 200, 1920, 1040,],
            })
        );
    }

    #[test]
    fn work_areas_are_in_x11_coordinates() {
        let mut policy = WindowManager::new(1);
        policy
            .add_output_with_work_area(
                OutputId(1),
                Rect::new(0, 0, 1600, 900).unwrap(),
                Rect::new(0, 0, 1600, 853).unwrap(),
            )
            .unwrap();
        policy
            .add_output(OutputId(2), Rect::new(-1001, 0, 1001, 900).unwrap())
            .unwrap();
        let scale = Scale::from_units(144).expect("valid scale");
        let areas = WorkAreas::new(&policy, scale, (-1001, 0).into()).expect("outputs");
        assert_eq!(areas.primary, [1201, 0, 1920, 1024]);
        assert_eq!(areas.outputs[4..], [0, 0, 1201, 1080]);
    }
}
