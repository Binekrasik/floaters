//! The applications' streams: what plays on an output or records from a microphone.
use super::{Device, Level, percent_of};
use libpulse_binding::{
    context::introspect::{SinkInputInfo, SourceOutputInfo},
    proplist::Proplist,
    volume::ChannelVolumes,
};

/// The loudest an application can be turned, in percent. Above 100 the server amplifies it.
pub(crate) const LOUDEST_APP: u8 = 160;
/// Streams read of each kind; the rest are left out.
const MAX_STREAMS: usize = 256;
/// Ancestors looked at when following a stream's process to the one that started it.
const MAX_ANCESTORS: usize = 16;
/// Characters kept of each name an application gives itself.
const LONGEST_NAME: usize = 128;

/// What a stream says about the application it belongs to. Applications fill in what they like.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Origin {
    /// Its desktop-file ID.
    pub(crate) id: Option<String>,
    /// The file name of its executable.
    pub(crate) binary: Option<String>,
    /// Its icon theme name.
    pub(crate) icon: Option<String>,
    /// Its name for people.
    pub(crate) name: Option<String>,
    /// The process that opened the stream, then the ancestors that run the same program, as a
    /// browser has for the one that plays its sound. Empty when unknown.
    pub(crate) processes: Vec<u32>,
}

impl Origin {
    fn of(properties: &Proplist, stream_name: Option<&str>) -> Self {
        let property = |key| {
            let value = properties.get_str(key)?;
            let value: String = value.trim().chars().take(LONGEST_NAME).collect();
            (!value.is_empty()).then_some(value)
        };
        let sandboxed = property("pipewire.access.portal.app_id");
        // A sandbox numbers its processes itself, so its numbers mean others out here.
        let process = property("application.process.id")
            .filter(|_| sandboxed.is_none())
            .and_then(|process| process.parse().ok());
        Self {
            id: property("application.id").or(sandboxed),
            binary: property("application.process.binary"),
            icon: property("application.icon_name"),
            name: property("application.name")
                .or_else(|| property("node.name"))
                .or_else(|| Some(stream_name?.chars().take(LONGEST_NAME).collect())),
            processes: process.map_or_else(Vec::new, |process| {
                same_program(process, |process| {
                    std::fs::read_to_string(format!("/proc/{process}/stat")).ok()
                })
            }),
        }
    }
}

/// `process` and its ancestors up to the first that runs another program, from what `read_stat`
/// returns of their `/proc/<pid>/stat`. A process that can't be read ends the list.
fn same_program(process: u32, mut read_stat: impl FnMut(u32) -> Option<String>) -> Vec<u32> {
    let mut read = |process| {
        let stat = read_stat(process)?;
        // The name is in parentheses and may hold any character, also more of them.
        let (_, stat) = stat.split_once('(')?;
        let (name, stat) = stat.rsplit_once(')')?;
        let parent: u32 = stat.split_ascii_whitespace().nth(1)?.parse().ok()?;
        Some((name.to_owned(), parent))
    };
    let mut processes = vec![process];
    let Some((program, mut parent)) = read(process) else {
        return processes;
    };
    while processes.len() < MAX_ANCESTORS
        && let Some((name, next)) = read(parent)
        && name == program
    {
        processes.push(parent);
        parent = next;
    }
    processes
}

/// One stream as the shell sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AppStream {
    /// The server's number for it.
    pub(crate) index: u32,
    pub(crate) level: Level,
    pub(crate) origin: Origin,
}

/// A new reading of the streams on one default device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StreamsEvent {
    pub(crate) device: Device,
    /// Every stream on the device whose volume can be set.
    pub(crate) streams: Vec<AppStream>,
    /// The last request this reading includes.
    pub(crate) serial: u64,
}

/// One stream as the server described it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Stream {
    pub(super) index: u32,
    /// The server's number for the device it is on.
    pub(super) device: u32,
    pub(super) volume: ChannelVolumes,
    pub(super) muted: bool,
    pub(super) origin: Origin,
}

impl Stream {
    /// `None` for a stream without a volume of its own to set, such as one passed through to a
    /// receiver as it is.
    pub(super) fn playing(info: &SinkInputInfo<'_>) -> Option<Self> {
        (info.has_volume && info.volume_writable).then(|| Self {
            index: info.index,
            device: info.sink,
            volume: info.volume,
            muted: info.mute,
            origin: Origin::of(&info.proplist, info.name.as_deref()),
        })
    }

    /// `None` for a stream without a volume to set, and for one that only measures how loud the
    /// microphone is, as sound settings do for their meters.
    pub(super) fn recording(info: &SourceOutputInfo<'_>) -> Option<Self> {
        let measures = info.resample_method.as_deref() == Some("peaks")
            || info.proplist.get_str("stream.monitor").as_deref() == Some("true");
        (info.has_volume && info.volume_writable && !measures).then(|| Self {
            index: info.index,
            device: info.source,
            volume: info.volume,
            muted: info.mute,
            origin: Origin::of(&info.proplist, info.name.as_deref()),
        })
    }

    pub(super) fn reading(&self) -> AppStream {
        AppStream {
            index: self.index,
            level: Level {
                percent: percent_of(self.volume.max()),
                muted: self.muted,
            },
            origin: self.origin.clone(),
        }
    }
}

/// Adds `stream` to `found` while there is room for it.
pub(super) fn collect(found: &mut Vec<Stream>, stream: Option<Stream>) {
    if found.len() < MAX_STREAMS {
        found.extend(stream);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_is_followed_to_the_first_process_of_its_program() {
        let stat = |process| {
            let (name, parent) = match process {
                40 => ("app) (x", 30),
                30 => ("app) (x", 20),
                20 => ("bash", 10),
                10 => ("app) (x", 1),
                _ => return None,
            };
            Some(format!("{process} ({name}) S {parent} {process} 0 -1"))
        };
        assert_eq!(same_program(40, stat), [40, 30]);
        assert_eq!(same_program(20, stat), [20], "the shell is another program");
        assert_eq!(same_program(99, stat), [99], "a process that is gone");
        let own_parent = |_: u32| Some("5 (loop) S 5".to_owned());
        assert_eq!(same_program(5, own_parent).len(), MAX_ANCESTORS);
    }
}
