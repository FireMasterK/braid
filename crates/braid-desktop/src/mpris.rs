//! MPRIS media control.
//!
//! Two directions are needed:
//!
//! * Reading and controlling the desktop's own players, so the phone can act as
//!   a remote control.
//! * Publishing players that live on the phone as
//!   `org.mpris.MediaPlayer2.braid_<device>` so the GNOME Shell media widget and
//!   any other MPRIS client can drive them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use braid_proto::{LoopStatus, MprisAction, MprisRequest, MprisState, seconds_to_millis};
use futures::StreamExt;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, proxy};
use zbus::{ObjectPath, OwnedVariant, Variant};

/// The MPRIS object path every player exposes.
pub const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";

/// A snapshot of a player's state, normalised for the wire.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlayerState {
    /// The player's bus name, e.g. `org.mpris.MediaPlayer2.spotify`.
    pub bus_name: String,
    /// The `org.mpris.MediaPlayer2.Identity` clients show, e.g. `Spotify`.
    ///
    /// KDE Connect names players by identity on the wire, so this is what a
    /// peer sees in `playerList`. Empty for players that only exist on the
    /// wire, where [`PlayerState::bus_name`] is already the wire name.
    pub identity: String,
    /// Track title.
    pub title: Option<String>,
    /// Track artist.
    pub artist: Option<String>,
    /// Track album.
    pub album: Option<String>,
    /// Artwork URL.
    pub album_art_url: Option<String>,
    /// Whether playback is running.
    pub is_playing: bool,
    /// Position in seconds.
    pub position_seconds: i64,
    /// Track length in seconds.
    pub length_seconds: i64,
    /// Volume as a percentage.
    pub volume_percent: i64,
    /// Playback capability flags.
    pub can_play: bool,
    /// Pause capability.
    pub can_pause: bool,
    /// Next-track capability.
    pub can_go_next: bool,
    /// Previous-track capability.
    pub can_go_previous: bool,
    /// Seek capability.
    pub can_seek: bool,
    /// `Track`, `Playlist` or `None`.
    pub loop_status: String,
    /// Shuffle state.
    pub shuffle: bool,
}

/// Which MPRIS properties changed between two published states.
///
/// Clients cache properties, and some of them never re-read a value that they
/// did not see change, so every field the wire can move has its own flag.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct StateDelta {
    metadata: bool,
    volume: bool,
    loop_status: bool,
    shuffle: bool,
    can_play: bool,
    can_pause: bool,
    can_go_next: bool,
    can_go_previous: bool,
    can_seek: bool,
    /// Set when the phone moved within the same track.
    seeked_to: Option<i64>,
}

impl PlayerState {
    /// Compare this state with the one the phone just reported.
    ///
    /// `elapsed` is how long the phone took to report it: while playing, that
    /// much forward movement is expected and is not a seek.
    fn delta(&self, next: &Self, elapsed: Duration) -> StateDelta {
        let metadata = self.title != next.title
            || self.artist != next.artist
            || self.album != next.album
            || self.album_art_url != next.album_art_url
            || self.length_seconds != next.length_seconds;
        let expected_us = if self.is_playing {
            i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX)
        } else {
            0
        };
        let previous_us = self.position_seconds * 1_000_000;
        let next_us = next.position_seconds * 1_000_000;
        let unexplained_us = next_us - previous_us - expected_us;
        // A new track starts wherever the phone says; that is a track change,
        // not a seek.
        let seeked_to = (!metadata && unexplained_us.abs() >= SEEK_THRESHOLD_US).then_some(next_us);
        StateDelta {
            metadata,
            volume: self.volume_percent != next.volume_percent,
            loop_status: self.loop_status != next.loop_status,
            shuffle: self.shuffle != next.shuffle,
            can_play: self.can_play != next.can_play,
            can_pause: self.can_pause != next.can_pause,
            can_go_next: self.can_go_next != next.can_go_next,
            can_go_previous: self.can_go_previous != next.can_go_previous,
            can_seek: self.can_seek != next.can_seek,
            seeked_to,
        }
    }
}

impl PlayerState {
    /// The name a peer knows this player by.
    ///
    /// The KDE Connect wire identifies players by MPRIS `Identity`, not by bus
    /// name, so a phone's `playerList` entry can be fed straight back into
    /// `kdeconnect.mpris.request`.
    pub fn wire_name(&self) -> &str {
        if self.identity.is_empty() { &self.bus_name } else { &self.identity }
    }

    /// Convert to the `kdeconnect.mpris` body the phone expects.
    ///
    /// Note the unit changes: MPRIS reports position and length in
    /// microseconds while the KDE Connect packet uses **milliseconds**, and
    /// volume is a percentage rather than a fraction.
    pub fn to_proto(&self) -> MprisState {
        MprisState {
            player: Some(self.wire_name().to_string()),
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            now_playing: Some(match (&self.artist, &self.title) {
                (Some(artist), Some(title)) => format!("{artist} - {title}"),
                (None, Some(title)) => title.clone(),
                _ => String::new(),
            }),
            album_art_url: self.album_art_url.clone(),
            is_playing: Some(self.is_playing),
            pos: Some(seconds_to_millis(self.position_seconds)),
            length: Some(seconds_to_millis(self.length_seconds)),
            volume: Some(self.volume_percent),
            loop_status: (!self.loop_status.is_empty()).then(|| self.loop_status.clone()),
            shuffle: Some(self.shuffle),
            can_play: Some(self.can_play),
            can_pause: Some(self.can_pause),
            can_go_next: Some(self.can_go_next),
            can_go_previous: Some(self.can_go_previous),
            can_seek: Some(self.can_seek),
            ..MprisState::default()
        }
    }

    /// Convert from the `kdeconnect.mpris` body a phone sends.
    ///
    /// The inverse of [`PlayerState::to_proto`]: the packet's milliseconds
    /// become the seconds this type stores.
    pub fn from_proto(state: &MprisState) -> Self {
        Self {
            bus_name: state.player.clone().unwrap_or_default(),
            // A remote player is already named by the peer's spelling, which
            // is its identity, so there is no second name to carry.
            identity: String::new(),
            title: state.title.clone(),
            artist: state.artist.clone(),
            album: state.album.clone(),
            album_art_url: state.album_art_url.clone(),
            is_playing: state.is_playing.unwrap_or(false),
            position_seconds: state.position_seconds().unwrap_or(0),
            length_seconds: state.length_seconds().unwrap_or(0),
            volume_percent: state.volume.unwrap_or(0).clamp(0, 100),
            can_play: state.can_play.unwrap_or(true),
            can_pause: state.can_pause.unwrap_or(true),
            can_go_next: state.can_go_next.unwrap_or(false),
            can_go_previous: state.can_go_previous.unwrap_or(false),
            can_seek: state.can_seek.unwrap_or(false),
            loop_status: state
                .loop_status
                .clone()
                .filter(|status| LoopStatus::from_str_opt(status).is_some())
                .unwrap_or_else(|| LoopStatus::None.as_str().to_string()),
            shuffle: state.shuffle.unwrap_or(false),
        }
    }
}

