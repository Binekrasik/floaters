//! Desktop entries: finding them in the data directories and reading their fields.
//!
//! Entries come from any package or the user, so every walk and read is bounded and an unreadable
//! file is skipped. All functions here block on file I/O.
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
};
use thornyui::images::read_bounded;

/// Largest entry read, in bytes.
const MAX_FILE: u64 = 65_536;
/// Data directories searched.
const MAX_ROOTS: usize = 32;
/// Directories searched below each data directory's `applications`.
const MAX_DIRECTORIES: usize = 128;
/// Directory entries looked at in total.
const MAX_FILES: usize = 8192;

/// The fields of an entry's `[Desktop Entry]` group; its actions aren't included.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fields<'a>(HashMap<&'a str, &'a str>);

impl<'a> Fields<'a> {
    /// Reads the fields in `text`. The last of several equal keys wins.
    pub fn parse(text: &'a str) -> Self {
        let mut active = false;
        let mut fields = HashMap::new();
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                active = line == "[Desktop Entry]";
            } else if active
                && !line.starts_with('#')
                && let Some((key, value)) = line.split_once('=')
            {
                fields.insert(key.trim(), value.trim());
            }
        }
        Self(fields)
    }

    /// The untranslated value of `key`, or `None` when it is missing or empty.
    pub fn get(&self, key: &str) -> Option<&'a str> {
        self.0.get(key).copied().filter(|value| !value.is_empty())
    }

    /// Whether the boolean `key` is set to `true`.
    pub fn is_true(&self, key: &str) -> bool {
        self.get(key) == Some("true")
    }
}

/// A desktop entry's file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The desktop file ID without `.desktop`: the path below `applications`, `/` replaced by `-`.
    pub id: String,
    /// The entry's file.
    pub path: PathBuf,
}

/// What [`scan`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    /// Every directory searched, including ones that don't exist.
    pub directories: Vec<PathBuf>,
    /// One entry per ID: the one in the most important data directory. It may be hidden, which
    /// masks the entries it stands in for.
    pub entries: Vec<Entry>,
}

/// Finds the entries in the `applications` directories of `data_dirs`, most important first.
///
/// Searches at most 32 data directories, 128 directories in each and 8,192 files in total.
pub fn scan(data_dirs: &[PathBuf]) -> Scan {
    let mut found = Scan::default();
    let mut seen = HashSet::new();
    let mut remaining = MAX_FILES;
    for root in data_dirs.iter().take(MAX_ROOTS) {
        let root = root.join("applications");
        let mut pending = VecDeque::from([root.clone()]);
        let mut queued = 1;
        while let Some(directory) = pending.pop_front() {
            if remaining == 0 {
                return found;
            }
            let listing = std::fs::read_dir(&directory);
            found.directories.push(directory);
            let Ok(listing) = listing else { continue };
            let mut files: Vec<_> = listing.take(remaining).filter_map(Result::ok).collect();
            remaining -= files.len();
            files.sort_by_key(std::fs::DirEntry::file_name);
            for file in files {
                let path = file.path();
                if file.file_type().is_ok_and(|kind| kind.is_dir()) {
                    if queued < MAX_DIRECTORIES {
                        queued += 1;
                        pending.push_back(path);
                    }
                } else if let Some(id) = id(&root, &path)
                    && seen.insert(id.clone())
                {
                    found.entries.push(Entry { id, path });
                }
            }
        }
    }
    found
}

fn id(root: &Path, path: &Path) -> Option<String> {
    if path.extension()? != "desktop" {
        return None;
    }
    let relative = path.strip_prefix(root).ok()?.with_extension("");
    Some(relative.to_string_lossy().replace('/', "-"))
}

/// The entry named `app_id` directly inside an `applications` directory of `data_dirs`.
///
/// `app_id` becomes part of a path, so the caller checks that it has no separators.
pub fn find(data_dirs: &[PathBuf], app_id: &str) -> Option<PathBuf> {
    let file = format!("applications/{app_id}.desktop");
    data_dirs
        .iter()
        .map(|directory| directory.join(&file))
        .find(|path| path.is_file())
}

