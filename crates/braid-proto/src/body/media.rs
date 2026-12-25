//! MPRIS media control and system volume.

use serde::{Deserialize, Serialize};

/// A playback action the desktop may ask the phone to perform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MprisAction {
    /// Resume.
    Play,
    /// Pause.
    Pause,
    /// Toggle.
    PlayPause,
    /// Stop.
    Stop,
    /// Next track.
    Next,
    /// Previous track.
    Previous,
}

impl MprisAction {
    /// The wire spelling. These are the MPRIS method names verbatim.
    pub const fn as_str(self) -> &'static str {
        match self {
            MprisAction::Play => "Play",
            MprisAction::Pause => "Pause",
            MprisAction::PlayPause => "PlayPause",
            MprisAction::Stop => "Stop",
            MprisAction::Next => "Next",
            MprisAction::Previous => "Previous",
        }
    }

    /// Parse a wire spelling.
    pub fn from_str_opt(value: &str) -> Option<Self> {
        match value {
            "Play" => Some(MprisAction::Play),
            "Pause" => Some(MprisAction::Pause),
            "PlayPause" => Some(MprisAction::PlayPause),
            "Stop" => Some(MprisAction::Stop),
            "Next" => Some(MprisAction::Next),
            "Previous" => Some(MprisAction::Previous),
            _ => None,
        }
    }
}

/// The loop modes MPRIS defines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopStatus {
    /// Loop the current track.
    Track,
    /// Loop the playlist.
    Playlist,
    /// Do not loop.
    None,
}

impl LoopStatus {
    /// The MPRIS spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            LoopStatus::Track => "Track",
            LoopStatus::Playlist => "Playlist",
            LoopStatus::None => "None",
        }
    }

    /// Parse an MPRIS spelling.
    pub fn from_str_opt(value: &str) -> Option<Self> {
        match value {
            "Track" => Some(LoopStatus::Track),
            "Playlist" => Some(LoopStatus::Playlist),
            "None" => Some(LoopStatus::None),
            _ => None,
        }
    }
}

/// `kdeconnect.mpris` — a player list or a player state update.
///
/// Phone-to-desktop updates and desktop-to-phone responses share this type.
/// Everything is optional because the three shapes (player list, full state,
/// partial update) are distinguished by which members are present.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MprisState {
    /// Players the sender knows about. A plain `playerList` update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player_list: Option<Vec<String>>,
    /// The player this update concerns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player: Option<String>,

    /// Track title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Track artist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// Track album.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    /// Free-form "Artist - Title" line some peers send instead of the parts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now_playing: Option<String>,
    /// Artwork URL. May be a `file://` URI for artwork the sender is fetching
    /// from us, or an `http(s)://` URL pointing at artwork we should fetch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_art_url: Option<String>,
    /// Whether the sender can hand album art over as a payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub support_album_art_payload: Option<bool>,
    /// Set when this update is answering an album-art request and the packet's
    /// payload carries the image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transferring_album_art: Option<bool>,

    /// `true` when playing, `false` when paused or stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_playing: Option<bool>,
    /// Playback position in **milliseconds**. MPRIS reports microseconds, which
    /// peers divide by 1000; it is *not* seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pos: Option<i64>,
    /// Track length in **milliseconds**.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<i64>,
    /// Volume as a percentage, 0-100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<i64>,
    /// `Track`, `Playlist` or `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_status: Option<String>,
    /// Whether shuffle is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shuffle: Option<bool>,

    /// Playback capability flags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_play: Option<bool>,
    /// Pause capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_pause: Option<bool>,
    /// Next-track capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_go_next: Option<bool>,
    /// Previous-track capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_go_previous: Option<bool>,
    /// Seek capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_seek: Option<bool>,
}

impl MprisState {
    /// A list of the sender's player identities.
    pub fn player_list(players: Vec<String>) -> Self {
        Self { player_list: Some(players), ..Self::default() }
    }

    /// An empty update for `player`.
    pub fn for_player(player: impl Into<String>) -> Self {
        Self { player: Some(player.into()), ..Self::default() }
    }