#[proxy(interface = "org.mpris.MediaPlayer2.Player", default_path = "/org/mpris/MediaPlayer2")]
trait MprisPlayer {
    /// Resume playback.
    fn play(&self) -> zbus::Result<()>;
    /// Pause playback.
    fn pause(&self) -> zbus::Result<()>;
    /// Toggle playback.
    fn play_pause(&self) -> zbus::Result<()>;
    /// Stop playback.
    fn stop(&self) -> zbus::Result<()>;
    /// Skip forward.
    fn next(&self) -> zbus::Result<()>;
    /// Skip backward.
    fn previous(&self) -> zbus::Result<()>;
    /// Seek by a relative offset in microseconds.
    fn seek(&self, offset: i64) -> zbus::Result<()>;
    /// Seek to an absolute position in microseconds.
    fn set_position(&self, track_id: ObjectPath<'_>, position: i64) -> zbus::Result<()>;

    /// The player jumped to a new position, in microseconds.
    #[zbus(signal)]
    fn seeked(&self, position: i64) -> zbus::Result<()>;

    /// `Playing`, `Paused` or `Stopped`.
    #[zbus(property)]
    fn playback_status(&self) -> zbus::Result<String>;
    /// Track metadata.
    #[zbus(property)]
    fn metadata(&self) -> zbus::Result<HashMap<String, OwnedVariant>>;
    /// Position within the track, in microseconds.
    #[zbus(property)]
    fn position(&self) -> zbus::Result<i64>;
    /// Length of the track, in microseconds.
    #[zbus(property)]
    fn volume(&self) -> zbus::Result<f64>;
    /// Set the volume, as a fraction.
    #[zbus(property)]
    fn set_volume(&self, volume: f64) -> zbus::Result<()>;
    /// `Track`, `Playlist` or `None`.
    #[zbus(property)]
    fn loop_status(&self) -> zbus::Result<String>;
    /// Set the loop status.
    #[zbus(property)]
    fn set_loop_status(&self, status: &str) -> zbus::Result<()>;
    /// Shuffle state.
    #[zbus(property)]
    fn shuffle(&self) -> zbus::Result<bool>;
    /// Set shuffle.
    #[zbus(property)]
    fn set_shuffle(&self, shuffle: bool) -> zbus::Result<()>;

    /// Playback capability flags.
    #[zbus(property)]
    fn can_play(&self) -> zbus::Result<bool>;
    /// Pause capability.
    #[zbus(property)]
    fn can_pause(&self) -> zbus::Result<bool>;
    /// Next-track capability.
    #[zbus(property)]
    fn can_go_next(&self) -> zbus::Result<bool>;
    /// Previous-track capability.
    #[zbus(property)]
    fn can_go_previous(&self) -> zbus::Result<bool>;
    /// Seek capability.
    #[zbus(property)]
    fn can_seek(&self) -> zbus::Result<bool>;
}

#[proxy(interface = "org.mpris.MediaPlayer2", default_path = "/org/mpris/MediaPlayer2")]
trait MprisRoot {
    /// Human readable player name.
    #[zbus(property)]
    fn identity(&self) -> zbus::Result<String>;
}

/// Reads and drives the session's MPRIS players.
#[derive(Debug, Clone)]
pub struct MprisService {
    connection: Connection,
}

impl MprisService {
    /// Use an existing session bus connection.
    pub fn new(connection: Connection) -> Self {
        Self { connection }
    }

    /// Connect to the session bus.
    pub async fn connect() -> Result<Self> {
        Ok(Self::new(Connection::session().await?))
    }

    /// Every MPRIS player currently on the bus, named the way peers name them.
    ///
    /// These are `Identity` strings, not bus names: `kdeconnect.mpris`'s
    /// `playerList` carries identities, so this list can go on the wire as-is.
    /// Duplicates are dropped because two players with one identity are
    /// indistinguishable to the peer anyway. Players braid itself publishes are
    /// excluded so a phone player cannot be echoed back to the phone.
    pub async fn list_players(&self) -> Result<Vec<String>> {
        local_player_wire_names(&self.connection).await
    }

    /// The player's human readable name, falling back to the bus name.
    pub async fn identity(&self, bus_name: &str) -> String {
        player_identity(&self.connection, bus_name).await
    }

    /// The bus name behind the name a peer used.
    ///
    /// Peers speak identities, while D-Bus proxies need the bus name. Bus names
    /// and the trailing `spotify`-style component are accepted too, so a D-Bus
    /// client can pass whichever it has.
    pub async fn bus_name_for(&self, name: &str) -> Option<String> {
        let candidates = local_player_names(&self.connection).await.ok()?;
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(exact) = candidates.iter().find(|bus_name| bus_name.as_str() == trimmed) {
            return Some(exact.clone());
        }
        for bus_name in &candidates {
            if player_identity(&self.connection, bus_name).await == trimmed {
                return Some(bus_name.clone());
            }
        }
        for bus_name in &candidates {
            let short = bus_name.rsplit('.').next().unwrap_or_default();
            if short == trimmed || short.eq_ignore_ascii_case(trimmed) {
                return Some(bus_name.clone());
            }
        }
        for bus_name in &candidates {
            if player_identity(&self.connection, bus_name).await.eq_ignore_ascii_case(trimmed) {
                return Some(bus_name.clone());
            }
        }
        None
    }

    /// Read a player's full state.
    pub async fn player_state(&self, bus_name: &str) -> Result<PlayerState> {
        let proxy = self.player_proxy(bus_name).await?;
        read_player_state(&self.connection, &proxy, bus_name).await
    }

    /// Perform a transport action.
    pub async fn control(&self, bus_name: &str, action: MprisAction) -> Result<()> {
        let proxy = self.player_proxy(bus_name).await?;
        match action {
            MprisAction::Play => proxy.play().await?,
            MprisAction::Pause => proxy.pause().await?,
            MprisAction::PlayPause => proxy.play_pause().await?,
            MprisAction::Stop => proxy.stop().await?,
            MprisAction::Next => proxy.next().await?,
            MprisAction::Previous => proxy.previous().await?,
        }
        Ok(())
    }

