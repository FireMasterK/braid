//! `kdeconnect.mpris` — media control in both directions.
//!
//! * The desktop publishes each remote player on the session bus under a
//!   per-device name, so GNOME's media widget and playerctl work with a phone's
//!   music without knowing about braid. Control requests from those clients come
//!   back through the callback installed when the player is published, and are
//!   forwarded to the phone as `kdeconnect.mpris.request`.
//! * The phone drives the desktop's own players. Requests are applied to the
//!   local MPRIS player, and `braid-desktop`'s watcher reports every local
//!   change back through [`MprisPlugin::publish`], so the phone's remote control
//!   follows what happens on the desktop instead of sitting on a stale track.
//! * Album art follows the same split. A player's `mpris:artUrl` only names a
//!   file the owning side can open, so the other side asks for the bytes with a
//!   `kdeconnect.mpris.request` naming the artwork URL, receives them as a
//!   payload on a `transferringAlbumArt` packet, caches them, and repoints its
//!   own `mpris:artUrl` at the copy. Peers say whether they can do this with
//!   `supportAlbumArtPayload` in their player list.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use braid_desktop::{PlayerState, RemotePlayer};
use braid_proto::{MprisRequest, MprisState, Packet};
use tokio::sync::Mutex;

use crate::manager::ManagerEvent;
use crate::plugin::{Plugin, PluginContext, PluginMetadata};
use crate::plugins::mpris_art::{self, ART_MAX_AGE, ART_TIMEOUT, MAX_ART_SIZE};
use crate::transfer::{FALLBACK_PAYLOAD_PORT, PayloadRequest, PayloadServer, receive_bytes};

static METADATA: PluginMetadata = PluginMetadata {
    id: "mpris",
    name: "Media control",
    description: "Control the phone's media player and publish it to the desktop.",
    incoming: &["kdeconnect.mpris", "kdeconnect.mpris.request"],
    outgoing: &["kdeconnect.mpris", "kdeconnect.mpris.request"],
    default_enabled: true,
};

/// MPRIS bridging.
#[derive(Debug, Default)]
pub struct MprisPlugin {
    /// Players published for `(device id, player name)`.
    players: Mutex<HashMap<(String, String), Arc<RemotePlayer>>>,
    /// Whether each peer takes album art over a payload, from its player list.
    ///
    /// Peers announce this in the `playerList` packet and nowhere else, so a
    /// peer that never sends one is assumed not to move artwork.
    art_payloads: Mutex<HashMap<String, bool>>,
    /// The artwork each phone player is showing, and whether braid has asked
    /// the phone for its bytes.
    art: Mutex<HashMap<(String, String), RemoteArt>>,
    /// Artwork transfers in progress, so a repeated request does not open a
    /// second payload socket for the same image.
    serving: Arc<Mutex<HashSet<(String, String)>>>,
}

/// What braid knows about one phone player's artwork.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteArt {
    /// The URL the phone reported, in its own spelling.
    url: String,
    /// Whether braid has already asked the phone for the bytes.
    requested: bool,
}

impl MprisPlugin {
    /// A plugin with no published players.
    pub fn new() -> Self {
        Self::default()
    }

    /// Send a control or query request to the phone.
    pub async fn request(&self, ctx: &PluginContext, request: MprisRequest) -> Result<()> {
        ctx.send("kdeconnect.mpris.request", &request).await
    }

    /// The phone's own player names, as the peer spells them.
    ///
    /// These are the names [`MprisPlugin::request`] and the D-Bus `Control`
    /// method take; the `org.mpris.MediaPlayer2.braid_*` names braid publishes
    /// are only for local MPRIS clients.
    pub async fn players(&self, device_id: &str) -> Vec<String> {
        let mut players: Vec<String> = self
            .players
            .lock()
            .await
            .keys()
            .filter(|(device, _)| device == device_id)
            .map(|(_, player)| player.clone())
            .collect();
        players.sort();
        players
    }

    /// Translate a published bus name back to the phone's player name.
    ///
    /// Clients that read the `Players` property and then call `Control` should
    /// not have to know which namespace braid used, so both spellings work.
    pub async fn resolve_player(&self, device_id: &str, player: &str) -> String {
        let players = self.players.lock().await;
        players
            .iter()
            .find(|((device, _), published)| device == device_id && published.bus_name() == player)
            .map(|((_, name), _)| name.clone())
            .unwrap_or_else(|| player.to_string())
    }

    /// Push a local player change to every connected peer.
    ///
    /// This is the direction that makes braid controllable: the daemon's MPRIS
    /// watcher feeds local changes here, and each phone gets the same
    /// `kdeconnect.mpris` update it would have asked for.
    pub async fn publish(&self, contexts: &[PluginContext], state: &MprisState) {
        if state.player.is_none() && state.player_list.is_none() {
            return;
        }
        for ctx in contexts {
            if !ctx.device.is_connected().await || !ctx.peer_supports("kdeconnect.mpris").await {
                continue;
            }
            if let Err(error) = ctx.send("kdeconnect.mpris", state).await {
                tracing::debug!(%error, "sending an MPRIS update failed");
            }
        }
    }

    /// Tell every connected peer which local players exist now.
    pub async fn publish_players(&self, contexts: &[PluginContext], players: Vec<String>) {
        let state = local_player_list(players);
        for ctx in contexts {
            if !ctx.device.is_connected().await || !ctx.peer_supports("kdeconnect.mpris").await {
                continue;
            }
            if let Err(error) = ctx.send("kdeconnect.mpris", &state).await {
                tracing::debug!(%error, "announcing local players failed");
            }
        }
    }