    /// The packet that accompanies an album-art payload.
    ///
    /// The reply names the same player and the same artwork URL the request
    /// asked about, so the receiver can tell which track the bytes belong to.
    pub fn album_art_transfer(player: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            player: Some(player.into()),
            album_art_url: Some(url.into()),
            transferring_album_art: Some(true),
            ..Self::default()
        }
    }

    /// Whether this update announces an album-art payload.
    pub fn is_album_art_transfer(&self) -> bool {
        self.transferring_album_art.unwrap_or(false)
    }

    /// Whether this is a player-list announcement.
    pub fn is_player_list(&self) -> bool {
        self.player_list.is_some()
    }

    /// The playback position in whole seconds.
    ///
    /// [`MprisState::pos`] is in milliseconds on the wire; braid's models and
    /// the D-Bus API work in seconds.
    pub fn position_seconds(&self) -> Option<i64> {
        self.pos.map(millis_to_seconds)
    }

    /// The track length in whole seconds.
    pub fn length_seconds(&self) -> Option<i64> {
        self.length.map(millis_to_seconds)
    }

    /// The loop status, when the sender spelled one braid knows.
    pub fn parsed_loop_status(&self) -> Option<LoopStatus> {
        self.loop_status.as_deref().and_then(LoopStatus::from_str_opt)
    }

    /// The track description, preferring the explicit parts.
    pub fn track(&self) -> String {
        match (self.artist.as_ref(), self.title.as_ref()) {
            (Some(artist), Some(title)) => format!("{artist} - {title}"),
            (None, Some(title)) => title.clone(),
            _ => self.now_playing.clone().unwrap_or_default(),
        }
    }
}

/// `kdeconnect.mpris.request` — ask about, or control, a remote player.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MprisRequest {
    /// The player to act on. Absent in a bare player-list request.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub player: String,

    /// Ask the peer to send its current track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_now_playing: Option<bool>,
    /// Ask the peer to send its volume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_volume: Option<bool>,
    /// Ask the peer to list its players.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_player_list: Option<bool>,
    /// Ask the peer to fetch the artwork at `album_art_url` and send it back as
    /// a payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_album_art: Option<bool>,
    /// Set when the peer is answering with artwork in tow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transferring_album_art: Option<bool>,
    /// The artwork the sender wants, when this is an album-art request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_art_url: Option<String>,

    /// A transport action, one of [`MprisAction`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Set the volume, as a percentage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_volume: Option<i64>,
    /// Set the loop status, one of [`LoopStatus`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_loop_status: Option<String>,
    /// Set shuffle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_shuffle: Option<bool>,
    /// Relative seek in **microseconds**. Capitalised on the wire; kept verbatim.
    #[serde(rename = "Seek", default, skip_serializing_if = "Option::is_none")]
    pub seek: Option<i64>,
    /// Absolute position in **milliseconds**. Capitalised on the wire; kept
    /// verbatim.
    #[serde(rename = "SetPosition", default, skip_serializing_if = "Option::is_none")]
    pub set_position: Option<i64>,
}

impl MprisRequest {
    /// A request for the current track and volume of `player`.
    pub fn now_playing(player: impl Into<String>) -> Self {
        Self {
            player: player.into(),
            request_now_playing: Some(true),
            request_volume: Some(true),
            ..Self::default()
        }
    }

    /// A request for the sender's player list.
    pub fn player_list() -> Self {
        Self { request_player_list: Some(true), ..Self::default() }
    }

    /// A transport control action.
    pub fn action(player: impl Into<String>, action: MprisAction) -> Self {
        Self { player: player.into(), action: Some(action.as_str().to_string()), ..Self::default() }
    }

    /// The parsed transport action, if any.
    pub fn parsed_action(&self) -> Option<MprisAction> {
        self.action.as_deref().and_then(MprisAction::from_str_opt)
    }

    /// The parsed loop status, if any.
    pub fn parsed_loop_status(&self) -> Option<LoopStatus> {
        self.set_loop_status.as_deref().and_then(LoopStatus::from_str_opt)
    }

    /// An album-art request for `player`.
    pub fn album_art(player: impl Into<String>, url: impl Into<String>) -> Self {
        Self { player: player.into(), album_art_url: Some(url.into()), ..Self::default() }
    }
}

/// Convert wire milliseconds to whole seconds, rounding towards zero.
pub const fn millis_to_seconds(millis: i64) -> i64 {
    millis / 1000
}