    /// Set the volume from a percentage.
    pub async fn set_volume(&self, bus_name: &str, percent: i64) -> Result<()> {
        let proxy = self.player_proxy(bus_name).await?;
        proxy.set_volume((percent.clamp(0, 100) as f64) / 100.0).await?;
        Ok(())
    }

    /// Pause every local player that is playing, returning the ones paused.
    ///
    /// This is what a ringing or answered call does: music the user is
    /// listening to should not compete with the call. Only players that were
    /// playing are paused, so a player already paused for the user's own
    /// reasons is left alone. The returned bus names are what
    /// [`MprisService::resume_paused`] needs to undo exactly this change.
    pub async fn pause_all_playing(&self) -> Result<Vec<String>> {
        let mut paused = Vec::new();
        for bus_name in local_player_names(&self.connection).await? {
            let Ok(proxy) = self.player_proxy(&bus_name).await else {
                continue;
            };
            if !matches!(proxy.playback_status().await.as_deref(), Ok("Playing")) {
                continue;
            }
            if !proxy.can_pause().await.unwrap_or(false) {
                continue;
            }
            if let Err(error) = proxy.pause().await {
                tracing::debug!(%error, player = %bus_name, "pausing a player for a call failed");
                continue;
            }
            paused.push(bus_name);
        }
        Ok(paused)
    }

    /// Resume the players a previous [`MprisService::pause_all_playing`] paused.
    ///
    /// A player the user has since resumed or stopped is left alone: only
    /// players still paused when the call ends are started again, so the
    /// restore never overrides a choice the user made during the call.
    pub async fn resume_paused(&self, players: &[String]) -> Result<()> {
        for bus_name in players {
            let Ok(proxy) = self.player_proxy(bus_name).await else {
                continue;
            };
            if !matches!(proxy.playback_status().await.as_deref(), Ok("Paused")) {
                continue;
            }
            if !proxy.can_play().await.unwrap_or(false) {
                continue;
            }
            if let Err(error) = proxy.play().await {
                tracing::debug!(%error, player = %bus_name, "resuming a player after a call failed");
            }
        }
        Ok(())
    }

    /// Set the loop status.
    pub async fn set_loop_status(&self, bus_name: &str, status: LoopStatus) -> Result<()> {
        let proxy = self.player_proxy(bus_name).await?;
        proxy.set_loop_status(status.as_str()).await?;
        Ok(())
    }

    /// Set shuffle.
    pub async fn set_shuffle(&self, bus_name: &str, shuffle: bool) -> Result<()> {
        let proxy = self.player_proxy(bus_name).await?;
        proxy.set_shuffle(shuffle).await?;
        Ok(())
    }

    /// Seek by a relative offset, in microseconds.
    pub async fn seek(&self, bus_name: &str, offset_us: i64) -> Result<()> {
        let proxy = self.player_proxy(bus_name).await?;
        proxy.seek(offset_us).await?;
        Ok(())
    }

    /// Seek to an absolute position, in seconds.
    pub async fn set_position(&self, bus_name: &str, seconds: i64) -> Result<()> {
        let proxy = self.player_proxy(bus_name).await?;
        let metadata = proxy.metadata().await.unwrap_or_default();
        let track_id = metadata_string(&metadata, "mpris:trackid")
            .unwrap_or_else(|| "/org/mpris/MediaPlayer2/TrackList/NoTrack".to_string());
        let track_id = ObjectPath::try_from(track_id.as_str())
            .context("track id is not a valid object path")?;
        proxy.set_position(track_id, seconds * 1_000_000).await?;
        Ok(())
    }

    async fn player_proxy(&self, bus_name: &str) -> Result<MprisPlayerProxy<'static>> {
        Ok(MprisPlayerProxy::builder(&self.connection)
            .destination(bus_name.to_owned())
            // State is read fresh: `Position` is not announced with
            // `PropertiesChanged`, so a caching proxy would keep reporting the
            // position the player had when the proxy was built.
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?)
    }
}

/// Every player on the session bus, excluding braid's own published players.
async fn local_player_names(connection: &Connection) -> Result<Vec<String>> {
    let dbus = zbus::fdo::DBusProxy::new(connection).await?;
    let names = dbus.list_names().await.context("listing bus names")?;
    Ok(names
        .into_iter()
        .map(|name| name.as_str().to_owned())
        .filter(|name| is_local_player_name(name))
        .collect())
}

/// Every local player, named by identity the way the wire names them.
async fn local_player_wire_names(connection: &Connection) -> Result<Vec<String>> {
    let mut wire_names: Vec<String> = Vec::new();
    for bus_name in local_player_names(connection).await? {
        let identity = player_identity(connection, &bus_name).await;
        if !wire_names.contains(&identity) {
            wire_names.push(identity);
        }
    }
    Ok(wire_names)
}

/// A player's `Identity`, falling back to the bus name when it has none.
async fn player_identity(connection: &Connection, bus_name: &str) -> String {
    let builder = MprisRootProxy::builder(connection).destination(bus_name.to_owned());
    match builder.build().await {
        Ok(proxy) => proxy.identity().await.unwrap_or_else(|_| bus_name.to_owned()),
        Err(_) => bus_name.to_owned(),
    }
}

/// Whether a bus name is a media player braid should read and control.
///
/// Braid's published players live under `org.mpris.MediaPlayer2.braid_*`; they
/// mirror a phone's players and must not be echoed back to it.
fn is_local_player_name(name: &str) -> bool {
    name.starts_with("org.mpris.MediaPlayer2.") && !name.contains(".braid_")
}

/// Read everything MPRIS exposes about one player.
async fn read_player_state(
    connection: &Connection,
    proxy: &MprisPlayerProxy<'_>,
    bus_name: &str,
) -> Result<PlayerState> {
    let playback_status = proxy.playback_status().await.unwrap_or_default();
    let metadata = proxy.metadata().await.unwrap_or_default();

    let position_us = proxy.position().await.unwrap_or(0);
    let length_us = metadata_i64(&metadata, "mpris:length").unwrap_or(0);
    let volume = proxy.volume().await.unwrap_or(0.0);
    let identity = player_identity(connection, bus_name).await;
    let reported_loop = proxy.loop_status().await.ok();

    Ok(PlayerState {
        bus_name: bus_name.to_owned(),
        identity,
        title: metadata_string(&metadata, "xesam:title"),
        artist: metadata_string_list(&metadata, "xesam:artist"),
        album: metadata_string(&metadata, "xesam:album"),
        album_art_url: metadata_string(&metadata, "mpris:artUrl"),
        is_playing: playback_status == "Playing",
        position_seconds: position_us / 1_000_000,
        length_seconds: length_us / 1_000_000,
        volume_percent: (volume * 100.0).round().clamp(0.0, 100.0) as i64,
        can_play: proxy.can_play().await.unwrap_or(false),
        can_pause: proxy.can_pause().await.unwrap_or(false),
        can_go_next: proxy.can_go_next().await.unwrap_or(false),
        can_go_previous: proxy.can_go_previous().await.unwrap_or(false),
        can_seek: proxy.can_seek().await.unwrap_or(false),
        // Players do report loop values outside the three MPRIS spellings;
        // clamp to one the phone's player accepts rather than forwarding a
        // value it would reject.
        loop_status: normalised_loop_status(reported_loop.as_deref()),
        shuffle: proxy.shuffle().await.unwrap_or(false),
    })
}

