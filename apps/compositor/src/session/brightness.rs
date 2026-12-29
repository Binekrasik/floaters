//! Which backlight a brightness key changes, and by how much.
//!
//! The kernel lists a screen's backlight in `/sys/class/backlight` and a keyboard's among the
//! LEDs. Both are readable by everyone but only writable by root, so [`crate::session::logind`]
//! has logind write the levels this module picks. External monitors have no backlight there.
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

/// Steps from dark to full brightness of a screen.
const SCREEN_STEPS: u32 = 20;
/// Steps from dark to full brightness of a keyboard, which often has only two or three levels.
const KEYBOARD_STEPS: u32 = 10;
/// The brightness keys leave a screen at least this fraction of its range, so it stays readable.
const SCREEN_FLOOR: u32 = 100;

/// What a brightness key asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Adjustment {
    ScreenUp,
    ScreenDown,
    KeyboardUp,
    KeyboardDown,
    /// Turns the keyboard's light off, or back on as it was.
    KeyboardToggle,
}

/// A level for logind to set, in the device's own unit.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub(super) subsystem: &'static str,
    pub(super) device: String,
    pub(super) level: u32,
}

struct Light {
    name: String,
    level: u32,
    max: u32,
}

/// The backlights of this machine.
pub(super) struct Lights {
    /// `/sys/class`, except in tests.
    classes: PathBuf,
    /// The levels of keyboard lights before they were toggled off.
    before_off: HashMap<String, u32>,
}

impl Default for Lights {
    fn default() -> Self {
        Self {
            classes: "/sys/class".into(),
            before_off: HashMap::new(),
        }
    }
}

impl Lights {
    /// The levels to set for `adjustment`. Empty on a machine without such a light.
    pub(super) fn adjust(&mut self, adjustment: Adjustment) -> Vec<Target> {
        match adjustment {
            Adjustment::ScreenUp | Adjustment::ScreenDown => self
                .screen()
                .map(|light| Target {
                    subsystem: "backlight",
                    level: screen_step(&light, adjustment == Adjustment::ScreenUp),
                    device: light.name,
                })
                .into_iter()
                .collect(),
            Adjustment::KeyboardUp | Adjustment::KeyboardDown => self
                .keyboards()
                .into_iter()
                .map(|light| {
                    let step = light.max.div_ceil(KEYBOARD_STEPS);
                    let level = if adjustment == Adjustment::KeyboardUp {
                        light.level.saturating_add(step).min(light.max)
                    } else {
                        light.level.saturating_sub(step)
                    };
                    keyboard_target(light.name, level)
                })
                .collect(),
            Adjustment::KeyboardToggle => self.toggle_keyboards(),
        }
    }

    fn toggle_keyboards(&mut self) -> Vec<Target> {
        let lights = self.keyboards();
        let lit = lights.iter().any(|light| light.level > 0);
        lights
            .into_iter()
            .map(|light| {
                let level = if lit {
                    self.before_off.insert(light.name.clone(), light.level);
                    0
                } else {
                    self.before_off
                        .remove(&light.name)
                        .filter(|level| *level > 0)
                        .unwrap_or(light.max)
                        .min(light.max)
                };
                keyboard_target(light.name, level)
            })
            .collect()
    }

    /// The built-in screen's backlight. Where drivers offer several for one panel, the firmware's
    /// and the platform's come before the graphics driver's, as the kernel's ABI document advises.
    fn screen(&self) -> Option<Light> {
        let directory = self.classes.join("backlight");
        names(&directory)
            .into_iter()
            .filter_map(|name| {
                let path = directory.join(&name);
                // On machines with two graphics cards only one of them drives the panel.
                if text(&path.join("device/enabled")).as_deref() == Some("disabled") {
                    return None;
                }
                let rank = match text(&path.join("type")).as_deref() {
                    Some("firmware") => 0,
                    Some("platform") => 1,
                    _ => 2,
                };
                Some((rank, light(&directory, name)?))
            })
            .min_by(|(a, first), (b, second)| (a, &first.name).cmp(&(b, &second.name)))
            .map(|(_, light)| light)
    }

    fn keyboards(&self) -> Vec<Light> {
        let directory = self.classes.join("leds");
        names(&directory)
            .into_iter()
            .filter(|name| name.contains("kbd_backlight"))
            .filter_map(|name| light(&directory, name))
            .collect()
    }
}

fn keyboard_target(device: String, level: u32) -> Target {
    Target {
        subsystem: "leds",
        device,
        level,
    }
}

fn screen_step(light: &Light, up: bool) -> u32 {
    let step = light.max.div_ceil(SCREEN_STEPS);
    if up {
        return light.level.saturating_add(step).min(light.max);
    }
    // A screen that something else dimmed below the floor stays as it is.
    let floor = light.max.div_ceil(SCREEN_FLOOR).min(light.level);
    light.level.saturating_sub(step).max(floor)
}

