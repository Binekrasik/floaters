//! AT-SPI2 accessibility bridge for interactive shell surfaces via `accesskit_unix`.
//!
//! Each interactive surface owns a [`SurfaceA11y`] whose tree is updated whenever the surface
//! paints. Incoming AT-SPI actions cross from the D-Bus thread on a bounded channel (capacity
//! [`ACTION_CAPACITY`], dropping newest when full so assistive traffic can never stall or grow
//! without bound) and wake the main `calloop` loop.
use crate::{
    model::groups::GroupKey, runtime::SurfaceId, start::TileRef, status::audio::Device,
    ui::layout::StartTab,
};
use accesskit::{
    Action, ActionHandler, ActionRequest, ActivationHandler, DeactivationHandler, Live, Node,
    NodeId, Rect as A11yRect, Role, Tree, TreeId, TreeUpdate,
};
use accesskit_unix::Adapter;
use smithay_client_toolkit::reexports::calloop::ping::Ping;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, PoisonError,
        mpsc::{self, Receiver, SyncSender},
    },
};
use thornyui::Rect;

/// Most AT-SPI actions queued before new ones are dropped.
const ACTION_CAPACITY: usize = 256;

/// Root `NodeId` of every surface's accessibility tree.
pub(crate) const ROOT_ID: NodeId = NodeId(1);

/// A semantic action triggered on a node through AT-SPI.
#[derive(Clone, Debug)]
pub(crate) enum A11yTarget {
    /// The taskbar itself, whose context menu holds its settings.
    Taskbar,
    TaskbarStart,
    TaskbarSearch,
    TaskbarApp(GroupKey),
    TaskbarOverflow,
    TaskbarShowDesktop,
    /// The chevron that opens the tray drawer.
    TrayChevron,
    /// The status area's sound section, which opens the sound panel.
    TaskbarSound,
    /// A device's mute button in the sound panel.
    SoundMute(Device),
    /// A device's volume slider.
    SoundSlider(Device),
    /// The arrow that lists the applications on a device.
    SoundApps(Device),
    /// The way back from them.
    SoundBack,
    /// An application's mute button, by its key.
    SoundAppMute(Device, String),
    /// An application's volume slider, by its key.
    SoundAppSlider(Device, String),
    /// A tray icon, by its address.
    TrayItem(String),
    MenuRow {
        menu_id: u64,
        index: usize,
    },
    PickerCard(usize),
    PickerClose(usize),
    StartSearch,
    StartClearQuery,
    StartTab(StartTab),
    StartApp {
        index: usize,
        selection: usize,
    },
    StartTile {
        tile: TileRef,
        desktop_id: String,
    },
}

/// An incoming AT-SPI action waiting for the main shell loop.
pub(crate) struct IncomingAction {
    pub(crate) surface: SurfaceId,
    pub(crate) request: ActionRequest,
}

/// Receives AT-SPI actions across all surfaces.
pub(crate) struct A11yInbox {
    sender: SyncSender<IncomingAction>,
    receiver: Receiver<IncomingAction>,
    ping: Ping,
}

impl A11yInbox {
    pub(crate) fn new(ping: Ping) -> Self {
        let (sender, receiver) = mpsc::sync_channel(ACTION_CAPACITY);
        Self {
            sender,
            receiver,
            ping,
        }
    }

    pub(crate) fn drain(&self) -> Vec<IncomingAction> {
        let mut out = Vec::new();
        while let Ok(action) = self.receiver.try_recv() {
            out.push(action);
        }
        out
    }

    pub(crate) fn create_surface(&self, surface: SurfaceId, title: String) -> SurfaceA11y {
        SurfaceA11y::new(surface, title, self.sender.clone(), self.ping.clone())
    }
}

/// A built accessibility snapshot for one frame of a surface.
pub(crate) struct BuiltTree {
    pub(crate) update: TreeUpdate,
    pub(crate) targets: HashMap<NodeId, A11yTarget>,
}

/// Incremental builder for one surface's AccessKit tree.
pub(crate) struct TreeBuilder {
    nodes: Vec<(NodeId, Node)>,
    root_children: Vec<NodeId>,
    next_id: u64,
    focus: NodeId,
    title: String,
    size: (u32, u32),
    targets: HashMap<NodeId, A11yTarget>,
}

impl TreeBuilder {
    pub(crate) fn new(title: impl Into<String>, size: (u32, u32)) -> Self {
        Self {
            nodes: Vec::new(),
            root_children: Vec::new(),
            next_id: 2,
            focus: ROOT_ID,
            title: title.into(),
            size,
            targets: HashMap::new(),
        }
    }