/// What the entries in `data_dirs` call the applications in `app_ids`, by app ID or X11 class.
/// `app_ids` are lowercase, and those without an entry are left out. Blocks on reading every entry.
pub fn names(data_dirs: &[PathBuf], app_ids: &BTreeSet<String>) -> HashMap<String, String> {
    let mut names = HashMap::new();
    for entry in scan(data_dirs).entries {
        if let Some(text) = read(&entry.path) {
            add_name(&mut names, app_ids, &entry.id, &Fields::parse(&text));
        }
    }
    names
}

fn add_name(
    names: &mut HashMap<String, String>,
    app_ids: &BTreeSet<String>,
    id: &str,
    fields: &Fields<'_>,
) {
    if fields.is_true("Hidden") {
        return;
    }
    let Some(name) = fields.get("Name") else {
        return;
    };
    let id = id.to_lowercase();
    if app_ids.contains(&id) {
        // The app's own entry knows better than another entry that names it as a class.
        names.insert(id, name.to_owned());
    }
    if let Some(class) = fields.get("StartupWMClass").map(str::to_lowercase)
        && app_ids.contains(&class)
    {
        names.entry(class).or_insert_with(|| name.to_owned());
    }
}

/// The text of the entry at `path`, or `None` when it is unreadable, not UTF-8 or above 64 KiB.
pub fn read(path: &Path) -> Option<String> {
    String::from_utf8(read_bounded(path, MAX_FILE)?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn fields_come_from_the_main_group_only() {
        let fields = Fields::parse(
            "[Desktop Entry]\n# Name=Comment\nName[cs]=Kalkulačka\nName = Calculator\nIcon=\nHidden=true\n\
             [Desktop Action new]\nName=New\nExec=other\n",
        );
        assert_eq!(fields.get("Name"), Some("Calculator"));
        assert_eq!(fields.get("Icon"), None);
        assert_eq!(fields.get("Exec"), None);
        assert!(fields.is_true("Hidden"));
        assert!(!fields.is_true("NoDisplay"));
    }

    #[test]
    fn applications_are_named_by_their_entry_before_a_class() {
        let wanted = BTreeSet::from(["org.example.editor".to_owned(), "viewer".to_owned()]);
        let mut names = HashMap::new();
        for (id, text) in [
            ("other", "Name=Other\nStartupWMClass=Viewer"),
            ("wrapper", "Name=Wrapper\nStartupWMClass=org.example.Editor"),
            ("org.example.Editor", "Name=Editor"),
            ("viewer", "Name=Masked\nHidden=true"),
            ("unwanted", "Name=Unwanted"),
        ] {
            let text = format!("[Desktop Entry]\n{text}");
            add_name(&mut names, &wanted, id, &Fields::parse(&text));
        }
        assert_eq!(
            names,
            HashMap::from([
                ("org.example.editor".to_owned(), "Editor".to_owned()),
                ("viewer".to_owned(), "Other".to_owned()),
            ])
        );
    }

    #[test]
    fn the_most_important_directory_provides_each_entry() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("floaters-entries-{}", std::process::id()));
        let (user, system) = (root.join("user"), root.join("system"));
        fs::create_dir_all(user.join("applications"))?;
        fs::create_dir_all(system.join("applications/vendor"))?;
        for path in [
            user.join("applications/editor.desktop"),
            system.join("applications/editor.desktop"),
            system.join("applications/vendor/org.example.App.desktop"),
            system.join("applications/mimeinfo.cache"),
        ] {
            fs::write(path, "[Desktop Entry]\n")?;
        }
        let data_dirs = [user.clone(), root.join("missing"), system.clone()];
        let found = scan(&data_dirs);
        let editor = find(&data_dirs, "editor");
        let nested = find(&data_dirs, "org.example.App");
        fs::remove_dir_all(&root)?;

        assert_eq!(
            found.directories,
            [
                user.join("applications"),
                root.join("missing/applications"),
                system.join("applications"),
                system.join("applications/vendor"),
            ]
        );
        let entries: Vec<_> = found
            .entries
            .iter()
            .map(|entry| (entry.id.as_str(), entry.path.clone()))
            .collect();
        assert_eq!(
            entries,
            [
                ("editor", user.join("applications/editor.desktop")),
                (
                    "vendor-org.example.App",
                    system.join("applications/vendor/org.example.App.desktop")
                ),
            ]
        );
        assert_eq!(editor, Some(user.join("applications/editor.desktop")));
        assert_eq!(nested, None);
        Ok(())
    }
}
