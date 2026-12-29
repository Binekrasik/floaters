//! Media keys for the running players, through MPRIS on the session bus.
//!
//! A thread of its own talks to the bus, so a player that doesn't answer delays nothing but the
//! next media key. It connects for the first key and stays connected.
use anyhow::{Context as _, Result};
use futures_lite::FutureExt as _;
use std::time::Duration;
use zbus::{Connection, zvariant::OwnedValue};

const PREFIX: &str = "org.mpris.MediaPlayer2.";
/// playerctl's daemon, which stands in for another player on the bus.
const PROXY: &str = "org.mpris.MediaPlayer2.playerctld";
const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const BUS: &str = "org.freedesktop.DBus";
/// How long a player may take to answer before it is passed over.
const CALL_TIMEOUT: Duration = Duration::from_millis(500);
/// Keys that wait while players are slow; more are dropped.
const QUEUE: usize = 4;

/// What a media key asks of a player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    PlayPause,
    Pause,
    Stop,
    Next,
    Previous,
}

impl Command {
    /// The method of [`PLAYER`] that does it.
    const fn method(self) -> &'static str {
        match self {
            Self::PlayPause => "PlayPause",
            Self::Pause => "Pause",
            Self::Stop => "Stop",
            Self::Next => "Next",
            Self::Previous => "Previous",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Playback {
    Playing,
    Paused,
    Stopped,
}

/// The connection to the players. Dropping it ends its thread.
pub(crate) struct Media {
    commands: async_channel::Sender<Command>,
}

impl Media {
    /// Starts the thread.
    ///
    /// # Errors
    /// Fails when the thread can't be created. A missing session bus isn't an error.
    pub(crate) fn start() -> Result<Self> {
        let (commands, inbox) = async_channel::bounded(QUEUE);
        // Not joined: the thread only holds its own bus connection and ends when `commands` closes.
        std::thread::Builder::new()
            .name("media".into())
            .spawn(move || zbus::block_on(serve(&inbox)))
            .context("start the media key thread")?;
        Ok(Self { commands })
    }

    /// Sends `command` to a player, without waiting for it.
    pub(crate) fn send(&self, command: Command) {
        if self.commands.try_send(command).is_err() {
            tracing::debug!(?command, "media players are busy; dropping a key");
        }
    }
}

async fn serve(inbox: &async_channel::Receiver<Command>) {
    let mut connection = None;
    let mut last = None;
    while let Ok(command) = inbox.recv().await {
        if let Err(error) = run(command, &mut connection, &mut last).await {
            tracing::warn!(?command, "control a media player: {error:#}");
            connection = None;
        }
    }
}

/// Sends `command` to the player it is meant for and remembers that one in `last`.
async fn run(
    command: Command,
    connection: &mut Option<Connection>,
    last: &mut Option<String>,
) -> Result<()> {
    let connection = match connection {
        Some(connection) => connection,
        None => connection.insert(
            timed(Connection::session())
                .await
                .context("connect to the session bus")?,
        ),
    };
    let players = players(connection).await?;
    let Some(player) = choose(&players, last.as_deref()) else {
        tracing::debug!(?command, "no media player runs");
        return Ok(());
    };
    tracing::debug!(player, ?command, "media key");
    *last = Some(player.to_owned());
    if let Err(error) =
        timed(connection.call_method(Some(player), PATH, Some(PLAYER), command.method(), &())).await
    {
        tracing::debug!(player, ?command, "the media player refused: {error:#}");
    }
    Ok(())
}

/// The players that answer, in the bus's order.
async fn players(connection: &Connection) -> Result<Vec<(String, Playback)>> {
    let reply = timed(connection.call_method(
        Some(BUS),
        "/org/freedesktop/DBus",
        Some(BUS),
        "ListNames",
        &(),
    ))
    .await
    .context("list the media players")?;
    let names: Vec<String> = reply.body().deserialize()?;
    let mut players = Vec::new();
    for name in names {
        if !name.starts_with(PREFIX) || name == PROXY {
            continue;
        }
        match playback(connection, &name).await {
            Ok(playback) => players.push((name, playback)),
            Err(error) => tracing::debug!(name, "read a media player's status: {error:#}"),
        }
    }
    Ok(players)
}

async fn playback(connection: &Connection, name: &str) -> Result<Playback> {
    let reply = timed(connection.call_method(
        Some(name),
        PATH,
        Some(PROPERTIES),
        "Get",
        &(PLAYER, "PlaybackStatus"),
    ))
    .await?;
    let status: OwnedValue = reply.body().deserialize()?;
    Ok(match String::try_from(status)?.as_str() {
        "Playing" => Playback::Playing,
        "Paused" => Playback::Paused,
        _ => Playback::Stopped,
    })
}

/// The player a key is meant for: one that plays, else a paused one, else any. Among equals the
/// `last` one a key went to wins.
fn choose<'a>(players: &'a [(String, Playback)], last: Option<&str>) -> Option<&'a str> {
    players
        .iter()
        .min_by_key(|(name, playback)| {
            let rank = match playback {
                Playback::Playing => 0,
                Playback::Paused => 1,
                Playback::Stopped => 2,
            };
            (rank, Some(name.as_str()) != last)
        })
        .map(|(name, _)| name.as_str())
}

async fn timed<T>(call: impl Future<Output = zbus::Result<T>>) -> Result<T> {
    async { Ok(call.await?) }
        .or(async {
            async_io::Timer::after(CALL_TIMEOUT).await;
            anyhow::bail!("the bus call timed out")
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_go_to_what_plays_then_to_what_was_controlled_last() {
        use Playback::{Paused, Playing, Stopped};
        let players = |states: [Playback; 3]| {
            ["a", "b", "c"]
                .map(String::from)
                .into_iter()
                .zip(states)
                .collect::<Vec<_>>()
        };
        for (states, last, expected) in [
            ([Paused, Stopped, Playing], Some("a"), "c"),
            ([Playing, Stopped, Playing], Some("c"), "c"),
            ([Playing, Stopped, Playing], None, "a"),
            ([Stopped, Paused, Paused], Some("c"), "c"),
            ([Stopped, Paused, Stopped], Some("c"), "b"),
            ([Stopped, Stopped, Stopped], Some("gone"), "a"),
        ] {
            assert_eq!(choose(&players(states), last), Some(expected), "{states:?}");
        }
        assert_eq!(choose(&[], Some("a")), None);
    }
}