/// Convert seconds to the milliseconds the wire uses.
pub const fn seconds_to_millis(seconds: i64) -> i64 {
    seconds * 1000
}

/// PulseAudio's "normal" volume, which is what KDE Connect peers put in
/// `maxVolume` ([`SystemVolume::max_volume`]).
///
/// The wire carries raw volume, not a percentage. Peers scale requests by the
/// `maxVolume` a sender advertises, so keeping the PulseAudio constant avoids
/// surprising anyone that assumes it.
pub const SYSTEM_VOLUME_MAX: i64 = 65_536;

/// Convert raw wire volume to a 0-100 percentage.
pub fn raw_to_percent(volume: i64, max_volume: i64) -> i64 {
    if max_volume <= 0 {
        return 0;
    }
    let percent = (i128::from(volume) * 100 + i128::from(max_volume) / 2) / i128::from(max_volume);
    percent.clamp(0, 100) as i64
}

/// Convert a 0-100 percentage to raw wire volume.
pub fn percent_to_raw(percent: i64, max_volume: i64) -> i64 {
    let percent = percent.clamp(0, 100);
    let max_volume = max_volume.max(1);
    ((i128::from(percent) * i128::from(max_volume) + 50) / 100) as i64
}

/// `kdeconnect.systemvolume` — a remote audio sink, or an update to one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemVolume {
    /// Sink name, stable across updates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Human readable sink description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Volume in units of [`SystemVolume::max_volume`], not a percentage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<i64>,
    /// The sink's maximum volume, normally [`SYSTEM_VOLUME_MAX`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_volume: Option<i64>,
    /// Whether the sink is muted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub muted: Option<bool>,
    /// Whether this sink is the active default output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

impl SystemVolume {
    /// A full sink description.
    pub fn sink(
        name: impl Into<String>,
        description: impl Into<String>,
        volume: i64,
        max_volume: i64,
        muted: bool,
        enabled: bool,
    ) -> Self {
        let max_volume = max_volume.max(1);
        Self {
            name: Some(name.into()),
            description: Some(description.into()),
            volume: Some(volume.clamp(0, max_volume)),
            max_volume: Some(max_volume),
            muted: Some(muted),
            enabled: Some(enabled),
        }
    }

    /// A change to one sink: everything except the default flag, which only a
    /// new list is allowed to move.
    pub fn update(
        name: impl Into<String>,
        description: impl Into<String>,
        volume: i64,
        max_volume: i64,
        muted: bool,
    ) -> Self {
        let max_volume = max_volume.max(1);
        Self {
            name: Some(name.into()),
            description: Some(description.into()),
            volume: Some(volume.clamp(0, max_volume)),
            max_volume: Some(max_volume),
            muted: Some(muted),
            enabled: None,
        }
    }

    /// A raw volume change for an existing sink.
    pub fn set_volume(name: impl Into<String>, volume: i64) -> Self {
        Self { name: Some(name.into()), volume: Some(volume.max(0)), ..Self::default() }
    }

    /// A mute change for an existing sink.
    pub fn set_muted(name: impl Into<String>, muted: bool) -> Self {
        Self { name: Some(name.into()), muted: Some(muted), ..Self::default() }
    }

    /// A request to make this sink the default output.
    pub fn set_default(name: impl Into<String>) -> Self {
        Self { name: Some(name.into()), enabled: Some(true), ..Self::default() }
    }
}

/// `kdeconnect.systemvolume` carrying a complete `sinkList`.
///
/// Desktop peers send one of these on connect and whenever the set of sinks
/// changes; phone peers only build their sink map from `sinkList`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemVolumeList {
    /// Every sink the sender knows about.
    #[serde(default)]
    pub sink_list: Vec<SystemVolume>,
}

impl SystemVolumeList {
    /// A list from the given sinks.
    pub fn new(sink_list: Vec<SystemVolume>) -> Self {
        Self { sink_list }
    }
}

/// `kdeconnect.systemvolume.request` — ask for the sink list, or change one.
///
/// The fields are optional because presence is what distinguishes the two
/// shapes: `requestSinks` asks for the list, while `name` plus `volume`,
/// `muted` or `enabled` asks to change a sink.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemVolumeRequest {
    /// Ask for every sink.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_sinks: Option<bool>,
    /// The sink to change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New raw volume, in units of the sink's `maxVolume`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<i64>,
    /// New mute state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub muted: Option<bool>,
    /// Make this sink the default. The protocol says it is always `true` when
    /// present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