/// Clamp a player's reported loop status to a spelling the wire carries.
fn normalised_loop_status(reported: Option<&str>) -> String {
    reported.and_then(LoopStatus::from_str_opt).unwrap_or(LoopStatus::None).as_str().to_owned()
}

/// How long to let a burst of property changes settle before re-reading a
/// player.
const WATCH_DEBOUNCE: Duration = Duration::from_millis(120);

/// How far the published position must move before a phone update counts as a
/// seek worth signalling. Playback advances the position continuously, so
/// small differences are drift, not a jump.
const SEEK_THRESHOLD_US: i64 = 1_000_000;

/// A change among the session's own players.
#[derive(Debug, Clone, PartialEq)]
pub enum MprisEvent {
    /// The set of players on the bus changed.
    ///
    /// The list holds wire names (identities), ready to become a
    /// `playerList`.
    Players(Vec<String>),
    /// One player's state changed.
    Player(PlayerState),
}

/// Watches the session bus for local player changes.
///
/// This is what makes braid *controlled* rather than just *controlling*: the
/// phone needs to hear when playback starts, the track changes or someone on
/// the desktop seeks, otherwise its media remote sits on a stale track and a
/// stale play/pause button.
#[derive(Debug)]
pub struct MprisWatcher {
    events: mpsc::Receiver<MprisEvent>,
    task: JoinHandle<()>,
}

impl MprisWatcher {
    /// Start watching `connection`'s session.
    pub fn spawn(connection: Connection) -> Self {
        let (sender, events) = mpsc::channel(64);
        let task = tokio::spawn(async move {
            if let Err(error) = watch_local_players(connection, sender).await {
                tracing::debug!(%error, "watching MPRIS players stopped");
            }
        });
        Self { events, task }
    }

    /// The next change, or `None` once watching has stopped.
    pub async fn recv(&mut self) -> Option<MprisEvent> {
        self.events.recv().await
    }
}

impl Drop for MprisWatcher {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Follow player names and per-player property changes until the bus goes
/// away.
async fn watch_local_players(
    connection: Connection,
    events: mpsc::Sender<MprisEvent>,
) -> Result<()> {
    let dbus = zbus::fdo::DBusProxy::new(&connection).await.context("reading the bus daemon")?;
    let mut owner_changes =
        dbus.receive_name_owner_changed().await.context("watching bus name owners")?;

    let mut watching: HashMap<String, JoinHandle<()>> = HashMap::new();
    refresh_players(&connection, &events, &mut watching).await;

    while let Some(signal) = owner_changes.next().await {
        let Ok(args) = signal.args() else {
            continue;
        };
        if !is_local_player_name(args.name().as_str()) {
            continue;
        }
        refresh_players(&connection, &events, &mut watching).await;
    }
    Ok(())
}

/// Re-list the bus, start and stop per-player watchers, and report the list.
async fn refresh_players(
    connection: &Connection,
    events: &mpsc::Sender<MprisEvent>,
    watching: &mut HashMap<String, JoinHandle<()>>,
) {
    let players = match local_player_names(connection).await {
        Ok(players) => players,
        Err(error) => {
            tracing::debug!(%error, "listing MPRIS players failed");
            return;
        }
    };

    for (name, task) in watching.iter() {
        if !players.contains(name) {
            task.abort();
        }
    }
    watching.retain(|name, _| players.contains(name));

    let mut wire_names: Vec<String> = Vec::new();
    for bus_name in &players {
        let identity = player_identity(connection, bus_name).await;
        if !wire_names.contains(&identity) {
            wire_names.push(identity);
        }
    }

    for name in &players {
        if watching.contains_key(name) {
            continue;
        }
        let connection = connection.clone();
        let bus_name = name.clone();
        let events = events.clone();
        // Wait until the watcher has attached its signal subscriptions before
        // announcing the list: a player that changes in that gap would
        // otherwise be reported a track behind, or not at all.
        let (ready, attached) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            if let Err(error) = watch_player(connection, bus_name.clone(), events, ready).await {
                tracing::debug!(%error, player = %bus_name, "watching a player stopped");
            }
        });
        watching.insert(name.clone(), task);
        let _ = attached.await;
    }

    if events.send(MprisEvent::Players(wire_names)).await.is_err() {
        tracing::trace!("nobody is listening for MPRIS players");
    }
}

/// Follow one player's properties and `Seeked` signal.
async fn watch_player(
    connection: Connection,
    bus_name: String,
    events: mpsc::Sender<MprisEvent>,
    ready: tokio::sync::oneshot::Sender<()>,
) -> Result<()> {
    // zbus feeds the `*_changed` streams from its property cache, so this
    // proxy has to keep caching even though its values can be stale.
    let signals = MprisPlayerProxy::builder(&connection)
        .destination(bus_name.clone())
        .build()
        .await
        .context("building a player proxy")?;

    // Reads go through a proxy without a cache: `Position` is not announced
    // with `PropertiesChanged` (a seek only produces `Seeked`), so a cache
    // would keep reporting the position the player had when watching began.
    let reader = MprisPlayerProxy::builder(&connection)
        .destination(bus_name.clone())
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .context("building a player proxy")?;

    let mut metadata = signals.receive_metadata_changed().await;
    let mut playback_status = signals.receive_playback_status_changed().await;
    let mut volume = signals.receive_volume_changed().await;
    let mut loop_status = signals.receive_loop_status_changed().await;
    let mut shuffle = signals.receive_shuffle_changed().await;
    let mut seeked = signals.receive_seeked().await?;

    // Every stream is attached; a change from here on is seen.
    let _ = ready.send(());

    loop {
        tokio::select! {
            changed = metadata.next() => if changed.is_none() { break },
            changed = playback_status.next() => if changed.is_none() { break },
            changed = volume.next() => if changed.is_none() { break },
            changed = loop_status.next() => if changed.is_none() { break },
            changed = shuffle.next() => if changed.is_none() { break },
            changed = seeked.next() => if changed.is_none() { break },
        }

        // Metadata and playback status usually change together, and a track
        // change produces a burst; read once after it settles.
        tokio::time::sleep(WATCH_DEBOUNCE).await;

        match read_player_state(&connection, &reader, &bus_name).await {
            Ok(state) => {
                if events.send(MprisEvent::Player(state)).await.is_err() {
                    break;
                }
            }
            Err(error) => {
                tracing::debug!(%error, player = %bus_name, "reading a changed player failed");
            }
        }
    }
    Ok(())
}

