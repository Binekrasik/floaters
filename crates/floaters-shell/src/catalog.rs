//! Bounded desktop-entry discovery, on a background executor. GIO handles desktop-file launch
//! semantics. [`DirectoryStamp`] is a cheap, bounded fingerprint of the application directories.
use anyhow::{Context, Result};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub(crate) struct Application {
    /// Desktop-file ID without the `.desktop` suffix, or a synthetic ID for built-in entries.
    pub(crate) id: String,
    pub(crate) name: String,
    /// Icon theme name or absolute path from the entry.
    pub(crate) icon: Option<String>,
    /// `StartupWMClass` of the entry, lowercased.
    wm_class: Option<String>,
    /// Whether the entry forbids starting a second instance.
    pub(crate) single_main_window: bool,
    pub(crate) target: LaunchTarget,
    /// Lowercased name, generic name and keywords.
    search: String,
    name_key: String,
}

#[derive(Debug)]
pub(crate) enum LaunchTarget {
    DesktopFile(PathBuf),
    Executable(PathBuf),
}

impl LaunchTarget {
    pub(crate) fn command(&self) -> std::process::Command {
        match self {
            Self::DesktopFile(path) => {
                let mut command = std::process::Command::new("gio");
                command.arg("launch").arg(path);
                command
            }
            Self::Executable(path) => std::process::Command::new(path),
        }
    }
}

impl Application {
    pub(crate) fn matches(&self, query: &str) -> bool {
        query
            .split_whitespace()
            .all(|word| self.search.contains(word))
    }

    /// Search rank for a nonempty lowercased `query`: exact name, name prefix, other matches.
    fn rank(&self, query: &str) -> Option<u8> {
        if !self.matches(query) {
            return None;
        }
        Some(if self.name_key == query {
            0
        } else if self.name_key.starts_with(query) {
            1
        } else {
            2
        })
    }
}

/// The application list with its lookups; empty until discovery finishes.
#[derive(Debug, Default)]
pub(crate) struct Catalog {
    applications: Vec<Application>,
    /// Lowercased desktop-file ID to application index.
    by_id: HashMap<String, usize>,
    /// Lowercased `StartupWMClass` to the indices of every entry declaring it.
    by_class: HashMap<String, Vec<usize>>,
}

impl Catalog {
    fn new(applications: Vec<Application>) -> Self {
        let mut by_id = HashMap::with_capacity(applications.len());
        let mut by_class: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, application) in applications.iter().enumerate() {
            by_id.insert(application.id.to_lowercase(), index);
            if let Some(class) = &application.wm_class {
                by_class.entry(class.clone()).or_default().push(index);
            }
        }
        Self {
            applications,
            by_id,
            by_class,
        }
    }

    /// Applications sorted by name, ignoring case.
    pub(crate) fn applications(&self) -> &[Application] {
        &self.applications
    }

    pub(crate) fn find(&self, id: &str) -> Option<&Application> {
        self.by_id
            .get(&id.to_lowercase())
            .map(|index| &self.applications[*index])
    }

    /// The entry whose ID is `class`, or the single entry declaring it as its window class.
    ///
    /// `Ok(None)` means no entry matches. `Err(())` means several entries claim the class, so
    /// callers must not group its windows together.
    pub(crate) fn resolve(&self, class: &str) -> Result<Option<&Application>, ()> {
        if class.is_empty() {
            return Ok(None);
        }
        let key = class.to_lowercase();
        if let Some(application) = self.by_id.get(&key) {
            return Ok(Some(&self.applications[*application]));
        }
        match self.by_class.get(&key).map(Vec::as_slice) {
            None | Some([]) => Ok(None),
            Some([index]) => Ok(Some(&self.applications[*index])),
            Some(_) => Err(()),
        }
    }

    /// Application indices matching `query`, ranked exact, prefix, other, keeping name order.
    ///
    /// An empty query matches every application.
    pub(crate) fn search(&self, query: &str) -> Vec<usize> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return (0..self.applications.len()).collect();
        }
        let mut ranked: Vec<(u8, usize)> = self
            .applications
            .iter()
            .enumerate()
            .filter_map(|(index, application)| Some((application.rank(&query)?, index)))
            .collect();
        ranked.sort_by_key(|(rank, _)| *rank);
        ranked.into_iter().map(|(_, index)| index).collect()
    }

    pub(crate) fn application(&self, index: usize) -> Option<&Application> {
        self.applications.get(index)
    }
}

