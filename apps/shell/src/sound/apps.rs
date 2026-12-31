//! The applications the sound panel lists: one per application, however many streams it has.
use crate::{
    model::catalog::{Application, Catalog},
    status::audio::{AppStream, Level, Origin},
};
use floaters_desktop::icons::CANDIDATE_SEP;
use floaters_ipc::Window;

/// An application that plays on or records from a device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct App {
    /// Tells it from the others and stays the same while it runs.
    pub(super) key: String,
    pub(super) name: String,
    /// Icon names to try, for [`crate::app::Shell::app_icon`].
    pub(super) icon: String,
    /// Its loudest stream's volume; muted when all of its streams are.
    pub(super) level: Level,
    /// The server's numbers for its streams.
    pub(super) streams: Vec<u32>,
}

/// The applications `streams` belong to, by name. Those with a window among `windows` that brings
/// its own icon show that one.
pub(super) fn grouped(streams: &[AppStream], catalog: &Catalog, windows: &[Window]) -> Vec<App> {
    let mut apps: Vec<App> = Vec::new();
    for stream in streams {
        let entry = catalog_entry(&stream.origin, catalog);
        let key = key(stream, entry);
        if let Some(app) = apps.iter_mut().find(|app| app.key == key) {
            app.level.percent = app.level.percent.max(stream.level.percent);
            app.level.muted &= stream.level.muted;
            app.streams.push(stream.index);
        } else {
            apps.push(App {
                name: name(stream, entry),
                icon: icon(
                    &stream.origin,
                    entry,
                    own_icon(stream, entry, catalog, windows),
                ),
                key,
                level: stream.level,
                streams: vec![stream.index],
            });
        }
    }
    apps.sort_by_cached_key(|app| (app.name.to_lowercase(), app.key.clone()));
    apps
}

/// The installed application a stream says it belongs to. Its name and icon don't count: every
/// application built on Chromium or Electron may claim to be "Chromium".
fn catalog_entry<'a>(origin: &Origin, catalog: &'a Catalog) -> Option<&'a Application> {
    [&origin.id, &origin.binary]
        .into_iter()
        .flatten()
        .find_map(|candidate| catalog.resolve(candidate).ok().flatten())
}

fn key(stream: &AppStream, entry: Option<&Application>) -> String {
    if let Some(entry) = entry {
        return entry.id.clone();
    }
    let origin = &stream.origin;
    match (&origin.binary, &origin.name) {
        (None, None) => format!("#{}", stream.index),
        // Windows programs share Wine's executable, so the name has to tell them apart.
        (binary, name) => [binary, name]
            .map(|part| part.as_deref().unwrap_or(""))
            .join("\n"),
    }
}

fn name(stream: &AppStream, entry: Option<&Application>) -> String {
    let origin = &stream.origin;
    let name = entry
        .map(|entry| &entry.name)
        .or(origin.name.as_ref())
        .or(origin.binary.as_ref());
    name.map_or_else(
        || format!("#{}", stream.index),
        |name| thornyui::text::single_line(name),
    )
}

/// The window whose icon stands for the application of `stream`: the first opened of its windows
/// that brings an icon.
///
/// The process that plays tells an application without a desktop entry apart, such as a game that
/// runs in Java. One process can also show several applications, as a browser does for installed
/// web pages, so the windows that also go by the stream's name come first.
fn own_icon<'a>(
    stream: &AppStream,
    entry: Option<&Application>,
    catalog: &Catalog,
    windows: &'a [Window],
) -> Option<&'a Window> {
    let origin = &stream.origin;
    let is_named = |window: &&Window| match entry {
        Some(entry) => catalog
            .resolve(&window.app_id)
            .is_ok_and(|found| found.is_some_and(|found| found.id == entry.id)),
        None => [&origin.id, &origin.binary]
            .into_iter()
            .flatten()
            .any(|name| name.eq_ignore_ascii_case(&window.app_id)),
    };
    let of_process = origin.processes.iter().find_map(|process| {
        let owned: Vec<&Window> = windows
            .iter()
            .filter(|window| window.pid == Some(*process))
            .collect();
        (!owned.is_empty()).then_some(owned)
    });
    let candidates = of_process.unwrap_or_else(|| windows.iter().filter(is_named).collect());
    candidates
        .into_iter()
        .filter(|window| window.icon_name.is_some() || window.icon_path.is_some())
        .min_by_key(|window| (!is_named(window), window.id))
}