    /// Announce the desktop's players to one peer.
    async fn announce_players(&self, ctx: &PluginContext) -> Result<()> {
        let Some(mpris) = ctx.services.mpris.as_ref() else {
            return Ok(());
        };
        let players = mpris.list_players().await.unwrap_or_default();
        ctx.send("kdeconnect.mpris", &local_player_list(players)).await
    }

    async fn publish_player(
        &self,
        ctx: &PluginContext,
        player: &str,
        state: PlayerState,
    ) -> Result<Arc<RemotePlayer>> {
        if ctx.services.mpris.is_none() {
            anyhow::bail!("MPRIS is unavailable on this desktop");
        }
        let device_id = ctx.device_id().await;
        let key = (device_id.clone(), player.to_string());
        if let Some(existing) = self.players.lock().await.get(&key).cloned() {
            existing.update(state).await?;
            return Ok(existing);
        }

        let handle = tokio::runtime::Handle::current();
        let weak = Arc::downgrade(&ctx.device);
        let identity = format!("{player} ({})", ctx.device_name().await);
        let published = Arc::new(
            RemotePlayer::publish(&device_id, player, identity, state, move |request| {
                let Some(device) = weak.upgrade() else { return };
                let handle = handle.clone();
                handle.spawn(async move {
                    let Ok(packet) =
                        Packet::from_serializable("kdeconnect.mpris.request", &request)
                    else {
                        return;
                    };
                    device.try_send(packet).await;
                });
            })
            .await?,
        );
        self.players.lock().await.insert(key, published.clone());
        Ok(published)
    }

    /// Drop the published players a device no longer has.
    async fn retain_players(&self, device_id: &str, keep: &[String]) {
        let removed: Vec<Arc<RemotePlayer>> = {
            let mut players = self.players.lock().await;
            let stale: Vec<(String, String)> = players
                .keys()
                .filter(|(device, player)| {
                    device == device_id && !keep.iter().any(|kept| kept == player)
                })
                .cloned()
                .collect();
            stale.into_iter().filter_map(|key| players.remove(&key)).collect()
        };
        for player in removed {
            tracing::debug!(device = %device_id, player = %player.identity(), "a phone player went away");
            if let Err(error) = player.close().await {
                tracing::debug!(%error, "closing a published player failed");
            }
        }
        // Artwork for a player that no longer exists is stale too.
        self.art.lock().await.retain(|(device, player), _| {
            device != device_id || keep.iter().any(|kept| kept == player)
        });
    }

    async fn remove_device(&self, device_id: &str) {
        self.retain_players(device_id, &[]).await;
        self.art_payloads.lock().await.remove(device_id);
    }

    async fn handle_request(&self, ctx: &PluginContext, request: MprisRequest) -> Result<()> {
        let Some(mpris) = ctx.services.mpris.as_ref() else {
            // Nothing local to control. Answer anyway, with an empty list:
            // peers send the list when a request names a player they cannot
            // resolve, and staying silent leaves them waiting for a reply.
            ctx.send("kdeconnect.mpris", &local_player_list(Vec::new())).await?;
            return Ok(());
        };

        // Peers name players by MPRIS `Identity`; D-Bus wants the bus name.
        // Both spellings resolve, and a player we do not have is answered with
        // the list instead of being silently dropped.
        let resolved = if request.request_player_list.unwrap_or(false) {
            None
        } else {
            mpris.bus_name_for(&request.player).await
        };
        let Some(bus_name) = resolved else {
            let local = mpris.list_players().await.unwrap_or_default();
            ctx.send("kdeconnect.mpris", &local_player_list(local)).await?;
            return Ok(());
        };

        let player = bus_name.as_str();

        if let Some(action) = request.parsed_action() {
            mpris.control(player, action).await?;
        }
        if let Some(volume) = request.set_volume {
            mpris.set_volume(player, volume).await?;
        }
        if let Some(status) = request.parsed_loop_status() {
            mpris.set_loop_status(player, status).await?;
        }
        if let Some(shuffle) = request.set_shuffle {
            mpris.set_shuffle(player, shuffle).await?;
        }
        if let Some(offset) = request.seek {
            mpris.seek(player, offset).await?;
        }
        if let Some(position_ms) = request.set_position {
            // `SetPosition` is milliseconds on the wire; the service takes
            // whole seconds, so round to the nearest one instead of dropping
            // up to a second of the seek.
            mpris.set_position(player, (position_ms + 500).div_euclid(1_000)).await?;
        }

        // Album art is asked for by URL: the reply is a separate packet with a
        // payload attached, not part of the state query below. A packet may
        // carry both, so serve the art and still answer the query.
        if let Some(url) = request.album_art_url.as_deref().filter(|url| !url.is_empty()) {
            self.send_album_art(ctx, &request.player, player, url).await?;
        } else if request.request_album_art.unwrap_or(false) {
            tracing::debug!(player, "ignoring an album-art request with no URL");
        }

        if request.request_now_playing.unwrap_or(false) || request.request_volume.unwrap_or(false) {
            let state = mpris
                .player_state(player)
                .await
                .with_context(|| format!("reading player {player}"))?;
            ctx.send("kdeconnect.mpris", &state.to_proto()).await?;
        }
        Ok(())
    }

