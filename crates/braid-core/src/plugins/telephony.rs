//! `kdeconnect.telephony` — incoming, outgoing and missed calls.
//!
//! `ringing` and `talking` are the only events that change desktop state.
//! `talking` covers an answered incoming call and an outgoing one alike: the
//! protocol has no direction flag, the phone reports `talking` as soon as the
//! call is connected. A missed call is notification-only and must not pause or
//! mute anything.
//!
//! The media behaviour is:
//!
//! * while ringing, lower the output volume (default) and optionally pause;
//! * while talking, mute the output volume and microphone (defaults) and pause
//!   local players;
//! * when the call ends, resume exactly the players this call paused, unmute
//!   only what this call muted and put the volume back.
//!
//! A dropped connection does not end a call: the phone keeps talking over the
//! carrier, and the phone never repeats its call state, so the quiet is held
//! for a grace period and re-applied if the phone reconnects. Only a phone
//! that stays away is treated as a finished call.
//!
//! Every change is remembered per device, so a cancel, a mute request or a
//! disconnect cannot leave the desktop permanently quiet. A player the user
//! resumes during the call is never started again by the restore.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use braid_proto::{Packet, Telephony, TelephonyEvent, TelephonyRequest};
use tokio::sync::Mutex;

use crate::config::{TelephonyConfig, VolumeAction};
use crate::manager::ManagerEvent;
use crate::plugin::{Plugin, PluginContext, PluginMetadata};
use crate::services::DesktopServices;
use braid_desktop::Action;

static METADATA: PluginMetadata = PluginMetadata {
    id: "telephony",
    name: "Calls",
    description: "Show incoming, outgoing and missed calls, and quiet the desktop for them.",
    incoming: &["kdeconnect.telephony"],
    outgoing: &[
        "kdeconnect.telephony",
        "kdeconnect.telephony.request",
        "kdeconnect.telephony.request_mute",
    ],
    default_enabled: true,
};

/// The volume a ringing phone lowers the speakers to, as a percentage.
const QUIET_VOLUME: i64 = 15;

/// Action key on a call notification that silences the phone.
pub const MUTE_ACTION: &str = "mute";

/// Notification category for call events. The freedesktop categories are a
/// fixed list that has no entry for calls, so this uses the `x-` extension
/// prefix reserved for application-private categories.
const CALL_CATEGORY: &str = "x-braid.call";

/// How a call event is presented to the desktop.
///
/// The caller is the title and the call state is the body; ringing is urgent
/// and offers Mute, and a connected call is normal with no button. Keeping
/// this pure lets the presentation be tested without a notification server.
fn call_notification(event: TelephonyEvent, caller: &str) -> (&str, &'static str, u8, bool) {
    match event {
        TelephonyEvent::Ringing => (caller, "Incoming call", 2, true),
        _ => (caller, "Ongoing call", 1, false),
    }
}

/// Whether braid raises its own notification for this event.
///
/// Only a call does. `missedCall` and `sms` are delivered through the phone's
/// ordinary notification mirroring; that copy is the one the user should see
/// because it names the application and offers its actions.
fn raises_notification(event: TelephonyEvent) -> bool {
    matches!(event, TelephonyEvent::Ringing | TelephonyEvent::Talking)
}

/// One call notification braid raises itself.
///
/// The freedesktop notification call carries too many positional parameters to
/// read at the call site, and every one of them comes from the same event, so
/// they travel together.
struct CallNotice<'a> {
    /// Stable id, so a repeated event replaces its predecessor.
    id: String,
    title: &'a str,
    body: &'a str,
    /// Base64 contact photo, when the phone sent one.
    thumbnail: Option<&'a str>,
    urgency: u8,
    actionable: bool,
}

/// How long the output takes to reach its call level, either way.
///
/// A step change is jarring under a ringtone and clips the first second of a
/// resumed track, so the level eases over about a second like the GNOME
/// volume keys do.
const FADE: Duration = Duration::from_millis(1000);

/// What braid shows when the phone provides neither a name nor a number.
///
/// It doubles as the notification id component so two anonymous calls still
/// supersede one another.
const UNKNOWN_CALLER: &str = "Unknown Contact";

/// How long a call keeps the desktop quiet across a dropped connection.
///
/// A phone's link can flap mid-call (the screen turns off, the network
/// changes) and the call carries on over the carrier. Phones do not answer
/// `kdeconnect.telephony.request`, so once the `talking` packet is lost there
/// is no way to ask again: restoring on the disconnect would resume music and
/// unmute the microphone while the user is still on the call. The call is
/// therefore kept for a grace period and re-applied if the phone comes back;
/// when it does not come back, the desktop is restored after all.
const CALL_GRACE: Duration = Duration::from_secs(120);

/// The longest one call may keep the desktop quiet across repeated disconnects.
///
/// [`CALL_GRACE`] covers a *single* drop: the phone staying away for longer
/// than that is treated as a finished call. A phone whose link flaps more often
/// than that never trips it, because every reconnect restarts the hold and
/// re-applies the quiet. That is unbounded in practice: a cancel sent while the
/// link is down is lost for good, and the phone never repeats its call state, so
/// one call can leave the desktop muted for hours.
///
/// The ceiling is measured from the first disconnect of a call and no reconnect
/// moves it. It trades a long call being un-muted against the desktop staying
/// muted after the call ended; the latter is silent and easy to miss, so it is
/// the one to avoid.
const CALL_HOLD_LIMIT: Duration = Duration::from_secs(600);

/// The media actions one call event asks for.
#[derive(Debug, Clone, Copy)]
struct CallPolicy {
    volume: VolumeAction,
    pause: bool,
    microphone: bool,
}

impl CallPolicy {
    /// The policy the configuration gives one call event.
    ///
    /// `None` for events that are not calls, which must leave media alone.
    fn for_event(config: &TelephonyConfig, event: TelephonyEvent) -> Option<Self> {
        match event {
            TelephonyEvent::Ringing => Some(Self {
                volume: config.ringing_volume,
                pause: config.ringing_pause,
                microphone: false,
            }),
            TelephonyEvent::Talking => Some(Self {
                volume: config.talking_volume,
                pause: config.talking_pause,
                microphone: config.talking_microphone,
            }),
            _ => None,
        }
    }
}