    pub(crate) fn alloc(&mut self) -> NodeId {
        let id = NodeId(self.next_id);
        self.next_id += 1;
        id
    }

    pub(crate) fn add_root_child(&mut self, id: NodeId) {
        self.root_children.push(id);
    }

    pub(crate) fn set_focus(&mut self, id: NodeId) {
        self.focus = id;
    }

    pub(crate) fn push(&mut self, id: NodeId, node: Node) {
        self.nodes.push((id, node));
    }

    pub(crate) fn bind_target(&mut self, id: NodeId, target: A11yTarget) {
        self.targets.insert(id, target);
    }

    pub(crate) fn finish(mut self) -> BuiltTree {
        let mut root = Node::new(Role::Window);
        root.set_label(self.title);
        root.set_bounds(A11yRect {
            x0: 0.0,
            y0: 0.0,
            x1: f64::from(self.size.0),
            y1: f64::from(self.size.1),
        });
        root.set_children(self.root_children);
        let mut nodes = Vec::with_capacity(self.nodes.len() + 1);
        nodes.push((ROOT_ID, root));
        nodes.append(&mut self.nodes);
        BuiltTree {
            update: TreeUpdate {
                nodes,
                tree: Some(Tree::new(ROOT_ID)),
                tree_id: TreeId::ROOT,
                focus: self.focus,
            },
            targets: self.targets,
        }
    }
}

/// Converts a shell [`Rect`] to AccessKit bounds.
pub(crate) fn bounds(rect: Rect) -> A11yRect {
    A11yRect {
        x0: f64::from(rect.x),
        y0: f64::from(rect.y),
        x1: f64::from(rect.right()),
        y1: f64::from(rect.bottom()),
    }
}

/// Helper to build a labeled node with optional bounds, click action and selection state.
pub(crate) fn node(role: Role, label: impl Into<String>, rect: Rect) -> Node {
    let mut n = Node::new(role);
    n.set_label(label.into());
    n.set_bounds(bounds(rect));
    n
}

/// Helper to set live-region politeness on a node.
pub(crate) fn set_live_polite(node: &mut Node) {
    node.set_live(Live::Polite);
}

/// Helper to register the standard click action on an interactive node.
pub(crate) fn clickable(node: &mut Node) {
    node.add_action(Action::Click);
}

struct Activation {
    latest: Arc<Mutex<TreeUpdate>>,
}

impl ActivationHandler for Activation {
    fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
        let guard = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        Some(guard.clone())
    }
}

struct Actions {
    surface: SurfaceId,
    sender: SyncSender<IncomingAction>,
    ping: Ping,
}

impl ActionHandler for Actions {
    fn do_action(&mut self, request: ActionRequest) {
        // Bounded queue: drop newest when full instead of stalling the D-Bus thread.
        if self
            .sender
            .try_send(IncomingAction {
                surface: self.surface,
                request,
            })
            .is_ok()
        {
            self.ping.ping();
        }
    }
}

struct Deactivation;

impl DeactivationHandler for Deactivation {
    fn deactivate_accessibility(&mut self) {}
}

/// One surface's AT-SPI2 adapter and action target lookup table.
pub(crate) struct SurfaceA11y {
    adapter: Adapter,
    latest: Arc<Mutex<TreeUpdate>>,
    targets: HashMap<NodeId, A11yTarget>,
}

impl SurfaceA11y {
    fn new(
        surface: SurfaceId,
        title: String,
        sender: SyncSender<IncomingAction>,
        ping: Ping,
    ) -> Self {
        let initial = TreeBuilder::new(title, (1, 1)).finish().update;
        let latest = Arc::new(Mutex::new(initial));
        let adapter = Adapter::new(
            Activation {
                latest: Arc::clone(&latest),
            },
            Actions {
                surface,
                sender,
                ping,
            },
            Deactivation,
        );
        Self {
            adapter,
            latest,
            targets: HashMap::new(),
        }
    }

    pub(crate) fn update(&mut self, built: BuiltTree) {
        self.targets = built.targets;
        {
            let mut guard = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
            *guard = built.update.clone();
        }
        let update = built.update;
        self.adapter.update_if_active(|| update);
    }

    pub(crate) fn set_focused(&mut self, focused: bool) {
        self.adapter.update_window_focus_state(focused);
    }

    pub(crate) fn target(&self, node: NodeId) -> Option<&A11yTarget> {
        self.targets.get(&node)
    }
}