/// Roots of the XDG application directories, user first.
fn data_roots() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let local = std::env::var_os("XDG_DATA_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|home| home.join(".local/share")));
    let mut roots: Vec<_> = local.into_iter().collect();
    roots.extend(std::env::split_paths(
        &std::env::var_os("XDG_DATA_DIRS")
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| "/usr/local/share:/usr/share".into()),
    ));
    roots
}

pub(crate) fn discover() -> Catalog {
    let mut apps = discover_in(
        &data_roots(),
        &std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "Floaters".into()),
    );
    if let Ok(executable) = std::env::current_exe() {
        let demo = executable.with_file_name("examples").join("window");
        if demo.is_file() {
            apps.push(Application {
                id: "floaters-demo".into(),
                name: "Floaters demo".into(),
                icon: None,
                wm_class: None,
                single_main_window: false,
                target: LaunchTarget::Executable(demo),
                search: "floaters demo vulkan test window".into(),
                name_key: "floaters demo".into(),
            });
            apps.sort_by_cached_key(|app| app.name_key.clone());
        }
    }
    Catalog::new(apps)
}

/// Directory and file metadata used to detect catalog additions, removals and entry edits.
///
/// Uses the discovery limits: 32 roots, 128 directories per root and 8,192 entries in total.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DirectoryStamp(Vec<(PathBuf, u128, u64)>);

impl DirectoryStamp {
    /// Reads directory and entry metadata off the UI thread.
    pub(crate) fn read() -> Self {
        Self::read_in(&data_roots())
    }

    fn read_in(roots: &[PathBuf]) -> Self {
        let mut stamps = Vec::new();
        let mut remaining = 8192usize;
        for root in roots.iter().take(32).filter(|root| root.is_absolute()) {
            let mut directories = VecDeque::from([root.join("applications")]);
            let mut directory_budget = 128;
            while let Some(directory) = directories.pop_front() {
                if directory_budget == 0 || remaining == 0 {
                    break;
                }
                directory_budget -= 1;
                stamps.push(entry_stamp(directory.clone()));
                let Ok(entries) = fs::read_dir(directory) else {
                    continue;
                };
                for entry in entries.take(remaining).filter_map(Result::ok) {
                    remaining = remaining.saturating_sub(1);
                    let path = entry.path();
                    if entry.file_type().is_ok_and(|kind| kind.is_dir()) && directories.len() < 128
                    {
                        directories.push_back(path);
                    } else if path
                        .extension()
                        .is_some_and(|extension| extension == "desktop")
                    {
                        stamps.push(entry_stamp(path));
                    }
                }
            }
        }
        stamps.sort_by(|a, b| a.0.cmp(&b.0));
        Self(stamps)
    }
}

fn entry_stamp(path: PathBuf) -> (PathBuf, u128, u64) {
    let metadata = fs::metadata(&path).ok();
    let modified = metadata
        .as_ref()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_nanos());
    let length = metadata.map_or(0, |metadata| metadata.len());
    (path, modified, length)
}

fn discover_in(roots: &[PathBuf], desktop: &str) -> Vec<Application> {
    let mut seen = HashSet::new();
    let mut applications = Vec::new();
    let mut remaining = 8192usize;
    for root in roots.iter().take(32).filter(|root| root.is_absolute()) {
        let root = root.join("applications");
        let mut directories = VecDeque::from([root.clone()]);
        let mut directory_budget = 128;
        while let Some(directory) = directories.pop_front() {
            if directory_budget == 0 || remaining == 0 {
                break;
            }
            directory_budget -= 1;
            let Ok(entries) = fs::read_dir(directory) else {
                continue;
            };
            let mut entries: Vec<_> = entries.take(remaining).filter_map(Result::ok).collect();
            remaining = remaining.saturating_sub(entries.len());
            entries.sort_by_key(std::fs::DirEntry::file_name);
            for entry in entries {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let path = entry.path();
                if kind.is_dir() && directories.len() < 128 {
                    directories.push_back(path);
                } else if path
                    .extension()
                    .is_some_and(|extension| extension == "desktop")
                {
                    let Ok(relative) = path.strip_prefix(&root) else {
                        continue;
                    };
                    let id = relative.to_string_lossy().replace('/', "-");
                    if seen.insert(id.clone())
                        && let Ok(Some(application)) = read_entry(&path, &id, desktop)
                    {
                        applications.push(application);
                    }
                }
            }
        }
    }
    applications.sort_by_cached_key(|application| application.name_key.clone());
    applications
}