/// Desktop changes one call is responsible for undoing.
#[derive(Debug, Default)]
struct CallAudioState {
    /// Bus names of players this call paused.
    paused_players: Vec<String>,
    /// The output volume before this call lowered it.
    lowered_from: Option<i64>,
    /// Whether this call muted the speakers.
    muted_output: bool,
    /// Whether this call muted the microphone.
    muted_microphone: bool,
}

impl CallAudioState {
    /// Apply one event's policy. Errors are logged, never fatal: a desktop
    /// without PulseAudio must still show the call.
    async fn apply(&mut self, services: &DesktopServices, policy: CallPolicy) {
        if policy.pause {
            self.pause(services).await;
        }
        match policy.volume {
            VolumeAction::Nothing => {}
            VolumeAction::Lower => self.lower(services).await,
            VolumeAction::Mute => self.mute_output(services).await,
            // "restore" undoes audio changes made by an earlier event without
            // touching playback.
            VolumeAction::Restore => self.restore_audio(services).await,
        }
        if policy.microphone {
            self.mute_microphone(services).await;
        }
    }

    /// Undo everything, resuming playback before raising the volume so the
    /// first second of music is not lost.
    async fn restore(&mut self, services: &DesktopServices) {
        self.resume(services).await;
        self.restore_audio(services).await;
    }

    async fn pause(&mut self, services: &DesktopServices) {
        let Some(media) = services.media_pauser.as_ref() else {
            return;
        };
        match media.pause_all_playing().await {
            Ok(players) => {
                for player in players {
                    if !self.paused_players.contains(&player) {
                        self.paused_players.push(player);
                    }
                }
            }
            Err(error) => tracing::debug!(%error, "pausing media for a call failed"),
        }
    }

    async fn resume(&mut self, services: &DesktopServices) {
        if self.paused_players.is_empty() {
            return;
        }
        let Some(media) = services.media_pauser.as_ref() else {
            self.paused_players.clear();
            return;
        };
        match media.resume_paused(&self.paused_players).await {
            Ok(()) => self.paused_players.clear(),
            Err(error) => tracing::debug!(%error, "resuming media after a call failed"),
        }
    }

    async fn lower(&mut self, services: &DesktopServices) {
        let volume = match services.sinks.default_volume().await {
            Ok(volume) => volume,
            Err(error) => {
                tracing::warn!(%error, "reading the output volume for a call failed");
                return;
            }
        };
        // Only lower when the volume is above the target, so a user already
        // listening quietly keeps their level.
        if volume <= QUIET_VOLUME {
            return;
        }
        if self.lowered_from.is_none() {
            self.lowered_from = Some(volume);
        }
        if let Err(error) = services.sinks.fade_default_volume(QUIET_VOLUME, FADE).await {
            tracing::warn!(%error, "lowering the volume for a call failed");
        }
    }

    async fn mute_output(&mut self, services: &DesktopServices) {
        let muted = match services.sinks.default_muted().await {
            Ok(muted) => muted,
            Err(error) => {
                tracing::warn!(%error, "reading the output mute state for a call failed");
                return;
            }
        };
        // Never take ownership of a mute the user set themselves.
        if muted {
            return;
        }
        match services.sinks.set_default_muted(true).await {
            Ok(()) => self.muted_output = true,
            Err(error) => tracing::warn!(%error, "muting the output for a call failed"),
        }
    }

    async fn mute_microphone(&mut self, services: &DesktopServices) {
        match services.sinks.microphone_muted().await {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => {
                // Without a readable state braid cannot know whether it is
                // safe to unmute later, so it leaves the microphone alone.
                tracing::warn!(%error, "reading the microphone state for a call failed");
                return;
            }
        }
        match services.sinks.set_microphone_muted(true).await {
            Ok(()) => self.muted_microphone = true,
            Err(error) => tracing::warn!(%error, "muting the microphone for a call failed"),
        }
    }

    /// Put back the audio levels without resuming playback.
    async fn restore_audio(&mut self, services: &DesktopServices) {
        if self.muted_microphone {
            match services.sinks.set_microphone_muted(false).await {
                Ok(()) => self.muted_microphone = false,
                Err(error) => {
                    tracing::warn!(%error, "unmuting the microphone after a call failed")
                }
            }
        }
        if self.muted_output {
            match services.sinks.set_default_muted(false).await {
                Ok(()) => self.muted_output = false,
                Err(error) => tracing::warn!(%error, "unmuting the output after a call failed"),
            }
        }
        if let Some(volume) = self.lowered_from.take() {
            match services.sinks.fade_default_volume(volume, FADE).await {
                Ok(()) => {}
                Err(error) => {
                    tracing::warn!(%error, "restoring the volume after a call failed");
                    self.lowered_from = Some(volume);
                }
            }
        }
    }
}

/// One call on one device.
#[derive(Debug)]
struct Call {
    /// The last event the phone announced, which decides what Mute means.
    event: TelephonyEvent,
    /// The desktop changes this call is responsible for.
    audio: CallAudioState,
    /// Bumped whenever the connection changes. A pending restore captures the
    /// value it saw, so a reconnect that re-applies the call leaves it stale.
    generation: u64,
    /// When the hold across disconnects began. Only the first disconnect of a
    /// call sets it, so reconnects cannot push [`CALL_HOLD_LIMIT`] further out.
    hold_since: Option<tokio::time::Instant>,
}

/// Withdraw every call notification a device owns.
///
/// Shared by the plugin and by the detached task that restores a call whose
/// phone never came back, which has no access to the plugin itself.
async fn close_notifications_for(
    services: &DesktopServices,
    notifications: &Mutex<HashMap<(String, String), u32>>,
    device_id: &str,
) {
    let ids: Vec<String> = {
        let notifications = notifications.lock().await;
        notifications
            .keys()
            .filter(|(device, _)| device == device_id)
            .map(|(_, id)| id.clone())
            .collect()
    };
    for id in ids {
        let local = notifications.lock().await.remove(&(device_id.to_string(), id));
        if let (Some(local), Some(sender)) = (local, services.notifications.as_ref())
            && let Err(error) = sender.close(local).await
        {
            tracing::debug!(%error, "withdrawing a call notification failed");
        }
    }
}

