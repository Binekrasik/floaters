//! Bounded desktop-entry discovery runs at startup. GIO handles desktop-file launch semantics.
use anyhow::{Context, Result};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub(crate) struct Application {
    pub(crate) name: String,
    pub(crate) target: LaunchTarget,
    search: String,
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
}

pub(crate) fn discover() -> Vec<Application> {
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
    let mut apps = discover_in(
        &roots,
        &std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "Floaters".into()),
    );
    if let Ok(executable) = std::env::current_exe() {
        let demo = executable.with_file_name("examples").join("window");
        if demo.is_file() {
            apps.push(Application {
                name: "Floaters demo".into(),
                target: LaunchTarget::Executable(demo),
                search: "floaters demo vulkan test window".into(),
            });
            apps.sort_by_cached_key(|app| app.name.to_lowercase());
        }
    }
    apps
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
                    if seen.insert(id)
                        && let Ok(Some(application)) = read_entry(&path, desktop)
                    {
                        applications.push(application);
                    }
                }
            }
        }
    }
    applications.sort_by_cached_key(|application| application.name.to_lowercase());
    applications
}

fn read_entry(path: &Path, desktop: &str) -> Result<Option<Application>> {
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
    Ok(Some(Application {
        name,
        search,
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

#[cfg(test)]
mod tests {
    use super::*;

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
            "[Desktop Entry]\nType=Application\nName=Visible app\nExec=visible\nKeywords=paint;drawing;\n",
        )?;
        fs::write(
            system.join("other.desktop"),
            "[Desktop Entry]\nType=Application\nName=Other desktop\nExec=other\nOnlyShowIn=GNOME;\n",
        )?;
        let apps = discover_in(&[root.join("local"), root.join("system")], "Floaters");
        fs::remove_dir_all(root)?;
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].name, "Visible app");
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
}