fn read_entry(path: &Path, id: &str, desktop: &str) -> Result<Option<Application>> {
    let mut text = String::new();
    fs::File::open(path)?
        .take(65_537)
        .read_to_string(&mut text)
        .context("read desktop entry")?;
    if text.len() > 65_536 {
        return Ok(None);
    }
    let fields = fields(&text);
    if fields.get("Type") != Some(&"Application")
        || ["Hidden", "NoDisplay"]
            .iter()
            .any(|key| fields.get(key) == Some(&"true"))
        || fields
            .get("OnlyShowIn")
            .is_some_and(|list| !desktop_matches(list, desktop))
        || fields
            .get("NotShowIn")
            .is_some_and(|list| desktop_matches(list, desktop))
        || fields
            .get("TryExec")
            .is_some_and(|executable| !executable_exists(executable))
        || (!fields.contains_key("Exec") && fields.get("DBusActivatable") != Some(&"true"))
    {
        return Ok(None);
    }
    let Some(name) = fields.get("Name").filter(|name| !name.is_empty()) else {
        return Ok(None);
    };
    let name: String = name
        .chars()
        .filter(|character| !character.is_control())
        .take(128)
        .collect();
    let search: String = format!(
        "{name} {} {}",
        fields.get("GenericName").unwrap_or(&""),
        fields.get("Keywords").unwrap_or(&"")
    )
    .chars()
    .take(640)
    .collect::<String>()
    .to_lowercase();
    let name_key = name.to_lowercase();
    let id = id.strip_suffix(".desktop").unwrap_or(id).to_owned();
    let bounded = |value: &&&str| !value.is_empty() && value.chars().count() <= 512;
    Ok(Some(Application {
        id,
        name,
        icon: fields
            .get("Icon")
            .filter(bounded)
            .map(|value| (*value).to_owned()),
        wm_class: fields
            .get("StartupWMClass")
            .filter(bounded)
            .map(|class| class.to_lowercase()),
        single_main_window: fields.get("SingleMainWindow") == Some(&"true"),
        search,
        name_key,
        target: LaunchTarget::DesktopFile(path.to_owned()),
    }))
}

fn fields(text: &str) -> HashMap<&str, &str> {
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
    fields
}

fn desktop_matches(list: &str, desktop: &str) -> bool {
    list.split(';')
        .filter(|name| !name.is_empty())
        .any(|name| desktop.split(':').any(|current| current == name))
}

fn executable_exists(executable: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let executable_path = |path: &Path| {
        fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    };
    if executable.contains('/') {
        return executable_path(Path::new(executable));
    }
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|directory| executable_path(&directory.join(executable)))
    })
}