/// The MPRIS bus name braid publishes a remote player under.
pub fn remote_player_bus_name(device_id: &str, player: &str) -> String {
    let device = &device_id[..device_id.len().min(12)];
    format!("org.mpris.MediaPlayer2.braid_{device}_{}", bus_element(player))
}

/// Turn a peer's player name into a legal, stable bus-name element.
///
/// D-Bus allows only `[A-Za-z0-9_-]` in an element and forbids a leading digit,
/// and phones really do report names like `808 Player`, `VLC!` or a localised
/// name with no ASCII at all. The hash keeps names that sanitise alike (`VLC!`
/// and `VLC?`, or two non-ASCII names) from fighting over one bus name, which
/// would leave one of the players unaddressable.
fn bus_element(name: &str) -> String {
    let mut element: String =
        name.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    if element.is_empty() {
        element.push('_');
    }
    if element.starts_with(|c: char| c.is_ascii_digit()) {
        element.insert(0, '_');
    }
    format!("{element}_{:08x}", short_hash(name))
}

/// FNV-1a, for names that must be stable across restarts but not secret.
fn short_hash(value: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in value.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// A player that lives on a paired device, published on the session bus.
///
/// Each instance owns its own bus connection because MPRIS clients resolve a
/// player by well-known name *and* `/org/mpris/MediaPlayer2`; two players
/// cannot share a connection and still be distinguishable.
#[derive(Debug, Clone)]
pub struct RemotePlayer {
    inner: Arc<RemotePlayerInner>,
    connection: Connection,
    bus_name: String,
}

#[derive(Debug)]
struct RemotePlayerInner {
    state: Mutex<PublishedState>,
    /// What MPRIS clients see as the player's name.
    identity: String,
    /// Called when a local client drives the remote player, so the device can
    /// send the matching `kdeconnect.mpris.request`.
    on_request: RequestCallback,
}

/// The state clients see, and when the phone reported it.
#[derive(Debug)]
struct PublishedState {
    state: PlayerState,
    /// When the phone last reported this state. Playback advances the position
    /// between reports, and MPRIS only wants `Seeked` for movement that time
    /// passing does not explain.
    at: Instant,
}

/// Boxed control callback with a `Debug` implementation.
struct RequestCallback(#[allow(clippy::type_complexity)] Box<dyn Fn(MprisRequest) + Send + Sync>);

impl std::fmt::Debug for RequestCallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<callback>")
    }
}

impl RemotePlayer {
    /// Publish a remote player. `on_request` receives control requests.
    ///
    /// `identity` is what MPRIS clients show, e.g. `Spotify on Pixel`.
    pub async fn publish(
        device_id: &str,
        player: &str,
        identity: impl Into<String>,
        state: PlayerState,
        on_request: impl Fn(MprisRequest) + Send + Sync + 'static,
    ) -> Result<Self> {
        let bus_name = remote_player_bus_name(device_id, player);
        let connection = Connection::session().await?;

        let player = RemotePlayer {
            inner: Arc::new(RemotePlayerInner {
                state: Mutex::new(PublishedState { state, at: Instant::now() }),
                identity: identity.into(),
                on_request: RequestCallback(Box::new(on_request)),
            }),
            connection,
            bus_name: bus_name.clone(),
        };

        // MPRIS needs two interfaces at the same object path. zbus exports one
        // interface per Rust type, so each is a thin newtype over the shared
        // state rather than two impl blocks on `RemotePlayer`.
        player.connection.object_server().at(MPRIS_PATH, RemotePlayerRoot(player.clone())).await?;
        player
            .connection
            .object_server()
            .at(MPRIS_PATH, RemotePlayerPlayer(player.clone()))
            .await?;

        // Claim the name last. Clients react to the name appearing by
        // introspecting it at once; GNOME Shell in particular caches `CanPlay`
        // from that first `GetAll` and never re-reads it, so a name that
        // resolves before the objects exist leaves the player hidden forever.
        player.connection.request_name(bus_name).await?;
        Ok(player)
    }

    /// The well-known name this player owns.
    pub fn bus_name(&self) -> &str {
        &self.bus_name
    }

    /// The name MPRIS clients show for this player.
    pub fn identity(&self) -> &str {
        &self.inner.identity
    }

    /// The state currently published for this player.
    pub fn state(&self) -> PlayerState {
        self.inner.state.lock().unwrap().state.clone()
    }

    /// Replace the published state and emit `PropertiesChanged`.
    ///
    /// A position that moved without the track changing also emits `Seeked`,
    /// because MPRIS clients use that signal — not the `Position` property — to
    /// follow a seek made on the phone.
    pub async fn update(&self, state: PlayerState) -> Result<()> {
        let delta = {
            let mut guard = self.inner.state.lock().unwrap();
            let delta = guard.state.delta(&state, guard.at.elapsed());
            *guard = PublishedState { state, at: Instant::now() };
            delta
        };

        let emitter = SignalEmitter::new(&self.connection, MPRIS_PATH)?;
        let player = RemotePlayerPlayer(self.clone());
        if delta.metadata {
            player.metadata_changed(&emitter).await?;
        }
        if delta.volume {
            player.volume_changed(&emitter).await?;
        }
        if delta.loop_status {
            player.loop_status_changed(&emitter).await?;
        }
        if delta.shuffle {
            player.shuffle_changed(&emitter).await?;
        }
        // Capability flags rarely move, but a client that cached them (GNOME
        // Shell hides players whose `CanPlay` was false) only learns about a
        // change from their own `PropertiesChanged` entry.
        if delta.can_play {
            player.can_play_changed(&emitter).await?;
        }
        if delta.can_pause {
            player.can_pause_changed(&emitter).await?;
        }
        if delta.can_go_next {
            player.can_go_next_changed(&emitter).await?;
        }
        if delta.can_go_previous {
            player.can_go_previous_changed(&emitter).await?;
        }
        if delta.can_seek {
            player.can_seek_changed(&emitter).await?;
        }
        player.playback_status_changed(&emitter).await?;
        player.position_changed(&emitter).await?;
        if let Some(position_us) = delta.seeked_to {
            RemotePlayerPlayer::seeked(&emitter, position_us).await?;
        }
        Ok(())
    }