    /// Answer an album-art request with a payload carrying the image.
    ///
    /// The request names the artwork by URL, so it has to match what the player
    /// is showing right now; anything else is a stale request from a track that
    /// already ended and must not be serveable. `peer_player` is the peer's
    /// spelling of the player and goes back out on the wire; `bus_name` is what
    /// the local MPRIS service knows it by.
    async fn send_album_art(
        &self,
        ctx: &PluginContext,
        peer_player: &str,
        bus_name: &str,
        url: &str,
    ) -> Result<()> {
        let Some(mpris) = ctx.services.mpris.as_ref() else {
            return Ok(());
        };
        let state = mpris
            .player_state(bus_name)
            .await
            .with_context(|| format!("reading player {bus_name}"))?;
        let Some(current) = state.album_art_url.as_deref().filter(|url| !url.is_empty()) else {
            tracing::debug!(player = bus_name, "an album-art request for a track without artwork");
            return Ok(());
        };
        if !mpris_art::same_artwork(current, url) {
            tracing::debug!(
                player = bus_name,
                requested = url,
                current,
                "ignoring an album-art request for a track that is not playing"
            );
            return Ok(());
        }
        let bytes = match mpris_art::read_local_art(current).await {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::debug!(
                    player = bus_name,
                    url = current,
                    %error,
                    "not sending album art"
                );
                return Ok(());
            }
        };

        let device_id = ctx.device_id().await;
        let key = (device_id, url.to_string());
        {
            // A burst of retries from a peer must not open one socket each.
            let mut serving = self.serving.lock().await;
            if !serving.insert(key.clone()) {
                tracing::debug!(url, "an album-art transfer is already running");
                return Ok(());
            }
        }

        let Some(certificate) = ctx.services.certificate() else {
            self.serving.lock().await.remove(&key);
            tracing::debug!("no certificate for payload transfers; not sending album art");
            return Ok(());
        };
        let Ok(server) = PayloadServer::bind(certificate).await else {
            self.serving.lock().await.remove(&key);
            tracing::debug!("no payload port is free; not sending album art");
            return Ok(());
        };

        let size = bytes.len() as u64;
        let mut packet = match Packet::from_serializable(
            "kdeconnect.mpris",
            &MprisState::album_art_transfer(peer_player, url),
        ) {
            Ok(packet) => packet,
            Err(error) => {
                self.serving.lock().await.remove(&key);
                return Err(error.into());
            }
        };
        packet.set_payload(size, server.port());
        // The announcement goes first: the peer dials the port as soon as it
        // has read the packet.
        if let Err(error) = ctx.send_packet(packet).await {
            self.serving.lock().await.remove(&key);
            return Err(error);
        }