/// Builds a catalog from `(id, name, class)` triples for tests elsewhere in the crate.
#[cfg(test)]
pub(crate) fn test_catalog(entries: &[(&str, &str, Option<&str>)]) -> Catalog {
    Catalog::new(
        entries
            .iter()
            .map(|(id, name, class)| Application {
                id: (*id).to_owned(),
                name: (*name).to_owned(),
                icon: None,
                wm_class: class.map(str::to_lowercase),
                single_main_window: false,
                target: LaunchTarget::Executable(PathBuf::from("/bin/true")),
                search: (*name).to_lowercase(),
                name_key: (*name).to_lowercase(),
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str, name: &str, class: Option<&str>, search_extra: &str) -> Application {
        Application {
            id: id.to_owned(),
            name: name.to_owned(),
            icon: None,
            wm_class: class.map(str::to_lowercase),
            single_main_window: false,
            target: LaunchTarget::Executable(PathBuf::from("/bin/true")),
            search: format!("{} {search_extra}", name.to_lowercase()),
            name_key: name.to_lowercase(),
        }
    }

    #[test]
    fn catalog_stamps_detect_edits_inside_nested_application_directories() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("floaters-catalog-stamp-{}", std::process::id()));
        let directory = root.join("applications/nested");
        fs::create_dir_all(&directory)?;
        let path = directory.join("example.desktop");
        fs::write(&path, "[Desktop Entry]\nName=Example\n")?;
        let initial = DirectoryStamp::read_in(std::slice::from_ref(&root));
        fs::write(&path, "[Desktop Entry]\nName=A renamed application\n")?;
        let edited = DirectoryStamp::read_in(std::slice::from_ref(&root));
        assert_ne!(initial, edited);
        assert_eq!(edited, DirectoryStamp::read_in(std::slice::from_ref(&root)));
        fs::remove_file(path)?;
        assert_ne!(edited, DirectoryStamp::read_in(std::slice::from_ref(&root)));
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn user_entries_override_system_entries_and_hidden_entries_mask_them() -> Result<()> {
        let root = std::env::temp_dir().join(format!("floaters-catalog-{}", std::process::id()));
        let local = root.join("local/applications");
        let system = root.join("system/applications");
        fs::create_dir_all(&local)?;
        fs::create_dir_all(&system)?;
        fs::write(
            system.join("editor.desktop"),
            "[Desktop Entry]\nType=Application\nName=System editor\nExec=editor\n",
        )?;
        fs::write(
            local.join("editor.desktop"),
            "[Desktop Entry]\nHidden=true\n",
        )?;
        fs::write(
            system.join("visible.desktop"),
            "[Desktop Entry]\nType=Application\nName=Visible app\nExec=visible\nKeywords=paint;drawing;\nStartupWMClass=Visible\nIcon=visible-icon\nSingleMainWindow=true\n",
        )?;
        fs::write(
            system.join("other.desktop"),
            "[Desktop Entry]\nType=Application\nName=Other desktop\nExec=other\nOnlyShowIn=GNOME;\n",
        )?;
        let apps = discover_in(&[root.join("local"), root.join("system")], "Floaters");
        fs::remove_dir_all(root)?;
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].name, "Visible app");
        assert_eq!(apps[0].id, "visible");
        assert!(apps[0].single_main_window);
        assert_eq!(apps[0].wm_class.as_deref(), Some("visible"));
        assert_eq!(apps[0].icon.as_deref(), Some("visible-icon"));
        assert!(apps[0].matches("visible drawing"));
        assert!(!apps[0].matches("visible missing"));
        Ok(())
    }

    #[test]
    fn desktop_actions_do_not_replace_application_fields() {
        let parsed = fields(
            "[Desktop Entry]\nName=Editor\nExec=editor\n[Desktop Action Private]\nName=Private window\nExec=editor --private\n",
        );
        assert_eq!(parsed.get("Name"), Some(&"Editor"));
        assert_eq!(parsed.get("Exec"), Some(&"editor"));
    }

    #[test]
    fn window_classes_resolve_only_when_unambiguous() {
        let catalog = Catalog::new(vec![
            app("org.gnome.Calculator", "Calculator", None, ""),
            app("wine-notepad", "Notepad", Some("Wine"), ""),
            app("wine-winecfg", "Wine configuration", Some("Wine"), ""),
            app("firefox", "Firefox", Some("firefox-esr"), ""),
        ]);
        let id = |class: &str| {
            catalog
                .resolve(class)
                .map(|found| found.map(|a| a.id.clone()))
        };
        assert_eq!(
            id("org.gnome.Calculator"),
            Ok(Some("org.gnome.Calculator".into()))
        );
        assert_eq!(
            id("ORG.GNOME.CALCULATOR"),
            Ok(Some("org.gnome.Calculator".into()))
        );
        assert_eq!(id("firefox-esr"), Ok(Some("firefox".into())));
        assert_eq!(id("unknown"), Ok(None));
        assert_eq!(id(""), Ok(None));
        assert_eq!(id("wine"), Err(()));
    }

    #[test]
    fn search_ranks_exact_then_prefix_then_other_with_stable_order() {
        let catalog = Catalog::new(vec![
            app("a", "Calculator Plus", None, ""),
            app("b", "Calc", None, ""),
            app("c", "Calculator", None, ""),
            app("d", "Notes", None, "calc scratch"),
        ]);
        let names = |query: &str| -> Vec<&str> {
            catalog
                .search(query)
                .into_iter()
                .map(|index| {
                    catalog
                        .application(index)
                        .expect("result index")
                        .name
                        .as_str()
                })
                .collect()
        };
        assert_eq!(
            names("calc"),
            ["Calc", "Calculator Plus", "Calculator", "Notes"]
        );
        assert_eq!(names("calculator"), ["Calculator", "Calculator Plus"]);
        assert_eq!(
            names("  "),
            ["Calculator Plus", "Calc", "Calculator", "Notes"]
        );
        assert_eq!(names("no such").len(), 0);
    }
}