/// Call notifications and the media state each device's call owns.
#[derive(Debug, Default)]
pub struct TelephonyPlugin {
    /// `(device id, notification id)` to the desktop notification server's id.
    notifications: Arc<Mutex<HashMap<(String, String), u32>>>,
    /// The call in progress on each device, if there is one.
    calls: Arc<Mutex<HashMap<String, Call>>>,
}

impl TelephonyPlugin {
    /// A plugin with no active calls.
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the phone for its current call state.
    pub async fn request(&self, ctx: &PluginContext) -> Result<()> {
        ctx.send("kdeconnect.telephony.request", &TelephonyRequest::default()).await
    }

    /// Silence the ringing phone.
    ///
    /// The peer's `request_mute` only silences its ringer — it does not mute
    /// a connected call — so this is a ringing-call action. Pressing it
    /// during a connected call must not undo the quiet the call asked for:
    /// resuming music and unmuting the microphone mid-call would be the exact
    /// opposite of what the user wants. The call notification stays either way:
    /// the call itself has not ended.
    pub async fn mute(&self, ctx: &PluginContext) -> Result<()> {
        ctx.send("kdeconnect.telephony.request_mute", &serde_json::json!({})).await?;
        let device_id = ctx.device_id().await;
        let answered = {
            let calls = self.calls.lock().await;
            calls.get(&device_id).is_some_and(|call| call.event == TelephonyEvent::Talking)
        };
        if !answered {
            self.restore_call(ctx, &device_id).await;
        }
        Ok(())
    }

    /// The name a call is announced under, falling back to a placeholder.
    ///
    /// [`Telephony::display_name`] already prefers the contact name and then
    /// the number, so the placeholder only appears for a fully anonymous call.
    fn caller(telephony: &Telephony) -> String {
        let name = telephony.display_name();
        if name.is_empty() { UNKNOWN_CALLER.to_string() } else { name }
    }

    /// The notification id for one event: `event|sender`, so a repeated event
    /// for the same caller replaces its previous notification.
    fn notification_id(event: TelephonyEvent, caller: &str) -> String {
        format!("{}|{caller}", event.as_str())
    }

    /// The other notification a call owns: a phone answered while ringing
    /// replaces the ringing notification with a talking one.
    fn counterpart(event: TelephonyEvent) -> Option<TelephonyEvent> {
        match event {
            TelephonyEvent::Ringing => Some(TelephonyEvent::Talking),
            TelephonyEvent::Talking => Some(TelephonyEvent::Ringing),
            _ => None,
        }
    }

    /// Apply the configuration for one event to this device's call.
    async fn apply_media(&self, ctx: &PluginContext, event: TelephonyEvent) {
        let device_id = ctx.device_id().await;
        let policy = ctx.services.call_policy(&device_id);
        let Some(policy) = CallPolicy::for_event(&policy, event) else {
            return;
        };
        let mut calls = self.calls.lock().await;
        let call = calls.entry(device_id.clone()).or_insert_with(|| Call {
            event,
            audio: CallAudioState::default(),
            generation: 0,
            hold_since: None,
        });
        call.event = event;
        call.audio.apply(&ctx.services, policy).await;
        tracing::info!(
            device = %device_id,
            event = event.as_str(),
            muted_output = call.audio.muted_output,
            muted_microphone = call.audio.muted_microphone,
            paused = call.audio.paused_players.len(),
            "applied the audio policy for a call"
        );
    }

    /// Undo this device's media changes and forget the call.
    async fn restore_call(&self, ctx: &PluginContext, device_id: &str) {
        let removed = {
            let mut calls = self.calls.lock().await;
            calls.remove(device_id)
        };
        let Some(mut call) = removed else {
            return;
        };
        call.audio.restore(&ctx.services).await;
        tracing::info!(device = %device_id, "restored the desktop after a call");
    }