fn icon(origin: &Origin, entry: Option<&Application>, window: Option<&Window>) -> String {
    let candidates = [
        window.and_then(|window| window.icon_name.as_deref()),
        window.and_then(|window| window.icon_path.as_deref()),
        entry.and_then(|entry| entry.icon.as_deref()),
        entry.map(|entry| entry.id.as_str()),
        origin.icon.as_deref(),
        origin.id.as_deref(),
        origin.binary.as_deref(),
        origin.name.as_deref(),
    ];
    let candidates: Vec<&str> = candidates.into_iter().flatten().collect();
    candidates.join(&CANDIDATE_SEP.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::catalog::test_catalog;

    fn stream(index: u32, percent: u16, muted: bool, binary: &str, name: &str) -> AppStream {
        let given = |text: &str| (!text.is_empty()).then(|| text.to_owned());
        AppStream {
            index,
            level: Level { percent, muted },
            origin: Origin {
                binary: given(binary),
                name: given(name),
                ..Origin::default()
            },
        }
    }

    #[test]
    fn an_applications_streams_share_one_row_at_the_loudest() {
        let catalog = test_catalog(&[("org.mozilla.firefox", "Firefox", Some("firefox"))]);
        let streams = [
            stream(7, 40, true, "firefox", "AudioStream"),
            stream(8, 100, false, "mpv", "mpv"),
            stream(9, 130, false, "firefox", "Firefox"),
        ];
        let apps = grouped(&streams, &catalog, &[]);
        let rows: Vec<_> = apps
            .iter()
            .map(|app| (app.name.as_str(), app.level.percent, app.streams.as_slice()))
            .collect();
        assert_eq!(
            rows,
            [("Firefox", 130, &[7, 9][..]), ("mpv", 100, &[8][..])]
        );
        assert!(!apps[0].level.muted, "one of its streams is heard");
        assert_eq!(apps[0].key, "org.mozilla.firefox");
    }

    #[test]
    fn applications_that_share_a_name_or_an_executable_stay_apart() {
        let streams = [
            stream(1, 50, false, "electron-one", "Chromium"),
            stream(2, 60, false, "electron-two", "Chromium"),
            stream(3, 70, false, "wine64-preloader", "game.exe"),
            stream(4, 80, false, "wine64-preloader", "launcher.exe"),
            stream(5, 90, false, "", ""),
            stream(6, 95, false, "", ""),
        ];
        let apps = grouped(&streams, &Catalog::default(), &[]);
        assert_eq!(apps.len(), streams.len());
        assert_eq!(apps[0].name, "#5");
    }

    fn window(id: u64, app_id: &str, pid: u32, icon: Option<&str>) -> Window {
        Window {
            id,
            title: String::new(),
            app_id: app_id.to_owned(),
            workspace: 0,
            output: 1,
            geometry: [0, 0, 1, 1],
            minimized: false,
            placement: "floating".to_owned(),
            always_on_top: false,
            icon_name: None,
            icon_path: icon.map(|icon| format!("/icons/{icon}.png")),
            pid: Some(pid),
        }
    }

    /// The first icon that the only application of `stream` tries.
    fn first_icon(stream: AppStream, catalog: &Catalog, windows: &[Window]) -> String {
        let apps = grouped(&[stream], catalog, windows);
        let icon = apps[0].icon.split(CANDIDATE_SEP).next();
        icon.expect("a candidate").to_owned()
    }

    #[test]
    fn an_application_shows_the_icon_its_window_brings() {
        let catalog = test_catalog(&[("org.mozilla.firefox", "Firefox", Some("firefox"))]);
        let from = |processes: &[u32], binary| {
            let mut stream = stream(1, 50, false, binary, "Player");
            stream.origin.processes = processes.to_vec();
            stream
        };
        let icon = |stream, windows: &[Window]| first_icon(stream, &catalog, windows);

        let game = [window(2, "com.mojang.minecraft", 70, Some("grass"))];
        assert_eq!(icon(from(&[70], "java"), &game), "/icons/grass.png");
        assert_eq!(icon(from(&[71, 70], "java"), &game), "/icons/grass.png");
        assert_eq!(icon(from(&[90], "java"), &game), "java");
        let changed = [window(2, "com.mojang.minecraft", 70, Some("creeper"))];
        assert_eq!(icon(from(&[70], "java"), &changed), "/icons/creeper.png");

        // Its own window has no icon, so the launcher's isn't taken either.
        let launched = [
            window(1, "launcher", 60, Some("launcher")),
            window(2, "game", 70, None),
        ];
        assert_eq!(icon(from(&[70, 60], "java"), &launched), "java");

        // A sandboxed application is known by its name alone.
        let named = [window(3, "org.mozilla.Firefox", 80, Some("nightly"))];
        assert_eq!(icon(from(&[], "mpv"), &named), "mpv");
        let mut sandboxed = from(&[], "firefox-bin");
        sandboxed.origin.id = Some("org.mozilla.firefox".to_owned());
        assert_eq!(icon(sandboxed, &named), "/icons/nightly.png");

        // A web page installed from the browser shares its process.
        let pages = [
            window(4, "chrome-music", 80, Some("music")),
            window(5, "org.mozilla.firefox", 80, Some("browser")),
        ];
        let mut browser = from(&[80], "firefox-bin");
        browser.origin.id = Some("org.mozilla.firefox".to_owned());
        assert_eq!(icon(browser, &pages), "/icons/browser.png");
    }
}
