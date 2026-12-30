//! The applications the sound panel lists: one per application, however many streams it has.
use crate::{
    model::catalog::{Application, Catalog},
    status::audio::{AppStream, Level, Origin},
};
use floaters_desktop::icons::CANDIDATE_SEP;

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

/// The applications `streams` belong to, by name.
pub(super) fn grouped(streams: &[AppStream], catalog: &Catalog) -> Vec<App> {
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
                icon: icon(&stream.origin, entry),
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

fn icon(origin: &Origin, entry: Option<&Application>) -> String {
    let candidates = [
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
        let apps = grouped(&streams, &catalog);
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
        let apps = grouped(&streams, &Catalog::default());
        assert_eq!(apps.len(), streams.len());
        assert_eq!(apps[0].name, "#5");
    }
}