        let serving = self.serving.clone();
        let url = url.to_string();
        tokio::spawn(async move {
            if let Err(error) = server.send_bytes(bytes, ART_TIMEOUT, None).await {
                tracing::debug!(%error, size, %url, "sending album art failed");
            }
            serving.lock().await.remove(&key);
        });
        Ok(())
    }

    /// Download the artwork a phone announced, or reuse the cached copy.
    async fn receive_album_art(
        &self,
        ctx: &PluginContext,
        packet: &Packet,
        state: &MprisState,
    ) -> Result<()> {
        let device_id = ctx.device_id().await;
        let (Some(player), Some(url)) = (
            state.player.clone().filter(|player| !player.is_empty()),
            state.album_art_url.clone().filter(|url| !url.is_empty()),
        ) else {
            tracing::debug!("ignoring an album-art payload with no player or URL");
            return Ok(());
        };
        let key = (device_id.clone(), player.clone());

        // Only fetch artwork braid asked for. An unsolicited payload cannot be
        // attributed to a track, and writing it would let a peer park bytes in
        // the cache at will.
        let expected = {
            let art = self.art.lock().await;
            art.get(&key).is_some_and(|art| mpris_art::same_artwork(&art.url, &url))
        };
        if !expected {
            tracing::debug!(player, url, "ignoring artwork for a track that was not announced");
            return Ok(());
        }

        let Some(size) = packet.payload_size() else {
            tracing::debug!(player, "an album-art packet carried no payload size");
            return Ok(());
        };
        if size == 0 || size > MAX_ART_SIZE {
            tracing::debug!(player, size, "ignoring an implausible album-art size");
            return Ok(());
        }
        let port = packet.payload_port().unwrap_or(FALLBACK_PAYLOAD_PORT);

        let address = match ctx.peer_address().await {
            Ok(address) => address,
            Err(error) => {
                tracing::debug!(%error, "album art has no peer address");
                return Ok(());
            }
        };
        let Some(certificate) = ctx.services.certificate() else {
            tracing::debug!("no certificate for payload transfers; skipping album art");
            return Ok(());
        };
        let request = PayloadRequest {
            peer: address,
            port,
            certificate: certificate.as_ref(),
            size: Some(size),
            timeout: ART_TIMEOUT,
        };
        let bytes = match receive_bytes(request).await {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::debug!(
                    error = %format!("{error:#}"),
                    player,
                    "downloading album art failed"
                );
                return Ok(());
            }
        };
        if !mpris_art::is_image(&bytes) {
            tracing::debug!(player, size, "album art was not an image");
            return Ok(());
        }
        let path = match mpris_art::store_art(&ctx.config.config_dir, &url, &bytes).await {
            Ok(path) => path,
            Err(error) => {
                tracing::debug!(%error, "writing album art failed");
                return Ok(());
            }
        };
        mpris_art::prune_cache(&mpris_art::cache_dir(&ctx.config.config_dir), ART_MAX_AGE).await;

        // The track may have moved on while the bytes were in flight; pointing
        // the player at them then would show the wrong cover.
        let still_current = {
            let art = self.art.lock().await;
            art.get(&key).is_some_and(|art| mpris_art::same_artwork(&art.url, &url))
        };
        if !still_current {
            tracing::debug!(player, "album art arrived for a track that has ended");
            return Ok(());
        }

        let Some(published) = self.players.lock().await.get(&key).cloned() else {
            return Ok(());
        };
        let mut next = published.state();
        next.album_art_url = mpris_art::file_url(&path);
        if let Err(error) = published.update(next).await {
            tracing::debug!(%error, player, "publishing album art failed");
            return Ok(());
        }
        ctx.emit(ManagerEvent::MprisChanged { device_id }).await;
        Ok(())
    }

    /// The `mpris:artUrl` local clients should see for `player`.
    ///
    /// A cached copy wins, because it is the only spelling a local client can
    /// be sure to load. `http(s)` URLs are passed through untouched: they are
    /// reachable from here and the phone fetches them itself. Anything else
    /// only exists on the peer, so braid asks for the bytes and publishes
    /// nothing until they arrive.
    async fn resolve_art(
        &self,
        ctx: &PluginContext,
        device_id: &str,
        player: &str,
        incoming: Option<String>,
        track_changed: bool,
        published: Option<String>,
    ) -> Option<String> {
        let key = (device_id.to_string(), player.to_string());
        let Some(url) = incoming.filter(|url| !url.is_empty()) else {
            if track_changed {
                // The phone omits the member for a track without artwork; the
                // previous cover must not linger.
                self.art.lock().await.remove(&key);
                return None;
            }
            return published;
        };

        let cached = mpris_art::cache_path(&ctx.config.config_dir, &url);
        if tokio::fs::metadata(&cached).await.is_ok_and(|metadata| metadata.len() > 0) {
            let mut art = self.art.lock().await;
            art.insert(key, RemoteArt { url, requested: true });
            return mpris_art::file_url(&cached);
        }

        if mpris_art::is_remote_url(&url) {
            let mut art = self.art.lock().await;
            art.insert(key, RemoteArt { url: url.clone(), requested: false });
            return Some(url);
        }

        let supported = self.art_payloads.lock().await.get(device_id).copied().unwrap_or(false);
        let should_request = {
            let mut art = self.art.lock().await;
            let entry = art
                .entry(key.clone())
                .or_insert_with(|| RemoteArt { url: url.clone(), requested: false });
            // A different URL is a different image, so it may be asked for even
            // if the previous one already was.
            if !mpris_art::same_artwork(&entry.url, &url) {
                *entry = RemoteArt { url: url.clone(), requested: false };
            }
            if supported && !entry.requested {
                entry.requested = true;
                true
            } else {
                false
            }
        };

        if should_request {
            let request = MprisRequest::album_art(player, url.clone());
            if let Err(error) = ctx.send("kdeconnect.mpris.request", &request).await {
                tracing::debug!(%error, player, "requesting album art failed");
                if let Some(entry) = self.art.lock().await.get_mut(&key) {
                    entry.requested = false;
                }
            }
        }
        None
    }

    async fn handle_state(&self, ctx: &PluginContext, state: MprisState) -> Result<()> {
        let device_id = ctx.device_id().await;

        if let Some(players) = state.player_list.clone() {
            self.art_payloads
                .lock()
                .await
                .insert(device_id.clone(), state.support_album_art_payload.unwrap_or(false));
            // A player the phone dropped must stop existing here too, or local
            // MPRIS clients keep showing a remote that is gone.
            self.retain_players(&device_id, &players).await;

            for player in &players {
                let key = (device_id.clone(), player.clone());
                if !self.players.lock().await.contains_key(&key) {
                    let initial = PlayerState {
                        bus_name: player.clone(),
                        // Until the phone's update lands, assume the player
                        // responds; otherwise clients hide it as unplayable.
                        can_play: true,
                        can_pause: true,
                        ..PlayerState::default()
                    };
                    if let Err(error) = self.publish_player(ctx, player, initial).await {
                        tracing::debug!(%error, player, "publishing a remote player failed");
                    }
                }
                let request = MprisRequest::now_playing(player.clone());
                let _ = ctx.send("kdeconnect.mpris.request", &request).await;
            }
            tracing::debug!(count = players.len(), "phone announced its players");
            ctx.emit(ManagerEvent::MprisChanged { device_id }).await;
            return Ok(());
        }

        let Some(player) = state.player.clone() else {
            return Ok(());
        };

        let key = (device_id.clone(), player.clone());
        let existing = self.players.lock().await.get(&key).cloned();
        let mut merged =
            existing.as_ref().map(|player| player.state()).unwrap_or_else(|| PlayerState {
                bus_name: player.clone(),
                can_play: true,
                can_pause: true,
                ..PlayerState::default()
            });
        let track_changed = track_changed(&merged, &state);
        merge_state(&mut merged, &state);
        merged.album_art_url = self
            .resolve_art(
                ctx,
                &device_id,
                &player,
                state.album_art_url.clone(),
                track_changed,
                merged.album_art_url.clone(),
            )
            .await;

        match self.publish_player(ctx, &player, merged).await {
            Ok(_) => {}
            Err(error) => {
                tracing::debug!(%error, "publishing a remote player failed (no session bus?)");
            }
        }
        ctx.emit(ManagerEvent::MprisChanged { device_id }).await;
        Ok(())
    }
}