    /// Move the published position without waiting for the phone to report it.
    ///
    /// MPRIS clients expect a seek to take effect immediately; the phone's own
    /// update arrives later and corrects any drift.
    fn set_position_locally(&self, position_us: i64) {
        let position_us = position_us.max(0);
        {
            let mut guard = self.inner.state.lock().unwrap();
            guard.state.position_seconds = position_us / 1_000_000;
            // The phone's next report covers this jump; do not count the time
            // between as playback.
            guard.at = Instant::now();
        }
        let player = self.clone();
        tokio::spawn(async move {
            let Ok(emitter) = SignalEmitter::new(&player.connection, MPRIS_PATH) else {
                return;
            };
            let iface = RemotePlayerPlayer(player);
            let _ = iface.position_changed(&emitter).await;
            let _ = RemotePlayerPlayer::seeked(&emitter, position_us).await;
        });
    }

    /// Stop owning the bus name.
    pub async fn close(&self) -> Result<()> {
        // Drop the name first: clients then see the player disappear as one
        // event instead of a name whose objects have already been removed.
        // Releasing a name twice is harmless here, so a repeated close is not
        // an error.
        let _ = self.connection.release_name(self.bus_name.clone()).await;
        self.connection.object_server().remove::<RemotePlayerPlayer, _>(MPRIS_PATH).await?;
        self.connection.object_server().remove::<RemotePlayerRoot, _>(MPRIS_PATH).await?;
        Ok(())
    }

    fn emit(&self, request: MprisRequest) {
        (self.inner.on_request.0)(request);
    }

    fn snapshot(&self) -> PlayerState {
        self.inner.state.lock().unwrap().state.clone()
    }
}

/// The `org.mpris.MediaPlayer2` half of a remote player.
#[derive(Debug, Clone)]
pub struct RemotePlayerRoot(RemotePlayer);

/// The `org.mpris.MediaPlayer2.Player` half of a remote player.
#[derive(Debug, Clone)]
pub struct RemotePlayerPlayer(RemotePlayer);

macro_rules! forward_to_remote_player {
    ($($wrapper:ty),+ $(,)?) => {
        $(
            impl std::ops::Deref for $wrapper {
                type Target = RemotePlayer;

                fn deref(&self) -> &Self::Target {
                    &self.0
                }
            }
        )+
    };
}

forward_to_remote_player!(RemotePlayerRoot, RemotePlayerPlayer);

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl RemotePlayerRoot {
    /// The player name shown by clients.
    #[zbus(property)]
    fn identity(&self) -> String {
        self.inner.identity.clone()
    }

    /// Remote players cannot quit the app.
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }

    /// Remote players cannot raise a window.
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }

    /// There is no track list.
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    /// The desktop file name clients should use for the icon.
    ///
    /// Empty on purpose: a phone's players are not Braid's own media, and the
    /// Shell's media widget titles a source with the desktop file's app name
    /// when one resolves. Naming `dev.braid.BraidApp` here would show every
    /// phone player as "Braid" and make them indistinguishable; with no entry
    /// the widget falls back to [`RemotePlayerRoot::identity`], which carries
    /// the player and the phone it lives on.
    #[zbus(property)]
    fn desktop_entry(&self) -> String {
        String::new()
    }

    /// Supported URI schemes.
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }

    /// Supported MIME types.
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }

    /// Not supported for remote players.
    fn raise(&self) {}

    /// Not supported for remote players.
    fn quit(&self) {}
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl RemotePlayerPlayer {
    /// Resume playback on the phone.
    fn play(&self) {
        self.emit(control(self.snapshot().bus_name.as_str(), MprisAction::Play));
    }

    /// Pause playback on the phone.
    fn pause(&self) {
        self.emit(control(self.snapshot().bus_name.as_str(), MprisAction::Pause));
    }

    /// Toggle playback on the phone.
    fn play_pause(&self) {
        self.emit(control(self.snapshot().bus_name.as_str(), MprisAction::PlayPause));
    }

    /// Stop playback on the phone.
    fn stop(&self) {
        self.emit(control(self.snapshot().bus_name.as_str(), MprisAction::Stop));
    }

    /// Skip to the next track.
    fn next(&self) {
        self.emit(control(self.snapshot().bus_name.as_str(), MprisAction::Next));
    }

    /// Skip to the previous track.
    fn previous(&self) {
        self.emit(control(self.snapshot().bus_name.as_str(), MprisAction::Previous));
    }

    /// Seek by a relative offset in microseconds.
    fn seek(&self, offset: i64) {
        let mut request = property_request(&self.snapshot());
        request.seek = Some(offset);
        self.emit(request);

        let position_us = self.snapshot().position_seconds * 1_000_000 + offset;
        self.set_position_locally(position_us);
    }

    /// Seek to an absolute position in microseconds.
    fn set_position(&self, track: ObjectPath<'_>, position: i64) {
        // `SetPosition` names the track it applies to. Clients send whatever
        // `mpris:trackid` they last read, so a mismatch means the track changed
        // under them and the call must be ignored rather than bent to the new
        // track (MPRIS spec, `org.mpris.MediaPlayer2.Player.SetPosition`).
        let state = self.snapshot();
        if track.as_str() != track_id(&state).as_str() {
            tracing::debug!(
                track = %track,
                current = %track_id(&state),
                "ignoring a SetPosition for a track this player is not on"
            );
            return;
        }

        let mut request = property_request(&state);
        // The wire carries milliseconds, not seconds or microseconds.
        request.set_position = Some(millis_from_micros(position));
        self.emit(request);

        self.set_position_locally(position);
    }

    /// Emitted when playback jumps, so clients move their slider now.
    #[zbus(signal)]
    async fn seeked(emitter: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;

    /// No-op for a player we do not own the window of.
    fn open_uri(&self, _uri: String) {}

    /// `Playing`, `Paused` or `Stopped`.
    #[zbus(property)]
    fn playback_status(&self) -> String {
        if self.snapshot().is_playing { "Playing".to_string() } else { "Paused".to_string() }
    }

    /// The current track's metadata.
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedVariant> {
        let state = self.snapshot();
        let mut metadata: HashMap<String, OwnedVariant> = HashMap::new();

        if let Ok(value) = OwnedVariant::try_from(Variant::from(track_id(&state))) {
            metadata.insert("mpris:trackid".into(), value);
        }
        // Empty strings mean "the phone has no track", not a track with a blank
        // title: clients fall back to their own "Unknown title"/"Unknown
        // artist" placeholders only when the member is absent.
        if let Some(title) = state.title.filter(|title| !title.is_empty())
            && let Ok(value) = OwnedVariant::try_from(Variant::from(title))
        {
            metadata.insert("xesam:title".into(), value);
        }
        if let Some(artist) = state.artist.filter(|artist| !artist.is_empty())
            && let Ok(value) = OwnedVariant::try_from(Variant::from(vec![artist]))
        {
            metadata.insert("xesam:artist".into(), value);
        }
        if let Some(album) = state.album.filter(|album| !album.is_empty())
            && let Ok(value) = OwnedVariant::try_from(Variant::from(album))
        {
            metadata.insert("xesam:album".into(), value);
        }
        if let Some(art) = state.album_art_url.filter(|art| !art.is_empty())
            && let Ok(value) = OwnedVariant::try_from(Variant::from(art))
        {
            metadata.insert("mpris:artUrl".into(), value);
        }
        if let Ok(value) = OwnedVariant::try_from(Variant::from(state.length_seconds * 1_000_000)) {
            metadata.insert("mpris:length".into(), value);
        }
        metadata
    }

    /// Position within the track, in microseconds.
    #[zbus(property)]
    fn position(&self) -> i64 {
        self.snapshot().position_seconds * 1_000_000
    }

    /// Volume as a fraction.
    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.snapshot().volume_percent as f64 / 100.0
    }

    /// Set the volume as a fraction.
    #[zbus(property)]
    fn set_volume(&self, volume: f64) {
        let mut request = property_request(&self.snapshot());
        request.set_volume = Some((volume * 100.0).round().clamp(0.0, 100.0) as i64);
        self.emit(request);
    }

    /// Loop status.
    #[zbus(property)]
    fn loop_status(&self) -> String {
        self.snapshot().loop_status
    }

    /// Set the loop status.
    #[zbus(property)]
    fn set_loop_status(&self, status: String) {
        // Only the three MPRIS spellings mean anything on the wire; forwarding
        // anything else would have the phone reject or misread the update.
        if LoopStatus::from_str_opt(&status).is_none() {
            tracing::debug!(status, "ignoring an unknown loop status");
            return;
        }
        let mut request = property_request(&self.snapshot());
        request.set_loop_status = Some(status);
        self.emit(request);
    }

    /// Shuffle state.
    #[zbus(property)]
    fn shuffle(&self) -> bool {
        self.snapshot().shuffle
    }

    /// Set shuffle.
    #[zbus(property)]
    fn set_shuffle(&self, shuffle: bool) {
        let mut request = property_request(&self.snapshot());
        request.set_shuffle = Some(shuffle);
        self.emit(request);
    }

    /// Rate, fixed at 1.0.
    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }

    /// Minimum rate.
    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    /// Maximum rate.
    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }

    /// Playback capability flags.
    #[zbus(property)]
    fn can_play(&self) -> bool {
        self.snapshot().can_play
    }

    /// Pause capability.
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.snapshot().can_pause
    }

    /// Next-track capability.
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.snapshot().can_go_next
    }

    /// Previous-track capability.
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.snapshot().can_go_previous
    }

    /// Seek capability.
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        self.snapshot().can_seek
    }

    /// Control capability, always true.
    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
}