fn names(directory: &Path) -> Vec<String> {
    fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect()
}

fn light(directory: &Path, name: String) -> Option<Light> {
    let number = |file: &str| text(&directory.join(&name).join(file))?.parse().ok();
    let (level, max) = (number("brightness")?, number("max_brightness")?);
    (max > 0).then_some(Light { name, level, max })
}

fn text(path: &Path) -> Option<String> {
    Some(fs::read_to_string(path).ok()?.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for `/sys/class`, removed when dropped.
    struct Classes(PathBuf);

    impl Classes {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("floaters-lights-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }

        fn write(&self, file: &str, value: &str) {
            let path = self.0.join(file);
            fs::create_dir_all(path.parent().expect("a file in a directory")).unwrap();
            fs::write(path, format!("{value}\n")).unwrap();
        }

        fn add(&self, device: &str, level: &str, max: &str) {
            self.write(&format!("{device}/brightness"), level);
            self.write(&format!("{device}/max_brightness"), max);
        }

        fn lights(&self) -> Lights {
            Lights {
                classes: self.0.clone(),
                before_off: HashMap::new(),
            }
        }
    }

    impl Drop for Classes {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn levels(targets: &[Target]) -> Vec<(&str, &str, u32)> {
        targets
            .iter()
            .map(|target| (target.subsystem, target.device.as_str(), target.level))
            .collect()
    }

    #[test]
    fn a_machine_without_lights_has_nothing_to_set() {
        let classes = Classes::new("none");
        classes.add("leds/input3::capslock", "0", "1");
        let mut lights = classes.lights();
        for adjustment in [
            Adjustment::ScreenUp,
            Adjustment::ScreenDown,
            Adjustment::KeyboardUp,
            Adjustment::KeyboardDown,
            Adjustment::KeyboardToggle,
        ] {
            assert_eq!(lights.adjust(adjustment), []);
        }
    }

    #[test]
    fn the_screen_steps_by_a_twentieth_and_never_goes_dark() {
        let classes = Classes::new("screen");
        let mut lights = classes.lights();
        for (level, adjustment, expected) in [
            ("500", Adjustment::ScreenUp, 550),
            ("980", Adjustment::ScreenUp, 1000),
            ("500", Adjustment::ScreenDown, 450),
            ("30", Adjustment::ScreenDown, 10),
            ("4", Adjustment::ScreenDown, 4),
            ("0", Adjustment::ScreenUp, 50),
        ] {
            classes.add("backlight/amdgpu_bl1", level, "1000");
            assert_eq!(
                levels(&lights.adjust(adjustment)),
                [("backlight", "amdgpu_bl1", expected)],
                "{level} {adjustment:?}"
            );
        }
        // A firmware backlight with few levels still moves by one.
        classes.add("backlight/amdgpu_bl1", "7", "15");
        assert_eq!(lights.adjust(Adjustment::ScreenUp)[0].level, 8);
    }

    #[test]
    fn the_panels_own_backlight_is_picked() {
        let classes = Classes::new("pick");
        for (name, kind) in [
            ("a_raw", "raw"),
            ("b_raw", "raw"),
            ("c_platform", "platform"),
        ] {
            classes.add(&format!("backlight/{name}"), "5", "10");
            classes.write(&format!("backlight/{name}/type"), kind);
        }
        let mut lights = classes.lights();
        assert_eq!(lights.adjust(Adjustment::ScreenUp)[0].device, "c_platform");
        fs::remove_dir_all(classes.0.join("backlight/c_platform")).unwrap();
        assert_eq!(lights.adjust(Adjustment::ScreenUp)[0].device, "a_raw");
        classes.write("backlight/a_raw/device/enabled", "disabled");
        assert_eq!(lights.adjust(Adjustment::ScreenUp)[0].device, "b_raw");
    }

    #[test]
    fn keyboards_step_through_their_few_levels_and_toggle_back_to_the_last_one() {
        const LIGHT: &str = "tpacpi::kbd_backlight";
        let classes = Classes::new("keyboard");
        let mut lights = classes.lights();
        let mut adjust = |level: &str, adjustment| {
            classes.add(&format!("leds/{LIGHT}"), level, "2");
            let targets = lights.adjust(adjustment);
            assert_eq!((targets[0].subsystem, targets.len()), ("leds", 1));
            assert_eq!(targets[0].device, LIGHT);
            targets[0].level
        };
        assert_eq!(adjust("0", Adjustment::KeyboardUp), 1);
        assert_eq!(adjust("2", Adjustment::KeyboardUp), 2);
        assert_eq!(adjust("1", Adjustment::KeyboardDown), 0);
        assert_eq!(adjust("0", Adjustment::KeyboardToggle), 2, "never seen lit");
        assert_eq!(adjust("1", Adjustment::KeyboardToggle), 0);
        assert_eq!(adjust("0", Adjustment::KeyboardToggle), 1);
    }
}