/// A player list as braid sends it.
///
/// `supportAlbumArtPayload` is declared false rather than omitted: braid has no
/// payload channel for artwork yet, and peers that honour the flag then stop
/// asking for a transfer braid cannot complete.
fn local_player_list(players: Vec<String>) -> MprisState {
    MprisState {
        player_list: Some(players),
        // The phone may ask for a local player's artwork: braid serves the
        // `mpris:artUrl` file as a payload.
        support_album_art_payload: Some(true),
        ..MprisState::default()
    }
}

/// Whether an update moved to a different track.
///
/// Artwork is only sent with the track it belongs to, and the phone omits it
/// entirely for a track without any, so a track change with no `albumArtUrl`
/// has to drop the previous cover rather than carry it forward.
fn track_changed(previous: &PlayerState, update: &MprisState) -> bool {
    let changed = |next: &Option<String>, current: &Option<String>| match next {
        Some(next) => current.as_deref() != Some(next.as_str()),
        None => false,
    };
    if changed(&update.title, &previous.title)
        || changed(&update.artist, &previous.artist)
        || changed(&update.album, &previous.album)
    {
        return true;
    }
    // Peers that only send the combined "Artist - Title" line identify the
    // track by that string instead.
    update.title.is_none()
        && update.artist.is_none()
        && update
            .now_playing
            .as_deref()
            .filter(|line| !line.is_empty())
            .is_some_and(|line| track_line(previous) != line)
}

/// The combined `Artist - Title` line a peer sends for a track.
fn track_line(state: &PlayerState) -> String {
    match (&state.artist, &state.title) {
        (Some(artist), Some(title)) => format!("{artist} - {title}"),
        (None, Some(title)) => title.clone(),
        _ => String::new(),
    }
}

/// Apply the members a partial update actually carried.
///
/// `albumArtUrl` is deliberately not applied: it needs resolving into a local
/// file first, which is asynchronous and belongs with the rest of the art
/// handling.
fn merge_state(target: &mut PlayerState, update: &MprisState) {
    if let Some(title) = &update.title {
        target.title = Some(title.clone());
    }
    if let Some(artist) = &update.artist {
        target.artist = Some(artist.clone());
    }
    if let Some(album) = &update.album {
        target.album = Some(album.clone());
    }
    if let Some(now_playing) = &update.now_playing
        && update.title.is_none()
        && update.artist.is_none()
        && !now_playing.is_empty()
    {
        // Phones that only send the combined line: split it so MPRIS clients
        // get both parts.
        match now_playing.split_once(" - ") {
            Some((artist, title)) => {
                target.artist = Some(artist.trim().to_string());
                target.title = Some(title.trim().to_string());
            }
            None => target.title = Some(now_playing.clone()),
        }
    }
    if let Some(playing) = update.is_playing {
        target.is_playing = playing;
    }
    if let Some(position) = update.position_seconds() {
        target.position_seconds = position;
    }
    if let Some(length) = update.length_seconds() {
        target.length_seconds = length;
    }
    if let Some(volume) = update.volume {
        target.volume_percent = volume.clamp(0, 100);
    }
    if let Some(status) = update.parsed_loop_status() {
        target.loop_status = status.as_str().to_string();
    }
    if let Some(shuffle) = update.shuffle {
        target.shuffle = shuffle;
    }
    if let Some(can) = update.can_play {
        target.can_play = can;
    }
    if let Some(can) = update.can_pause {
        target.can_pause = can;
    }
    if let Some(can) = update.can_go_next {
        target.can_go_next = can;
    }
    if let Some(can) = update.can_go_previous {
        target.can_go_previous = can;
    }
    if let Some(can) = update.can_seek {
        target.can_seek = can;
    }
}

#[async_trait]
impl Plugin for MprisPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn on_connected(&self, ctx: &PluginContext) -> Result<()> {
        // Ask what the phone has, and say what we have, so neither side waits
        // for the other to speak first.
        ctx.send("kdeconnect.mpris.request", &MprisRequest::player_list()).await?;
        if ctx.peer_supports("kdeconnect.mpris").await
            && let Err(error) = self.announce_players(ctx).await
        {
            tracing::debug!(%error, "announcing local players failed");
        }
        Ok(())
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        if packet.is("kdeconnect.mpris.request") {
            let request: MprisRequest =
                serde_json::from_value(serde_json::Value::Object(packet.body))?;
            return self.handle_request(ctx, request).await;
        }