/// Build a transport control request for `player`.
fn control(player: &str, action: MprisAction) -> MprisRequest {
    MprisRequest::action(player, action)
}

/// Build a request that carries only property changes.
///
/// `MprisRequest::action` always names a transport action; volume, loop status,
/// shuffle, seek and position are independent members the wire allows on their
/// own, so they must not smuggle in a `PlayPause` as well.
fn property_request(state: &PlayerState) -> MprisRequest {
    MprisRequest { player: state.wire_name().to_string(), ..MprisRequest::default() }
}

/// Convert MPRIS microseconds to the milliseconds the wire carries.
fn millis_from_micros(micros: i64) -> i64 {
    micros / 1_000
}

/// A stable object path for the track a remote player is on.
///
/// MPRIS clients use `mpris:trackid` to notice track changes and to call
/// `SetPosition`. The real id only exists on the phone, so derive one from the
/// metadata braid mirrors; it changes exactly when the track does.
fn track_id(state: &PlayerState) -> ObjectPath<'static> {
    let key = format!(
        "{}|{}|{}",
        state.artist.as_deref().unwrap_or_default(),
        state.title.as_deref().unwrap_or_default(),
        state.album.as_deref().unwrap_or_default()
    );
    let hash = short_hash(&key);
    ObjectPath::try_from(format!("/dev/braid/track/{hash:016x}")).unwrap_or_else(|_| {
        ObjectPath::from_static_str("/org/mpris/MediaPlayer2/TrackList/NoTrack")
            .expect("the no-track path is a valid object path")
    })
}

fn metadata_string(metadata: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    let value = metadata.get(key)?;
    match &**value {
        Variant::Str(text) => Some(text.as_str().to_owned()),
        Variant::ObjectPath(path) => Some(path.as_str().to_owned()),
        _ => None,
    }
}

