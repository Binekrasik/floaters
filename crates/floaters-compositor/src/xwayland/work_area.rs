//! Publish output work areas on the X root window. X11 clients such as Steam and other Chromium
//! and GTK apps place notifications and popups inside them, clear of panels.
use anyhow::{Context, Result};
use floaters_core::{Rect, WindowManager};
use smithay::reexports::x11rb::{
    connection::Connection,
    protocol::xproto::{Atom, AtomEnum, ConnectionExt as _, PropMode, Window},
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

/// Work areas in desktop coordinates, which are also the X11 root coordinates of Floaters'
/// windows. X11 clients see a single desktop.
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
    pub(crate) fn new(policy: &WindowManager) -> Option<Self> {
        let primary = policy.work_area(policy.primary_output()?)?;
        let outputs = policy
            .outputs()
            .filter_map(|output| policy.work_area(output))
            .flat_map(cardinals)
            .collect();
        Some(Self {
            primary: cardinals(primary),
            outputs,
        })
    }
}

/// X11 encodes the signed origin in CARDINAL fields, so a negative coordinate wraps.
fn cardinals(rect: Rect) -> [u32; 4] {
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
    net_workarea: Atom,
    gtk_workareas: Atom,
    published: Option<WorkAreas>,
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
        connection.flush().context("flush work area hints")?;
        Ok(Self {
            connection,
            root,
            net_workarea,
            gtk_workareas,
            published: None,
        })
    }

    /// Writes the areas unless they are already on the root window.
    pub(super) fn publish(&mut self, areas: WorkAreas) -> Result<()> {
        if self.published.as_ref() == Some(&areas) {
            return Ok(());
        }
        self.connection.change_property32(
            PropMode::REPLACE,
            self.root,
            self.net_workarea,
            AtomEnum::CARDINAL,
            &areas.primary,
        )?;
        self.connection.change_property32(
            PropMode::REPLACE,
            self.root,
            self.gtk_workareas,
            AtomEnum::CARDINAL,
            &areas.outputs,
        )?;
        self.connection.flush().context("flush work areas")?;
        self.published = Some(areas);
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
        assert_eq!(WorkAreas::new(&policy), None);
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
            WorkAreas::new(&policy),
            Some(WorkAreas {
                primary: [0, 0, 1920, 1040],
                outputs: vec![
                    (-1024_i32).cast_unsigned(),
                    (-200_i32).cast_unsigned(),
                    1024,
                    1280,
                    0,
                    0,
                    1920,
                    1040,
                ],
            })
        );
    }
}