    /// Keep a call across a dropped connection, restoring it if the phone
    /// does not come back.
    ///
    /// Returns whether a call was in progress. The caller leaves the call's
    /// notification and D-Bus event alone in that case, so the user still sees
    /// the call while the link re-establishes.
    ///
    /// Two timers run here. [`CALL_GRACE`] decides that a single absence is over
    /// and is cancelled by a reconnect. [`CALL_HOLD_LIMIT`] is armed once, by
    /// the first disconnect of the call, and no reconnect disarms it, so a phone
    /// that keeps flapping cannot keep the desktop quiet forever.
    async fn hold_call_across_disconnect(&self, ctx: &PluginContext, device_id: &str) -> bool {
        let (generation, first_hold) = {
            let mut calls = self.calls.lock().await;
            let Some(call) = calls.get_mut(device_id) else {
                return false;
            };
            call.generation += 1;
            let first_hold = call.hold_since.is_none();
            call.hold_since.get_or_insert_with(tokio::time::Instant::now);
            (call.generation, first_hold)
        };
        tracing::info!(
            device = %device_id,
            seconds = CALL_GRACE.as_secs(),
            "the connection dropped during a call; holding its audio changes"
        );
        if first_hold {
            self.arm_hold_limit(ctx, device_id.to_string());
        }
        let calls = self.calls.clone();
        let notifications = self.notifications.clone();
        let ctx = ctx.clone();
        let device_id = device_id.to_string();
        let held = device_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(CALL_GRACE).await;
            let removed = {
                let mut calls = calls.lock().await;
                match calls.get(&held) {
                    Some(call) if call.generation == generation => calls.remove(&held),
                    _ => None,
                }
            };
            let Some(mut call) = removed else {
                return;
            };
            call.audio.restore(&ctx.services).await;
            close_notifications_for(&ctx.services, &notifications, &held).await;
            tracing::info!(device = %held, "the phone did not come back; restored the desktop");
            ctx.emit(ManagerEvent::Telephony {
                device_id: held,
                event: String::new(),
                address: String::new(),
                display_name: String::new(),
                thumbnail: String::new(),
            })
            .await;
        });
        true
    }

    /// Give up on a call whose link keeps flapping.
    ///
    /// The call is dropped even if the phone is connected at that moment: only
    /// the cancel packet can prove a call ended, and the phone sends it once, so
    /// a missed one would otherwise mute the desktop until the daemon restarts.
    fn arm_hold_limit(&self, ctx: &PluginContext, device_id: String) {
        let calls = self.calls.clone();
        let notifications = self.notifications.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(CALL_HOLD_LIMIT).await;
            let removed = calls.lock().await.remove(&device_id);
            let Some(mut call) = removed else {
                return;
            };
            call.audio.restore(&ctx.services).await;
            close_notifications_for(&ctx.services, &notifications, &device_id).await;
            tracing::warn!(
                device = %device_id,
                seconds = CALL_HOLD_LIMIT.as_secs(),
                "no call event for the whole hold limit; restored the desktop"
            );
            ctx.emit(ManagerEvent::Telephony {
                device_id,
                event: String::new(),
                address: String::new(),
                display_name: String::new(),
                thumbnail: String::new(),
            })
            .await;
        });
    }

    /// Clear the reported event, which withdraws the Shell's own notification.
    async fn emit_cleared(&self, ctx: &PluginContext, device_id: &str) {
        ctx.emit(ManagerEvent::Telephony {
            device_id: device_id.to_string(),
            event: String::new(),
            address: String::new(),
            display_name: String::new(),
            thumbnail: String::new(),
        })
        .await;
    }

    /// Show a call notification through the desktop's notification server.
    ///
    /// The Shell extension watches the telephony D-Bus properties and raises
    /// its own actionable notification, so braid stays quiet when it is
    /// running. `notice.id` makes a repeated event replace its predecessor
    /// instead of stacking.
    ///
    /// `notice.thumbnail` is the phone's base64 contact photo, `notice.urgency`
    /// follows the desktop convention of critical while ringing and normal once
    /// the call is connected, and `notice.actionable` adds the Mute button that
    /// only makes sense for a call braid can silence.
    async fn show_notification(&self, ctx: &PluginContext, notice: CallNotice<'_>) {
        if ctx.services.shell_notifications() {
            return;
        }
        let device_id = ctx.device_id().await;
        self.close_notification(ctx, &device_id, &notice.id).await;
        let actions = if notice.actionable {
            vec![Action { key: MUTE_ACTION.to_owned(), label: "Mute".to_owned() }]
        } else {
            Vec::new()
        };
        let local_id = ctx
            .services
            .notify_call(
                notice.title,
                notice.body,
                notice.thumbnail,
                &actions,
                notice.urgency,
                CALL_CATEGORY,
            )
            .await;
        if local_id != 0 {
            self.notifications.lock().await.insert((device_id, notice.id), local_id);
        }
    }

    /// The device whose call notification was shown under `local_id`.
    ///
    /// The desktop notification server only hands back its own id, so this is
    /// how an action on the libnotify fallback finds the phone to mute.
    pub async fn device_for_local_notification(&self, local_id: u32) -> Option<String> {
        let notifications = self.notifications.lock().await;
        notifications
            .iter()
            .find(|((_, _), local)| **local == local_id)
            .map(|((device, _), _)| device.clone())
    }

    /// Withdraw one of this device's call notifications.
    async fn close_notification(&self, ctx: &PluginContext, device_id: &str, id: &str) {
        let local =
            self.notifications.lock().await.remove(&(device_id.to_string(), id.to_string()));
        if let (Some(local), Some(sender)) = (local, ctx.services.notifications.as_ref())
            && let Err(error) = sender.close(local).await
        {
            tracing::debug!(%error, "withdrawing a call notification failed");
        }
    }

    /// Withdraw every call notification a device owns.
    async fn close_device_notifications(&self, ctx: &PluginContext, device_id: &str) {
        close_notifications_for(&ctx.services, &self.notifications, device_id).await;
    }

    /// Handle one `kdeconnect.telephony` packet.
    async fn handle_telephony(&self, ctx: &PluginContext, telephony: Telephony) -> Result<()> {
        let device_id = ctx.device_id().await;
        let event = telephony.kind();
        let caller = Self::caller(&telephony);
        let address = telephony.phone_number.clone().unwrap_or_default();
        let display_name = telephony.display_name();
        let thumbnail = telephony.phone_thumbnail.clone();

        if telephony.is_cancellation() {
            // The phone announces the end of an event with `isCancel`. Close the
            // notification it created and undo whatever media changes it made.
            self.close_notification(ctx, &device_id, &Self::notification_id(event, &caller)).await;
            if let Some(other) = Self::counterpart(event) {
                self.close_notification(ctx, &device_id, &Self::notification_id(other, &caller))
                    .await;
            }
            // Only the event that is actually in progress may end the call. A
            // dialler that cancels `ringing` when the call is answered would
            // otherwise resume music and unmute the microphone at the moment
            // the user picks up.
            let in_progress = {
                let calls = self.calls.lock().await;
                calls.get(&device_id).map(|call| call.event)
            };
            if in_progress.is_some_and(|active| active != event) {
                tracing::debug!(
                    device = %device_id,
                    cancelled = event.as_str(),
                    active = in_progress.map(|active| active.as_str()).unwrap_or_default(),
                    "ignoring a cancel for a call event that is no longer in progress"
                );
                return Ok(());
            }
            self.restore_call(ctx, &device_id).await;
            // An empty event clears the D-Bus property, which is how the Shell
            // extension learns to withdraw its own call notification.
            ctx.emit(ManagerEvent::Telephony {
                device_id,
                event: String::new(),
                address,
                display_name,
                thumbnail: String::new(),
            })
            .await;
            return Ok(());
        }

        // A missed call or message is also mirrored as the application's own
        // notification, which carries its actions and can be replied to.
        // Raising a second, non-repliable notification next to it would show
        // the same event twice, so only a call gets one of braid's own.
        if raises_notification(event) {
            // Answering a call supersedes its ringing notification.
            if let Some(other) = Self::counterpart(event) {
                self.close_notification(ctx, &device_id, &Self::notification_id(other, &caller))
                    .await;
            }
            self.apply_media(ctx, event).await;
            // Mirroring the desktop convention: the caller is the title and
            // the call state is the body. Ringing is urgent and offers Mute; a
            // connected call is normal and has no button.
            let (title, body, urgency, actionable) = call_notification(event, &caller);
            self.show_notification(
                ctx,
                CallNotice {
                    id: Self::notification_id(event, &caller),
                    title,
                    body,
                    thumbnail: thumbnail.as_deref(),
                    urgency,
                    actionable,
                },
            )
            .await;
        }

        ctx.emit(ManagerEvent::Telephony {
            device_id,
            event: telephony.event.clone(),
            address,
            display_name,
            thumbnail: thumbnail.unwrap_or_default(),
        })
        .await;
        Ok(())
    }
}