fn metadata_string_list(metadata: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    let value = metadata.get(key)?;
    match &**value {
        Variant::Str(text) => Some(text.as_str().to_owned()),
        Variant::Array(items) => {
            let joined = items
                .iter()
                .filter_map(|item| match item {
                    Variant::Str(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(", ");
            (!joined.is_empty()).then_some(joined)
        }
        _ => None,
    }
}

fn metadata_i64(metadata: &HashMap<String, OwnedVariant>, key: &str) -> Option<i64> {
    let value = metadata.get(key)?;
    match &**value {
        Variant::I64(v) => Some(*v),
        Variant::U64(v) => i64::try_from(*v).ok(),
        Variant::I32(v) => Some(*v as i64),
        Variant::U32(v) => Some(*v as i64),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proto_conversion_uses_seconds_and_percentages() {
        let state = PlayerState {
            bus_name: "org.mpris.MediaPlayer2.spotify".into(),
            identity: "Spotify".into(),
            title: Some("Song".into()),
            artist: Some("Band".into()),
            album: Some("Record".into()),
            album_art_url: Some("https://example.org/a.jpg".into()),
            is_playing: true,
            position_seconds: 42,
            length_seconds: 210,
            volume_percent: 80,
            can_play: true,
            can_pause: true,
            can_go_next: true,
            can_go_previous: true,
            can_seek: true,
            loop_status: "None".into(),
            shuffle: false,
        };

        let proto = state.to_proto();
        // Peers name players by `Identity`, not by bus name.
        assert_eq!(proto.player.as_deref(), Some("Spotify"));
        // The wire carries milliseconds, not seconds.
        assert_eq!(proto.pos, Some(42_000));
        assert_eq!(proto.length, Some(210_000));
        assert_eq!(proto.volume, Some(80));
        assert_eq!(proto.now_playing.as_deref(), Some("Band - Song"));
        assert_eq!(proto.is_playing, Some(true));
        assert_eq!(proto.loop_status.as_deref(), Some("None"));
        assert_eq!(proto.shuffle, Some(false));

        // And back again without losing the units.
        let round_tripped = PlayerState::from_proto(&proto);
        assert_eq!(round_tripped.position_seconds, 42);
        assert_eq!(round_tripped.length_seconds, 210);
        assert_eq!(round_tripped.loop_status, "None");
    }

    #[test]
    fn now_playing_degrades_without_an_artist() {
        let state = PlayerState { title: Some("Song".into()), ..PlayerState::default() };
        assert_eq!(state.to_proto().now_playing.as_deref(), Some("Song"));

        let state = PlayerState::default();
        assert_eq!(state.to_proto().now_playing.as_deref(), Some(""));
    }

    #[test]
    fn unknown_loop_statuses_are_clamped_for_the_wire() {
        assert_eq!(normalised_loop_status(Some("Track")), "Track");
        assert_eq!(normalised_loop_status(Some("Playlist")), "Playlist");
        assert_eq!(normalised_loop_status(Some("None")), "None");
        // Players have been seen reporting values outside the enumeration;
        // forwarding them would make the peer's player reject the request.
        assert_eq!(normalised_loop_status(Some("On")), "None");
        assert_eq!(normalised_loop_status(Some("")), "None");
        assert_eq!(normalised_loop_status(None), "None");
    }

    #[test]
    fn playback_advance_is_not_a_seek() {
        let playing =
            PlayerState { position_seconds: 10, is_playing: true, ..PlayerState::default() };

        // A phone that reports every second is not seeking.
        let advanced = PlayerState { position_seconds: 11, ..playing.clone() };
        assert_eq!(playing.delta(&advanced, Duration::from_secs(1)).seeked_to, None);

        // A real jump is, even while playing.
        let jumped = PlayerState { position_seconds: 90, ..playing.clone() };
        assert_eq!(playing.delta(&jumped, Duration::from_secs(1)).seeked_to, Some(90_000_000));

        // Nothing is expected to advance while paused.
        let paused = PlayerState { is_playing: false, ..playing.clone() };
        let moved = PlayerState { position_seconds: 11, ..paused.clone() };
        assert_eq!(paused.delta(&moved, Duration::from_secs(60)).seeked_to, Some(11_000_000));

        // A new track starts wherever the phone says; that is not a seek.
        let next_track = PlayerState { title: Some("Next".into()), ..playing.clone() };
        assert_eq!(playing.delta(&next_track, Duration::from_secs(1)).seeked_to, None);
    }

    #[test]
    fn wire_names_prefer_the_identity() {
        let local = PlayerState {
            bus_name: "org.mpris.MediaPlayer2.spotify".into(),
            identity: "Spotify".into(),
            ..PlayerState::default()
        };
        assert_eq!(local.wire_name(), "Spotify");

        // A remote player carries only the peer's spelling.
        let remote = PlayerState { bus_name: "Spotify".into(), ..PlayerState::default() };
        assert_eq!(remote.wire_name(), "Spotify");
        assert_eq!(remote.to_proto().player.as_deref(), Some("Spotify"));
    }

    #[test]
    fn remote_player_names_are_valid_bus_names() {
        let device = "9d5b2f1338c94a95ac5eefc0ad2b9d91";
        let name = remote_player_bus_name(device, "Plex");
        assert!(name.starts_with("org.mpris.MediaPlayer2.braid_9d5b2f1338c9_Plex_"));
        assert!(zbus::names::WellKnownName::try_from(name.as_str()).is_ok());

        // Both are legal elements once sanitised, and must stay distinct.
        let bang = remote_player_bus_name(device, "VLC!");
        let question = remote_player_bus_name(device, "VLC?");
        assert_ne!(bang, question);
        assert!(zbus::names::WellKnownName::try_from(bang.as_str()).is_ok());
        assert!(zbus::names::WellKnownName::try_from(question.as_str()).is_ok());

        // A D-Bus element may not start with a digit, and a localised name can
        // sanitise down to underscores only.
        for player in ["808 Player", "Музыка", ""] {
            let name = remote_player_bus_name(device, player);
            assert!(zbus::names::WellKnownName::try_from(name.as_str()).is_ok(), "{name}");
        }
    }

    #[test]
    fn braid_does_not_watch_its_own_published_players() {
        assert!(is_local_player_name("org.mpris.MediaPlayer2.spotify"));
        assert!(!is_local_player_name("org.mpris.MediaPlayer2.braid_9d5b2f1338c9_Plex"));
        assert!(!is_local_player_name("org.freedesktop.Notifications"));
    }

    #[test]
    fn seeks_convert_between_microseconds_and_wire_milliseconds() {
        assert_eq!(millis_from_micros(42_500_000), 42_500);
        assert_eq!(millis_from_micros(999), 0);
    }

    #[test]
    fn track_ids_are_object_paths_that_follow_the_track() {
        let one = PlayerState {
            title: Some("Song".into()),
            artist: Some("Band".into()),
            ..PlayerState::default()
        };
        let same = PlayerState { ..one.clone() };
        let other = PlayerState { title: Some("Other".into()), ..one.clone() };

        assert!(track_id(&one).as_str().starts_with("/dev/braid/track/"));
        assert_eq!(track_id(&one), track_id(&same));
        assert_ne!(track_id(&one), track_id(&other));
        // An empty track still yields a usable path, not an invalid one.
        let empty = track_id(&PlayerState::default());
        assert!(empty.as_str().starts_with("/dev/braid/track/"));
        assert!(!empty.as_str().ends_with('/'));
    }

    #[test]
    fn metadata_helpers_unwrap_the_common_shapes() {
        let mut metadata = HashMap::new();
        metadata.insert(
            "xesam:title".to_string(),
            OwnedVariant::try_from(Variant::from("Song")).unwrap(),
        );
        metadata.insert(
            "xesam:artist".to_string(),
            OwnedVariant::try_from(Variant::from(vec!["Band", "Other"])).unwrap(),
        );
        metadata.insert(
            "mpris:length".to_string(),
            OwnedVariant::try_from(Variant::from(210_000_000i64)).unwrap(),
        );

        assert_eq!(metadata_string(&metadata, "xesam:title").as_deref(), Some("Song"));
        assert_eq!(metadata_string_list(&metadata, "xesam:artist").as_deref(), Some("Band, Other"));
        assert_eq!(metadata_i64(&metadata, "mpris:length"), Some(210_000_000));
        assert_eq!(metadata_string(&metadata, "missing"), None);
    }
}