impl SystemVolumeRequest {
    /// A request for the sender's sink list.
    pub fn request_list() -> Self {
        Self { request_sinks: Some(true), ..Self::default() }
    }

    /// A raw volume change for an existing sink.
    pub fn set_volume(name: impl Into<String>, volume: i64) -> Self {
        Self { name: Some(name.into()), volume: Some(volume.max(0)), ..Self::default() }
    }

    /// A mute change for an existing sink.
    pub fn set_muted(name: impl Into<String>, muted: bool) -> Self {
        Self { name: Some(name.into()), muted: Some(muted), ..Self::default() }
    }

    /// A request to make a sink the default output.
    pub fn set_default(name: impl Into<String>) -> Self {
        Self { name: Some(name.into()), enabled: Some(true), ..Self::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mpris_action_spellings_match_the_wire() {
        assert_eq!(MprisAction::PlayPause.as_str(), "PlayPause");
        assert_eq!(MprisAction::from_str_opt("Next"), Some(MprisAction::Next));
        assert_eq!(MprisAction::from_str_opt("nope"), None);
        assert_eq!(LoopStatus::Playlist.as_str(), "Playlist");
        assert_eq!(LoopStatus::from_str_opt("None"), Some(LoopStatus::None));
    }

    #[test]
    fn mpris_request_keeps_the_capitalised_seek_members() {
        let mut request = MprisRequest::action("player", MprisAction::Next);
        request.set_position = Some(12);
        request.seek = Some(1_000_000);
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["action"], "Next");
        assert_eq!(json["SetPosition"], 12);
        assert_eq!(json["Seek"], 1_000_000);
        assert!(json.get("setPosition").is_none());
    }

    #[test]
    fn mpris_player_list_round_trips() {
        let state = MprisState::player_list(vec!["a".into(), "b".into()]);
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json, serde_json::json!({"playerList": ["a", "b"]}));
        assert!(state.is_player_list());

        let back: MprisState = serde_json::from_value(json).unwrap();
        assert_eq!(back.player_list.as_deref(), Some(&["a".to_string(), "b".to_string()][..]));
    }

    #[test]
    fn mpris_state_prefers_explicit_track_parts() {
        let mut state = MprisState::for_player("p");
        state.now_playing = Some("ignored".into());
        assert_eq!(state.track(), "ignored");

        state.title = Some("Song".into());
        assert_eq!(state.track(), "Song");

        state.artist = Some("Band".into());
        assert_eq!(state.track(), "Band - Song");
    }

    #[test]
    fn mpris_positions_are_milliseconds_on_the_wire() {
        // MPRIS reports microseconds; peers scale by 1000, so `pos` is
        // milliseconds.
        let state: MprisState = serde_json::from_value(serde_json::json!({
            "player": "Plex",
            "pos": 42_500,
            "length": 210_000,
        }))
        .unwrap();
        assert_eq!(state.position_seconds(), Some(42));
        assert_eq!(state.length_seconds(), Some(210));
        assert_eq!(millis_to_seconds(999), 0);
        assert_eq!(seconds_to_millis(210), 210_000);

        let request: MprisRequest =
            serde_json::from_value(serde_json::json!({"player": "Plex", "SetPosition": 42_000}))
                .unwrap();
        assert_eq!(request.set_position, Some(42_000));
    }