#[async_trait]
impl Plugin for TelephonyPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn on_connected(&self, ctx: &PluginContext) -> Result<()> {
        let device_id = ctx.device_id().await;
        // A phone that reconnects mid-call will not announce the call again:
        // it only sends `talking` when the state changes, and it does not
        // answer `kdeconnect.telephony.request`. Re-apply what the call had.
        let carried = {
            let mut calls = self.calls.lock().await;
            calls.get_mut(&device_id).map(|call| {
                call.generation += 1;
                call.event
            })
        };
        if let Some(event) = carried {
            tracing::info!(
                device = %device_id,
                event = event.as_str(),
                "the phone is back during a call; re-applying its audio policy"
            );
            self.apply_media(ctx, event).await;
        }
        self.request(ctx).await
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        let telephony: Telephony = serde_json::from_value(serde_json::Value::Object(packet.body))?;
        self.handle_telephony(ctx, telephony).await
    }

    async fn on_disconnected(&self, ctx: &PluginContext) {
        // A dropped connection can happen mid-call. Nothing will send the
        // matching cancel over a dead channel, but the call itself usually
        // continues on the phone, so the quiet is kept for a grace period
        // rather than undone the moment the socket closes.
        let device_id = ctx.device_id().await;
        if self.hold_call_across_disconnect(ctx, &device_id).await {
            return;
        }
        self.close_device_notifications(ctx, &device_id).await;
        self.emit_cleared(ctx, &device_id).await;
    }

    async fn on_unpaired(&self, ctx: &PluginContext) {
        let device_id = ctx.device_id().await;
        self.restore_call(ctx, &device_id).await;
        self.close_device_notifications(ctx, &device_id).await;
        self.emit_cleared(ctx, &device_id).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use braid_desktop::{Sink, SinkProvider};

    use super::*;
    use crate::services::MediaPlayers;

    /// A sink provider that records what a call did to the desktop.
    #[derive(Debug, Default)]
    struct FakeSinks {
        state: Mutex<FakeAudio>,
    }

    #[derive(Debug)]
    struct FakeAudio {
        volume: i64,
        muted: bool,
        microphone_muted: bool,
        calls: Vec<String>,
    }

    impl Default for FakeAudio {
        fn default() -> Self {
            Self { volume: 60, muted: false, microphone_muted: false, calls: Vec::new() }
        }
    }

    #[async_trait]
    impl SinkProvider for FakeSinks {
        async fn sinks(&self) -> Result<Vec<Sink>> {
            Ok(Vec::new())
        }

        async fn set_volume(&self, _name: &str, volume: i64) -> Result<()> {
            self.state.lock().await.calls.push(format!("set-volume {volume}"));
            Ok(())
        }

        async fn set_muted(&self, _name: &str, _muted: bool) -> Result<()> {
            Ok(())
        }

        async fn default_sink(&self) -> Result<Sink> {
            let state = self.state.lock().await;
            Ok(Sink {
                name: "default".into(),
                description: "Default".into(),
                volume: state.volume,
                muted: state.muted,
                enabled: true,
            })
        }

        async fn set_default_volume(&self, volume: i64) -> Result<()> {
            let mut state = self.state.lock().await;
            state.calls.push(format!("set-default-volume {volume}"));
            state.volume = volume;
            Ok(())
        }

        async fn set_default_muted(&self, muted: bool) -> Result<()> {
            let mut state = self.state.lock().await;
            state.calls.push(format!("set-default-muted {muted}"));
            state.muted = muted;
            Ok(())
        }

        async fn microphone_muted(&self) -> Result<bool> {
            Ok(self.state.lock().await.microphone_muted)
        }

        async fn set_microphone_muted(&self, muted: bool) -> Result<()> {
            let mut state = self.state.lock().await;
            state.calls.push(format!("set-microphone-muted {muted}"));
            state.microphone_muted = muted;
            Ok(())
        }
    }

    /// A pauser that remembers one player, so resume has something to do.
    #[derive(Debug, Default)]
    struct FakeMedia {
        paused: Mutex<Vec<String>>,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl MediaPlayers for FakeMedia {
        async fn pause_all_playing(&self) -> Result<Vec<String>> {
            self.calls.lock().await.push("pause".into());
            let mut paused = self.paused.lock().await;
            if paused.is_empty() {
                paused.push("Spotify".into());
            }
            Ok(paused.clone())
        }

        async fn resume_paused(&self, players: &[String]) -> Result<()> {
            self.calls.lock().await.push(format!("resume {}", players.join(",")));
            Ok(())
        }
    }

    /// A context whose desktop has the fakes and the wanted telephony config.
    async fn call_context(
        name: &str,
        telephony: TelephonyConfig,
    ) -> (
        PluginContext,
        Arc<FakeSinks>,
        Arc<FakeMedia>,
        crossfire::AsyncRx<crossfire::mpsc::Array<Packet>>,
        crossfire::MAsyncRx<crossfire::mpmc::Array<ManagerEvent>>,
    ) {
        let sinks = Arc::new(FakeSinks::default());
        let media = Arc::new(FakeMedia::default());
        let mut services =
            DesktopServices::null(std::env::temp_dir().join(format!("braid-telephony-{name}")))
                .await
                .expect("in-memory desktop services");
        services.sinks = sinks.clone();
        services.media_pauser = Some(media.clone());
        // A call reads its policy through the shared services, which the daemon
        // keeps in step with the preferences, so the test sets it there.
        services.set_default_call_policy(telephony);
        let (ctx, _device, packets, events) =
            crate::plugin::testing::context_with_services(name, services).await;
        (ctx, sinks, media, packets, events)
    }

    fn ringing() -> Packet {
        Packet::parse(
            br#"{"id":1,"type":"kdeconnect.telephony","body":{
                "event":"ringing","phoneNumber":"+15550001","contactName":"Alice"}}"#,
        )
        .unwrap()
    }

    fn talking() -> Packet {
        Packet::parse(
            br#"{"id":2,"type":"kdeconnect.telephony","body":{
                "event":"talking","phoneNumber":"+15550001","contactName":"Alice"}}"#,
        )
        .unwrap()
    }

    fn cancel(event: &str) -> Packet {
        let body = serde_json::json!({
            "event": event,
            "phoneNumber": "+15550001",
            "contactName": "Alice",
            "isCancel": true,
        });
        let mut packet = Packet::new("kdeconnect.telephony");
        packet.body = body.as_object().cloned().unwrap_or_default();
        packet
    }

    #[tokio::test]
    async fn calls_become_events() {
        let (ctx, _sinks, _media, _packets, events) =
            call_context("telephony", TelephonyConfig::default()).await;
        TelephonyPlugin::new().handle(&ctx, ringing()).await.unwrap();

        match events.recv().await.unwrap() {
            ManagerEvent::Telephony { event, address, display_name, .. } => {
                assert_eq!(event, "ringing");
                assert_eq!(address, "+15550001");
                assert_eq!(display_name, "Alice");
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn ringing_lowers_the_volume_and_cancel_restores_it() {
        let (ctx, sinks, _media, _packets, _events) =
            call_context("telephony-ringing", TelephonyConfig::default()).await;
        let plugin = TelephonyPlugin::new();

        plugin.handle(&ctx, ringing()).await.unwrap();
        assert_eq!(sinks.state.lock().await.volume, QUIET_VOLUME);
        // Ringing does not pause by default.
        assert!(sinks.state.lock().await.calls.contains(&"set-default-volume 15".to_string()));

        plugin.handle(&ctx, cancel("ringing")).await.unwrap();
        assert_eq!(sinks.state.lock().await.volume, 60);
    }

    #[tokio::test]
    async fn an_answered_call_pauses_and_mutes_then_a_cancel_undoes_it() {
        let (ctx, sinks, media, _packets, _events) =
            call_context("telephony-talking", TelephonyConfig::default()).await;
        let plugin = TelephonyPlugin::new();

        plugin.handle(&ctx, talking()).await.unwrap();

        assert_eq!(&*media.calls.lock().await, &["pause"]);
        assert!(sinks.state.lock().await.muted, "the speakers should be muted");
        assert!(sinks.state.lock().await.microphone_muted, "the microphone should be muted");

        plugin.handle(&ctx, cancel("talking")).await.unwrap();

        assert_eq!(&*media.calls.lock().await, &["pause", "resume Spotify"]);
        assert!(!sinks.state.lock().await.muted);
        assert!(!sinks.state.lock().await.microphone_muted);
    }

    #[tokio::test]
    async fn an_outgoing_call_is_a_talking_event_and_quiets_the_desktop() {
        // The protocol has no "outgoing" event: a call placed on the phone
        // arrives as `talking` with no preceding `ringing`.
        let (ctx, sinks, media, _packets, events) =
            call_context("telephony-outgoing", TelephonyConfig::default()).await;
        TelephonyPlugin::new().handle(&ctx, talking()).await.unwrap();

        assert_eq!(&*media.calls.lock().await, &["pause"]);
        assert!(sinks.state.lock().await.muted);
        match events.recv().await.unwrap() {
            ManagerEvent::Telephony { event, .. } => assert_eq!(event, "talking"),
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_missed_call_never_touches_media() {
        let (ctx, sinks, media, _packets, events) =
            call_context("telephony-missed", TelephonyConfig::default()).await;
        let mut packet = Packet::new("kdeconnect.telephony");
        packet.set("event", serde_json::json!("missedCall"));
        packet.set("contactName", serde_json::json!("Alice"));

        TelephonyPlugin::new().handle(&ctx, packet).await.unwrap();

        assert!(media.calls.lock().await.is_empty(), "a missed call is not a call to quiet");
        assert!(!sinks.state.lock().await.muted);
        assert_eq!(sinks.state.lock().await.volume, 60);
        match events.recv().await.unwrap() {
            ManagerEvent::Telephony { event, .. } => assert_eq!(event, "missedCall"),
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn cancellation_clears_the_reported_event() {
        let (ctx, _sinks, _media, _packets, events) =
            call_context("telephony-cancel", TelephonyConfig::default()).await;
        TelephonyPlugin::new().handle(&ctx, cancel("ringing")).await.unwrap();

        match events.recv().await.unwrap() {
            ManagerEvent::Telephony { event, display_name, .. } => {
                assert!(event.is_empty(), "the D-Bus Event property must clear: {event:?}");
                assert_eq!(display_name, "Alice");
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn talking_after_ringing_keeps_the_original_volume_to_restore() {
        let (ctx, sinks, _media, _packets, _events) =
            call_context("telephony-answer", TelephonyConfig::default()).await;
        let plugin = TelephonyPlugin::new();

        plugin.handle(&ctx, ringing()).await.unwrap();
        assert_eq!(sinks.state.lock().await.volume, QUIET_VOLUME);
        plugin.handle(&ctx, talking()).await.unwrap();

        // Talking adds mute on top of the lowered volume.
        assert!(sinks.state.lock().await.muted);
        plugin.handle(&ctx, cancel("talking")).await.unwrap();

        assert_eq!(sinks.state.lock().await.volume, 60);
        assert!(!sinks.state.lock().await.muted);
    }

    #[tokio::test]
    async fn muting_the_ringtone_tells_the_phone_and_restores_the_desktop() {
        let (ctx, sinks, media, packets, _events) =
            call_context("telephony-mute", TelephonyConfig::default()).await;
        let plugin = TelephonyPlugin::new();
        plugin.handle(&ctx, ringing()).await.unwrap();

        plugin.mute(&ctx).await.unwrap();

        assert_eq!(packets.recv().await.unwrap().packet_type, "kdeconnect.telephony.request_mute");
        assert!(media.calls.lock().await.is_empty(), "ringing does not pause media");
        let state = sinks.state.lock().await;
        assert_eq!(state.volume, 60, "silencing the ringer puts the volume back");
        assert!(!state.muted);
    }

    #[tokio::test]
    async fn a_late_ringing_cancel_does_not_undo_an_answered_call() {
        // Some diallers cancel `ringing` when the call is picked up. That must
        // not resume music or unmute the microphone on the answered call.
        let (ctx, sinks, media, _packets, _events) =
            call_context("telephony-late-cancel", TelephonyConfig::default()).await;
        let plugin = TelephonyPlugin::new();
        plugin.handle(&ctx, ringing()).await.unwrap();
        plugin.handle(&ctx, talking()).await.unwrap();

        plugin.handle(&ctx, cancel("ringing")).await.unwrap();

        assert_eq!(&*media.calls.lock().await, &["pause"], "the call must stay quiet");
        let state = sinks.state.lock().await;
        assert!(state.muted);
        assert!(state.microphone_muted);
    }

    #[tokio::test]
    async fn muting_an_answered_call_leaves_the_desktop_quiet() {
        // The peer's request_mute only silences its ringer, so pressing Mute
        // during a call must not resume music or unmute the microphone.
        let (ctx, sinks, media, packets, _events) =
            call_context("telephony-mute-answered", TelephonyConfig::default()).await;
        let plugin = TelephonyPlugin::new();
        plugin.handle(&ctx, ringing()).await.unwrap();
        plugin.handle(&ctx, talking()).await.unwrap();

        plugin.mute(&ctx).await.unwrap();

        assert_eq!(packets.recv().await.unwrap().packet_type, "kdeconnect.telephony.request_mute");
        assert_eq!(&*media.calls.lock().await, &["pause"], "music must stay paused");
        let state = sinks.state.lock().await;
        assert!(state.muted, "the speakers must stay muted");
        assert!(state.microphone_muted, "the microphone must stay muted");
    }

    #[tokio::test]
    async fn a_disconnect_mid_call_keeps_the_desktop_quiet() {
        // The call carries on over the carrier while the phone's socket flaps.
        // Undoing the mute here is what used to resume music mid-call.
        let (ctx, sinks, media, _packets, _events) =
            call_context("telephony-drop", TelephonyConfig::default()).await;
        let plugin = TelephonyPlugin::new();
        plugin.handle(&ctx, ringing()).await.unwrap();
        plugin.handle(&ctx, talking()).await.unwrap();

        plugin.on_disconnected(&ctx).await;

        assert_eq!(&*media.calls.lock().await, &["pause"], "music must stay paused");
        let state = sinks.state.lock().await;
        assert!(state.muted, "a dropped connection must not unmute the speakers");
        assert!(state.microphone_muted, "a dropped connection must not unmute the microphone");
    }

    #[tokio::test]
    async fn a_reconnect_mid_call_reapplies_the_policy() {
        let (ctx, sinks, media, _packets, _events) =
            call_context("telephony-reconnect", TelephonyConfig::default()).await;
        let plugin = TelephonyPlugin::new();
        plugin.handle(&ctx, ringing()).await.unwrap();
        plugin.handle(&ctx, talking()).await.unwrap();
        plugin.on_disconnected(&ctx).await;

        // The phone never announces the call again, so braid has to keep it.
        plugin.on_connected(&ctx).await.unwrap();

        let calls = media.calls.lock().await.clone();
        assert!(
            !calls.iter().any(|call| call.starts_with("resume")),
            "the call must stay quiet: {calls:?}"
        );
        assert!(sinks.state.lock().await.muted);
        assert!(sinks.state.lock().await.microphone_muted);

        // The cancel that arrives when the call really ends still restores it.
        plugin.handle(&ctx, cancel("talking")).await.unwrap();

        let calls = media.calls.lock().await.clone();
        assert!(
            calls.last().is_some_and(|call| call == "resume Spotify"),
            "the ended call must resume playback: {calls:?}"
        );
        let state = sinks.state.lock().await;
        assert!(!state.muted);
        assert!(!state.microphone_muted);
        assert_eq!(state.volume, 60);
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_whose_phone_never_returns_is_restored_after_the_grace() {
        let (ctx, sinks, media, _packets, _events) =
            call_context("telephony-grace", TelephonyConfig::default()).await;
        let plugin = TelephonyPlugin::new();
        plugin.handle(&ctx, talking()).await.unwrap();
        plugin.on_disconnected(&ctx).await;

        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(sinks.state.lock().await.muted, "the grace period has not elapsed yet");

        tokio::time::advance(CALL_GRACE).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }

        assert_eq!(&*media.calls.lock().await, &["pause", "resume Spotify"]);
        let state = sinks.state.lock().await;
        assert!(!state.muted, "a phone that never came back must not leave the desktop muted");
        assert!(!state.microphone_muted);
        assert!(plugin.calls.lock().await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_flapping_link_does_not_hold_a_finished_call_forever() {
        // The phone reconnects faster than CALL_GRACE, which restarts the hold
        // before it can expire. A cancel sent while the link was down used to
        // leave the desktop muted for as long as the flapping lasted.
        let (ctx, sinks, media, _packets, _events) =
            call_context("telephony-flap", TelephonyConfig::default()).await;
        let plugin = TelephonyPlugin::new();
        plugin.handle(&ctx, talking()).await.unwrap();

        let mut elapsed = Duration::ZERO;
        while elapsed <= CALL_HOLD_LIMIT {
            plugin.on_disconnected(&ctx).await;
            // Let the hold timers start before the clock moves.
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            tokio::time::advance(Duration::from_secs(30)).await;
            plugin.on_connected(&ctx).await.unwrap();
            tokio::time::advance(Duration::from_secs(30)).await;
            elapsed += Duration::from_secs(60);
        }
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }

        assert!(plugin.calls.lock().await.is_empty(), "a call must not outlive the hold limit");
        let state = sinks.state.lock().await;
        assert!(!state.muted, "a call held across a flapping link must still be restored");
        assert!(!state.microphone_muted);
        drop(state);
        let calls = media.calls.lock().await.clone();
        assert!(
            calls.last().is_some_and(|call| call == "resume Spotify"),
            "the ended call must resume playback: {calls:?}"
        );
    }

    #[tokio::test]
    async fn unpairing_mid_call_restores_the_desktop() {
        let (ctx, sinks, media, _packets, _events) =
            call_context("telephony-unpair", TelephonyConfig::default()).await;
        let plugin = TelephonyPlugin::new();
        plugin.handle(&ctx, talking()).await.unwrap();

        plugin.on_unpaired(&ctx).await;

        assert_eq!(&*media.calls.lock().await, &["pause", "resume Spotify"]);
        let state = sinks.state.lock().await;
        assert!(!state.muted, "unpairing must not leave the speakers muted");
        assert!(!state.microphone_muted, "unpairing must not leave the microphone muted");
    }

    #[tokio::test]
    async fn configured_actions_replace_the_defaults() {
        let config = TelephonyConfig {
            ringing_volume: VolumeAction::Nothing,
            ringing_pause: true,
            talking_volume: VolumeAction::Nothing,
            talking_microphone: false,
            talking_pause: false,
        };
        let (ctx, sinks, media, _packets, _events) = call_context("telephony-config", config).await;
        let plugin = TelephonyPlugin::new();

        plugin.handle(&ctx, ringing()).await.unwrap();
        assert_eq!(&*media.calls.lock().await, &["pause"], "ringing-pause pauses on ring");
        assert_eq!(sinks.state.lock().await.volume, 60, "ringing-volume nothing keeps the level");

        plugin.handle(&ctx, cancel("ringing")).await.unwrap();
        assert_eq!(&*media.calls.lock().await, &["pause", "resume Spotify"]);

        plugin.handle(&ctx, talking()).await.unwrap();
        assert_eq!(
            &*media.calls.lock().await,
            &["pause", "resume Spotify"],
            "talking-pause is off"
        );
        let state = sinks.state.lock().await;
        assert!(!state.muted, "talking-volume nothing must not mute");
        assert!(!state.microphone_muted, "talking-microphone off must not mute the mic");
    }

    #[tokio::test]
    async fn a_volume_already_quiet_is_left_alone() {
        let (ctx, sinks, _media, _packets, _events) =
            call_context("telephony-quiet", TelephonyConfig::default()).await;
        sinks.state.lock().await.volume = 10;

        TelephonyPlugin::new().handle(&ctx, ringing()).await.unwrap();

        assert_eq!(sinks.state.lock().await.volume, 10);
        assert!(!sinks.state.lock().await.calls.contains(&"set-default-volume 15".to_string()));
    }

    #[tokio::test]
    async fn a_user_muted_speaker_is_not_unmuted_after_the_call() {
        let (ctx, sinks, _media, _packets, _events) =
            call_context("telephony-user-muted", TelephonyConfig::default()).await;
        sinks.state.lock().await.muted = true;

        let plugin = TelephonyPlugin::new();
        plugin.handle(&ctx, talking()).await.unwrap();
        plugin.handle(&ctx, cancel("talking")).await.unwrap();

        assert!(sinks.state.lock().await.muted, "the user's own mute must survive the call");
    }

    #[tokio::test]
    async fn requests_are_sent_on_connect() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("telephony-connect").await;
        TelephonyPlugin::new().on_connected(&ctx).await.unwrap();
        assert_eq!(packets.recv().await.unwrap().packet_type, "kdeconnect.telephony.request");
    }

    #[tokio::test]
    async fn a_string_cancel_packet_restores_the_desktop() {
        // Some phones write `isCancel` as the string `"true"` instead of a
        // boolean. Missing it leaves the desktop muted long after the call.
        let (ctx, sinks, media, _packets, _events) =
            call_context("telephony-string-cancel", TelephonyConfig::default()).await;
        let plugin = TelephonyPlugin::new();
        plugin.handle(&ctx, talking()).await.unwrap();

        let mut packet = Packet::new("kdeconnect.telephony");
        packet.set("event", serde_json::json!("talking"));
        packet.set("phoneNumber", serde_json::json!("+15550001"));
        packet.set("contactName", serde_json::json!("Alice"));
        packet.set("isCancel", serde_json::json!("true"));

        plugin.handle(&ctx, packet).await.unwrap();

        let state = sinks.state.lock().await;
        assert!(!state.muted, "a string cancel must unmute the speakers");
        assert!(!state.microphone_muted, "a string cancel must unmute the microphone");
        drop(state);
        assert_eq!(&*media.calls.lock().await, &["pause", "resume Spotify"]);
    }

    #[test]
    fn missed_calls_and_messages_do_not_get_a_second_notification() {
        // The phone mirrors the application's missed-call and message
        // notifications itself; those are the copies the user should see.
        assert!(raises_notification(TelephonyEvent::Ringing));
        assert!(raises_notification(TelephonyEvent::Talking));
        assert!(!raises_notification(TelephonyEvent::MissedCall));
        assert!(!raises_notification(TelephonyEvent::Sms));
        assert!(!raises_notification(TelephonyEvent::Unknown));
    }

    #[test]
    fn call_notifications_use_the_call_shape() {
        assert_eq!(
            call_notification(TelephonyEvent::Ringing, "Alice"),
            ("Alice", "Incoming call", 2, true),
            "ringing is urgent and offers Mute"
        );
        assert_eq!(
            call_notification(TelephonyEvent::Talking, "Alice"),
            ("Alice", "Ongoing call", 1, false),
            "a connected call is normal and has no button"
        );
    }
}
