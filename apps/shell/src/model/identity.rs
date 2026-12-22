//! Maps windows to the taskbar identity that groups them.
use crate::model::catalog::Catalog;

/// What a window's app ID resolves to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Identity {
    /// A desktop entry, by ID.
    Desktop(String),
    /// A consistent app ID with no entry; windows sharing it group together.
    AppId(String),
    /// Nothing identifies this window, or several entries claim it; it stays separate.
    Window(u64),
}

/// Resolves `app_id` for window `id`, trying native IDs then X11 class mappings.
pub(crate) fn resolve(catalog: &Catalog, id: u64, app_id: &str) -> Identity {
    if app_id.is_empty() {
        return Identity::Window(id);
    }
    match catalog.resolve(app_id) {
        Ok(Some(application)) => Identity::Desktop(application.id.clone()),
        Ok(None) => Identity::AppId(app_id.to_owned()),
        Err(()) => Identity::Window(id),
    }
}