        if packet.get_bool("transferringAlbumArt") == Some(true) {
            let state: MprisState =
                serde_json::from_value(serde_json::Value::Object(packet.body.clone()))?;
            return self.receive_album_art(ctx, &packet, &state).await;
        }
        let state: MprisState = serde_json::from_value(serde_json::Value::Object(packet.body))?;
        self.handle_state(ctx, state).await
    }

    async fn on_disconnected(&self, ctx: &PluginContext) {
        let device_id = ctx.device_id().await;
        self.remove_device(&device_id).await;
    }

    async fn on_unpaired(&self, ctx: &PluginContext) {
        let device_id = ctx.device_id().await;
        self.remove_device(&device_id).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use braid_proto::{LoopStatus, MprisAction};

    #[tokio::test]
    async fn asks_for_the_player_list_on_connect() {
        let (ctx, _device, packets, _events) = crate::plugin::testing::context("mpris").await;
        MprisPlugin::new().on_connected(&ctx).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.mpris.request");
        assert_eq!(packet.get_bool("requestPlayerList"), Some(true));
    }

    #[tokio::test]
    async fn player_lists_are_acknowledged_and_queried() {
        let (ctx, _device, packets, events) = crate::plugin::testing::context("mpris-list").await;
        let plugin = MprisPlugin::new();
        let mut packet = Packet::new("kdeconnect.mpris");
        packet.set("playerList", serde_json::json!(["spotify", "vlc"]));

        plugin.handle(&ctx, packet).await.unwrap();
        // One now-playing request per player.
        let first = packets.recv().await.unwrap();
        let second = packets.recv().await.unwrap();
        assert_eq!(first.get_str("player"), Some("spotify"));
        assert_eq!(second.get_str("player"), Some("vlc"));
        assert_eq!(first.get_bool("requestNowPlaying"), Some(true));
        assert!(matches!(events.recv().await.unwrap(), ManagerEvent::MprisChanged { .. }));
    }

    #[tokio::test]
    async fn player_list_requests_are_answered() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("mpris-request").await;
        let plugin = MprisPlugin::new();
        let mut packet = Packet::new("kdeconnect.mpris.request");
        packet.set("requestPlayerList", serde_json::json!(true));
        plugin.handle(&ctx, packet).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.mpris");
        assert_eq!(packet.get("playerList").and_then(|v| v.as_array()).map(Vec::len), Some(0));
    }

    #[tokio::test]
    async fn requests_for_unknown_players_are_answered_with_the_list() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("mpris-unknown").await;
        let mut packet = Packet::new("kdeconnect.mpris.request");
        packet.set("player", serde_json::json!("Plex"));
        packet.set("action", serde_json::json!("PlayPause"));

        MprisPlugin::new().handle(&ctx, packet).await.unwrap();
        let reply = packets.recv().await.unwrap();
        assert_eq!(reply.packet_type, "kdeconnect.mpris");
        assert!(reply.get("playerList").is_some(), "an unknown player should get the list back");
    }

    #[tokio::test]
    async fn partial_updates_merge() {
        let mut state = PlayerState {
            bus_name: "p".into(),
            title: Some("Old".into()),
            volume_percent: 50,
            ..PlayerState::default()
        };
        let update = MprisState {
            title: Some("New".into()),
            is_playing: Some(true),
            ..MprisState::default()
        };
        merge_state(&mut state, &update);
        assert_eq!(state.title.as_deref(), Some("New"));
        assert_eq!(state.volume_percent, 50);
        assert!(state.is_playing);
    }

    #[tokio::test]
    async fn updates_use_milliseconds_and_carry_loop_state() {
        let mut state = PlayerState { bus_name: "p".into(), ..PlayerState::default() };
        let update = MprisState {
            pos: Some(42_500),
            length: Some(210_000),
            loop_status: Some("Track".into()),
            shuffle: Some(true),
            now_playing: Some("Band - Song".into()),
            ..MprisState::default()
        };

        merge_state(&mut state, &update);
        assert_eq!(state.position_seconds, 42);
        assert_eq!(state.length_seconds, 210);
        assert_eq!(state.loop_status, "Track");
        assert!(state.shuffle);
        // The combined line is split when the parts are missing.
        assert_eq!(state.artist.as_deref(), Some("Band"));
        assert_eq!(state.title.as_deref(), Some("Song"));
    }

    #[test]
    fn action_and_loop_parsing_are_lenient() {
        let request = MprisRequest {
            player: "p".into(),
            action: Some("PlayPause".into()),
            set_loop_status: Some("Track".into()),
            ..MprisRequest::default()
        };
        assert_eq!(request.parsed_action(), Some(MprisAction::PlayPause));
        assert_eq!(request.parsed_loop_status(), Some(LoopStatus::Track));
    }

    /// A context whose peer advertises MPRIS, so publishing is not skipped.
    async fn publishing_context(
        name: &str,
    ) -> (crate::plugin::PluginContext, crossfire::AsyncRx<crossfire::mpsc::Array<Packet>>) {
        let (ctx, device, packets, _events) = crate::plugin::testing::context(name).await;
        device
            .set_identity(braid_proto::Identity::new(
                "fedcba9876543210fedcba9876543210",
                "test-phone",
                braid_proto::DeviceType::new("phone"),
                vec!["kdeconnect.mpris".to_string()],
                vec!["kdeconnect.mpris".to_string()],
            ))
            .await;
        (ctx, packets)
    }

    #[tokio::test]
    async fn local_player_changes_reach_the_peer() {
        let (ctx, packets) = publishing_context("mpris-publish").await;
        let plugin = MprisPlugin::new();
        let state = PlayerState {
            bus_name: "org.mpris.MediaPlayer2.spotify".into(),
            identity: "Spotify".into(),
            title: Some("Song".into()),
            position_seconds: 42,
            length_seconds: 210,
            ..PlayerState::default()
        };

        plugin.publish(std::slice::from_ref(&ctx), &state.to_proto()).await;

        let packet = packets.recv().await.expect("a packet for the phone");
        assert_eq!(packet.packet_type, "kdeconnect.mpris");
        // The peer knows the player by its identity, and the wire is in
        // milliseconds.
        assert_eq!(packet.get_str("player"), Some("Spotify"));
        assert_eq!(packet.get("pos").and_then(|value| value.as_i64()), Some(42_000));
        assert_eq!(packet.get("length").and_then(|value| value.as_i64()), Some(210_000));
    }

    #[tokio::test]
    async fn the_player_list_announces_artwork_payloads() {
        let (ctx, packets) = publishing_context("mpris-announce").await;
        let plugin = MprisPlugin::new();

        plugin.publish_players(std::slice::from_ref(&ctx), vec!["Spotify".into()]).await;

        let packet = packets.recv().await.expect("a packet for the phone");
        assert_eq!(packet.get("playerList"), Some(&serde_json::json!(["Spotify"])),);
        // The phone may ask for a local player's artwork; braid serves the
        // `mpris:artUrl` file over a payload.
        assert_eq!(packet.get_bool("supportAlbumArtPayload"), Some(true));
    }

    #[tokio::test]
    async fn peers_without_the_capability_hear_nothing() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("mpris-no-capability").await;
        let plugin = MprisPlugin::new();

        plugin.publish_players(std::slice::from_ref(&ctx), vec!["Spotify".into()]).await;

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), packets.recv())
                .await
                .is_err(),
            "a peer that does not advertise MPRIS must not be sent MPRIS updates"
        );
    }

    /// A PNG header plus `tail`, so a payload is recognisably an image and
    /// unique between runs.
    fn artwork(tail: &str) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(tail.as_bytes());
        bytes
    }

    /// Wait for a packet, or fail rather than hang when none arrives.
    async fn next_packet(
        packets: &mut crossfire::AsyncRx<crossfire::mpsc::Array<Packet>>,
    ) -> Option<Packet> {
        tokio::time::timeout(std::time::Duration::from_millis(200), packets.recv())
            .await
            .ok()
            .and_then(Result::ok)
    }

    #[tokio::test]
    async fn a_cached_cover_is_published_without_asking_the_phone() {
        let (ctx, _device, mut packets, _events) =
            crate::plugin::testing::context("mpris-art-cached").await;
        let plugin = MprisPlugin::new();
        let device_id = ctx.device_id().await;
        let url = "kdeconnect://art/cached";
        let cached =
            mpris_art::store_art(&ctx.config.config_dir, url, &artwork("cached")).await.unwrap();

        let resolved =
            plugin.resolve_art(&ctx, &device_id, "Plex", Some(url.into()), false, None).await;

        assert_eq!(resolved, mpris_art::file_url(&cached));
        assert!(next_packet(&mut packets).await.is_none(), "a cached cover needs no transfer");
    }

    #[tokio::test]
    async fn remote_cover_urls_are_passed_through() {
        let (ctx, _device, mut packets, _events) =
            crate::plugin::testing::context("mpris-art-http").await;
        let plugin = MprisPlugin::new();
        let device_id = ctx.device_id().await;

        let resolved = plugin
            .resolve_art(
                &ctx,
                &device_id,
                "Plex",
                Some("https://example.org/a.jpg".into()),
                false,
                None,
            )
            .await;

        // A local client can fetch this one itself, so it goes out unchanged.
        assert_eq!(resolved.as_deref(), Some("https://example.org/a.jpg"));
        assert!(next_packet(&mut packets).await.is_none());
    }

    #[tokio::test]
    async fn a_phone_cover_is_requested_once() {
        let (ctx, _device, mut packets, _events) =
            crate::plugin::testing::context("mpris-art-request").await;
        let plugin = MprisPlugin::new();
        let device_id = ctx.device_id().await;
        plugin.art_payloads.lock().await.insert(device_id.clone(), true);
        let url = "kdeconnect://art/5f2e";

        // Nothing is published until the bytes arrive, because the URL only
        // exists on the phone.
        let resolved =
            plugin.resolve_art(&ctx, &device_id, "Plex", Some(url.into()), false, None).await;
        assert_eq!(resolved, None);

        let request = next_packet(&mut packets).await.expect("an album-art request");
        assert_eq!(request.packet_type, "kdeconnect.mpris.request");
        assert_eq!(request.get_str("player"), Some("Plex"));
        assert_eq!(request.get_str("albumArtUrl"), Some(url));

        // The same announcement repeated is not a second request.
        let resolved =
            plugin.resolve_art(&ctx, &device_id, "Plex", Some(url.into()), false, None).await;
        assert_eq!(resolved, None);
        assert!(next_packet(&mut packets).await.is_none());
    }

    #[tokio::test]
    async fn cover_urls_are_not_requested_from_a_peer_without_payloads() {
        let (ctx, _device, mut packets, _events) =
            crate::plugin::testing::context("mpris-art-unsupported").await;
        let plugin = MprisPlugin::new();
        let device_id = ctx.device_id().await;

        let resolved = plugin
            .resolve_art(&ctx, &device_id, "Plex", Some("kdeconnect://art/1".into()), false, None)
            .await;

        assert_eq!(resolved, None);
        assert!(next_packet(&mut packets).await.is_none());
    }

    #[tokio::test]
    async fn a_track_without_artwork_drops_the_previous_cover() {
        let (ctx, _device, _packets, _events) =
            crate::plugin::testing::context("mpris-art-cleared").await;
        let plugin = MprisPlugin::new();
        let device_id = ctx.device_id().await;
        plugin.art_payloads.lock().await.insert(device_id.clone(), true);

        plugin
            .resolve_art(&ctx, &device_id, "Plex", Some("kdeconnect://art/old".into()), false, None)
            .await;

        // The next track brings no `albumArtUrl`, so the old cover must go.
        let resolved = plugin
            .resolve_art(&ctx, &device_id, "Plex", None, true, Some("file:///cache/old".into()))
            .await;
        assert_eq!(resolved, None);
        assert!(!plugin.art.lock().await.contains_key(&(device_id, "Plex".to_string())));
    }

    #[test]
    fn a_track_change_is_recognised_from_either_track_shape() {
        let playing = PlayerState {
            bus_name: "p".into(),
            title: Some("Song".into()),
            artist: Some("Band".into()),
            album: Some("Record".into()),
            ..PlayerState::default()
        };

        assert!(!track_changed(&playing, &MprisState::for_player("p")));
        assert!(!track_changed(
            &playing,
            &MprisState { title: Some("Song".into()), ..MprisState::default() }
        ));
        assert!(track_changed(
            &playing,
            &MprisState { title: Some("Other".into()), ..MprisState::default() }
        ));
        assert!(track_changed(
            &playing,
            &MprisState { album: Some("Live".into()), ..MprisState::default() }
        ));
        // A peer that only sends the combined line still identifies the track.
        assert!(!track_changed(
            &playing,
            &MprisState { now_playing: Some("Band - Song".into()), ..MprisState::default() }
        ));
        assert!(track_changed(
            &playing,
            &MprisState { now_playing: Some("Band - Other".into()), ..MprisState::default() }
        ));
    }

    #[tokio::test]
    async fn downloads_and_caches_album_art() {
        let (ctx, device, _packets, _events) =
            crate::plugin::testing::context("mpris-art-download").await;
        // Only the address family matters; the port comes from the packet.
        device.set_address(Some("127.0.0.1:1".parse().unwrap())).await;
        let plugin = MprisPlugin::new();
        let device_id = ctx.device_id().await;
        plugin.art_payloads.lock().await.insert(device_id.clone(), true);

        // A unique URL keeps a previous run's cache from satisfying the check.
        let url = format!("kdeconnect://art/{}", crate::random::uuid_v4());
        plugin.resolve_art(&ctx, &device_id, "Plex", Some(url.clone()), false, None).await;

        let bytes = artwork("cover");
        let certificate = ctx.services.certificate().expect("the test device has a certificate");
        let server = PayloadServer::bind(certificate).await.unwrap();
        let port = server.port();
        let expected = bytes.clone();
        let sending = tokio::spawn(async move {
            server.send_bytes(bytes, std::time::Duration::from_secs(5), None).await
        });

        let mut packet = Packet::new("kdeconnect.mpris");
        packet.set("player", serde_json::json!("Plex"));
        packet.set("albumArtUrl", serde_json::json!(url));
        packet.set("transferringAlbumArt", serde_json::json!(true));
        packet.set_payload(expected.len() as u64, port);
        plugin.handle(&ctx, packet).await.unwrap();

        let cached = mpris_art::cache_path(&ctx.config.config_dir, &url);
        assert_eq!(tokio::fs::read(&cached).await.unwrap(), expected);
        sending.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn ignores_artwork_for_a_track_that_was_not_announced() {
        let (ctx, device, _packets, _events) =
            crate::plugin::testing::context("mpris-art-unsolicited").await;
        device.set_address(Some("127.0.0.1:1".parse().unwrap())).await;
        let url = format!("kdeconnect://art/{}", crate::random::uuid_v4());

        let mut packet = Packet::new("kdeconnect.mpris");
        packet.set("player", serde_json::json!("Plex"));
        packet.set("albumArtUrl", serde_json::json!(url));
        packet.set("transferringAlbumArt", serde_json::json!(true));
        packet.set_payload(8, 1);

        MprisPlugin::new().handle(&ctx, packet).await.unwrap();

        assert!(!mpris_art::cache_path(&ctx.config.config_dir, &url).exists());
    }

    #[tokio::test]
    async fn rejects_album_art_that_is_not_an_image() {
        let (ctx, device, _packets, _events) =
            crate::plugin::testing::context("mpris-art-not-an-image").await;
        device.set_address(Some("127.0.0.1:1".parse().unwrap())).await;
        let plugin = MprisPlugin::new();
        let device_id = ctx.device_id().await;
        plugin.art_payloads.lock().await.insert(device_id.clone(), true);

        let url = format!("kdeconnect://art/{}", crate::random::uuid_v4());
        plugin.resolve_art(&ctx, &device_id, "Plex", Some(url.clone()), false, None).await;

        let bytes = b"<html>not a cover</html>".to_vec();
        let certificate = ctx.services.certificate().expect("the test device has a certificate");
        let server = PayloadServer::bind(certificate).await.unwrap();
        let port = server.port();
        let size = bytes.len() as u64;
        let sending = tokio::spawn(async move {
            server.send_bytes(bytes, std::time::Duration::from_secs(5), None).await
        });

        let mut packet = Packet::new("kdeconnect.mpris");
        packet.set("player", serde_json::json!("Plex"));
        packet.set("albumArtUrl", serde_json::json!(url));
        packet.set("transferringAlbumArt", serde_json::json!(true));
        packet.set_payload(size, port);
        plugin.handle(&ctx, packet).await.unwrap();

        assert!(!mpris_art::cache_path(&ctx.config.config_dir, &url).exists());
        sending.await.unwrap().unwrap();
    }
}