    #[test]
    fn mpris_state_carries_loop_and_shuffle() {
        let state: MprisState = serde_json::from_value(serde_json::json!({
            "player": "Plex",
            "loopStatus": "Track",
            "shuffle": true,
        }))
        .unwrap();
        assert_eq!(state.parsed_loop_status(), Some(LoopStatus::Track));
        assert_eq!(state.shuffle, Some(true));

        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json["loopStatus"], "Track");
        assert_eq!(json["shuffle"], true);
    }

    #[test]
    fn mpris_album_art_transfers_name_the_track() {
        let transfer = MprisState::album_art_transfer("Plex", "kdeconnect://art/abc");
        let json = serde_json::to_value(&transfer).unwrap();
        assert_eq!(json["player"], "Plex");
        assert_eq!(json["albumArtUrl"], "kdeconnect://art/abc");
        assert_eq!(json["transferringAlbumArt"], true);
        assert!(json.get("supportAlbumArtPayload").is_none());
        assert!(json.get("canPlay").is_none());
        assert!(transfer.is_album_art_transfer());

        // An ordinary update is not a transfer, and a player list is neither.
        assert!(!MprisState::for_player("Plex").is_album_art_transfer());
        assert!(!MprisState::player_list(vec!["Plex".into()]).is_album_art_transfer());
    }

    #[test]
    fn a_bare_player_list_request_has_no_player_member() {
        let json = serde_json::to_value(MprisRequest::player_list()).unwrap();
        assert_eq!(json, serde_json::json!({"requestPlayerList": true}));

        let album_art = MprisRequest::album_art("Plex", "file:///tmp/art.jpg");
        let json = serde_json::to_value(&album_art).unwrap();
        assert_eq!(json["player"], "Plex");
        assert_eq!(json["albumArtUrl"], "file:///tmp/art.jpg");
    }

    #[test]
    fn system_volume_uses_raw_units_and_max_volume() {
        let sink = SystemVolume::sink(
            "s",
            "Speakers",
            SYSTEM_VOLUME_MAX / 2,
            SYSTEM_VOLUME_MAX,
            false,
            true,
        );
        assert_eq!(
            serde_json::to_value(&sink).unwrap(),
            serde_json::json!({
                "name": "s",
                "description": "Speakers",
                "volume": SYSTEM_VOLUME_MAX / 2,
                "maxVolume": SYSTEM_VOLUME_MAX,
                "muted": false,
                "enabled": true,
            })
        );

        // Clamped to the advertised maximum, not to 100.
        let loud = SystemVolume::sink("s", "Speakers", 100_000, SYSTEM_VOLUME_MAX, false, true);
        assert_eq!(loud.volume, Some(SYSTEM_VOLUME_MAX));

        assert_eq!(
            serde_json::to_value(SystemVolumeList::new(vec![sink])).unwrap(),
            serde_json::json!({"sinkList": [{
                "name": "s",
                "description": "Speakers",
                "volume": SYSTEM_VOLUME_MAX / 2,
                "maxVolume": SYSTEM_VOLUME_MAX,
                "muted": false,
                "enabled": true,
            }]})
        );
    }

    #[test]
    fn system_volume_requests_distinguish_list_from_control() {
        assert_eq!(
            serde_json::to_value(SystemVolumeRequest::request_list()).unwrap(),
            serde_json::json!({"requestSinks": true})
        );
        assert_eq!(
            serde_json::to_value(SystemVolumeRequest::set_volume("s", 32768)).unwrap(),
            serde_json::json!({"name": "s", "volume": 32768})
        );

        let control: SystemVolumeRequest =
            serde_json::from_value(serde_json::json!({"name": "s", "muted": true})).unwrap();
        assert_eq!(control.name.as_deref(), Some("s"));
        assert_eq!(control.muted, Some(true));
        assert_eq!(control.request_sinks, None);

        let list: SystemVolumeRequest =
            serde_json::from_value(serde_json::json!({"requestSinks": true})).unwrap();
        assert_eq!(list.request_sinks, Some(true));
        assert_eq!(list.name, None);
    }

    #[test]
    fn system_volume_percent_conversion_rounds() {
        assert_eq!(raw_to_percent(SYSTEM_VOLUME_MAX, SYSTEM_VOLUME_MAX), 100);
        assert_eq!(raw_to_percent(SYSTEM_VOLUME_MAX / 2, SYSTEM_VOLUME_MAX), 50);
        assert_eq!(raw_to_percent(0, SYSTEM_VOLUME_MAX), 0);
        assert_eq!(raw_to_percent(99_999, 0), 0);
        assert_eq!(percent_to_raw(50, SYSTEM_VOLUME_MAX), SYSTEM_VOLUME_MAX / 2);
        assert_eq!(percent_to_raw(100, SYSTEM_VOLUME_MAX), SYSTEM_VOLUME_MAX);
        assert_eq!(percent_to_raw(150, SYSTEM_VOLUME_MAX), SYSTEM_VOLUME_MAX);
    }
}
