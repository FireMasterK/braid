//! Wire fixtures pinned to the packet shapes peers actually send.
//!
//! Every fixture is a literal packet shaped the way a real KDE Connect peer
//! sends it. They exist so a change to a body type cannot silently break a peer.

use braid_proto::*;

/// Parse a fixture, asserting the envelope is well formed.
fn parse(line: &str) -> Packet {
    Packet::parse(line.as_bytes()).unwrap_or_else(|e| panic!("{line}\n  failed to parse: {e}"))
}

/// Decode a fixture's body into `T`.
fn body<T: serde::de::DeserializeOwned>(line: &str) -> T {
    let packet = parse(line);
    serde_json::from_value(serde_json::Value::Object(packet.body))
        .unwrap_or_else(|e| panic!("{line}\n  body decode failed: {e}"))
}

#[test]
fn identity_from_the_lan_broadcast() {
    let packet = parse(
        r#"{"id":0,"type":"kdeconnect.identity","body":{"deviceId":"9d5b2f1338c94a95ac5eefc0ad2b9d91","deviceName":"pixel-8","deviceType":"phone","protocolVersion":8,"incomingCapabilities":["kdeconnect.ping","kdeconnect.share.request"],"outgoingCapabilities":["kdeconnect.ping"],"tcpPort":1716}}"#,
    );

    let identity = Identity::from_packet(&packet).unwrap();
    assert_eq!(identity.device_id, "9d5b2f1338c94a95ac5eefc0ad2b9d91");
    assert_eq!(identity.device_name, "pixel-8");
    assert_eq!(identity.device_type.as_str(), "phone");
    assert_eq!(identity.protocol_version, 8);
    assert_eq!(identity.tcp_port, Some(1716));
    assert!(identity.supports("kdeconnect.share.request"));
    assert!(!identity.supports("kdeconnect.sms.messages"));
}

#[test]
fn identity_without_a_tcp_port_is_still_valid() {
    // This is the shape of the UDP broadcast, before the TCP port is known.
    let packet = parse(
        r#"{"id":0,"type":"kdeconnect.identity","body":{"deviceId":"9d5b2f1338c94a95ac5eefc0ad2b9d91","deviceName":"pixel-8","deviceType":"phone","protocolVersion":8}}"#,
    );
    let identity = Identity::from_packet(&packet).unwrap();
    assert_eq!(identity.tcp_port, None);
    assert!(identity.incoming_capabilities.is_empty());
}

#[test]
fn pairing_request_and_acceptance() {
    let request: Pair =
        body(r#"{"id":1,"type":"kdeconnect.pair","body":{"pair":true,"timestamp":1700000000}}"#);
    assert!(request.pair);
    assert_eq!(request.timestamp, Some(1_700_000_000));

    let unpair: Pair = body(r#"{"id":2,"type":"kdeconnect.pair","body":{"pair":false}}"#);
    assert!(!unpair.pair);
    assert_eq!(unpair.timestamp, None);
}

#[test]
fn ping_with_and_without_a_message() {
    let bare: Ping = body(r#"{"id":3,"type":"kdeconnect.ping","body":{}}"#);
    assert_eq!(bare.message, None);

    let with_message: Ping =
        body(r#"{"id":4,"type":"kdeconnect.ping","body":{"message":"hello"}}"#);
    assert_eq!(with_message.message.as_deref(), Some("hello"));
}

#[test]
fn battery_status_and_request() {
    let status: BatteryStatus = body(
        r#"{"id":5,"type":"kdeconnect.battery","body":{"currentCharge":85,"isCharging":true,"thresholdEvent":0}}"#,
    );
    assert_eq!(status.current_charge, 85);
    assert!(status.is_charging);
    assert_eq!(status.threshold(), ThresholdEvent::None);

    let low: BatteryStatus = body(
        r#"{"id":6,"type":"kdeconnect.battery","body":{"currentCharge":14,"isCharging":false,"thresholdEvent":1}}"#,
    );
    assert_eq!(low.threshold(), ThresholdEvent::Low);

    let request: BatteryRequest =
        body(r#"{"id":7,"type":"kdeconnect.battery.request","body":{"request":true}}"#);
    assert!(request.request);
}

#[test]
fn clipboard_update_and_initial_sync() {
    let update: Clipboard =
        body(r#"{"id":8,"type":"kdeconnect.clipboard","body":{"content":"copied text"}}"#);
    assert_eq!(update.content, "copied text");
    assert_eq!(update.timestamp, None);

    let connect: Clipboard = body(
        r#"{"id":9,"type":"kdeconnect.clipboard.connect","body":{"content":"existing","timestamp":1700000000000}}"#,
    );
    assert_eq!(connect.content, "existing");
    assert!(connect.is_newer_than(1_699_999_999_999));
    assert!(!connect.is_newer_than(1_700_000_000_001));
}

#[test]
fn clipboard_file_declares_a_payload() {
    // The file clipboard type carries `{"filename"}` plus a payload for a
    // copied image or file.
    let packet = parse(
        r#"{"id":10,"type":"kdeconnect.clipboard.file","body":{"filename":"1729684000000.PNG"},"payloadSize":48213,"payloadTransferInfo":{"port":1739}}"#,
    );
    assert!(packet.has_payload());
    assert_eq!(packet.payload_size(), Some(48_213));
    assert_eq!(packet.payload_port(), Some(1739));

    let file: ClipboardFile =
        serde_json::from_value(serde_json::Value::Object(packet.body)).unwrap();
    assert_eq!(file.filename, "1729684000000.PNG");
    assert_eq!(file.safe_filename().as_deref(), Some("1729684000000.PNG"));
}

#[test]
fn clipboard_file_without_a_payload_is_rejected_by_the_receiver() {
    let packet =
        parse(r#"{"id":11,"type":"kdeconnect.clipboard.file","body":{"filename":"photo.jpg"}}"#);
    assert!(!packet.has_payload());
    assert_eq!(packet.payload_size(), None);
}

#[test]
fn incoming_file_share_declares_a_payload() {
    let packet = parse(
        r#"{"id":10,"type":"kdeconnect.share.request","body":{"filename":"holiday.jpg","payloadHash":"d2d2d2"},"payloadSize":4096,"payloadTransferInfo":{"port":1739}}"#,
    );
    assert!(packet.has_payload());
    assert_eq!(packet.payload_size(), Some(4096));
    assert_eq!(packet.payload_port(), Some(1739));

    let share: Share = serde_json::from_value(serde_json::Value::Object(packet.body)).unwrap();
    assert_eq!(share.kind(), ShareKind::File);
    assert_eq!(share.safe_filename().as_deref(), Some("holiday.jpg"));
    assert_eq!(share.payload_hash.as_deref(), Some("d2d2d2"));
}

#[test]
fn text_and_url_shares() {
    let text: Share =
        body(r#"{"id":11,"type":"kdeconnect.share.request","body":{"text":"a note"}}"#);
    assert_eq!(text.kind(), ShareKind::Text);

    let url: Share =
        body(r#"{"id":12,"type":"kdeconnect.share.request","body":{"url":"https://example.org"}}"#);
    assert_eq!(url.kind(), ShareKind::Url);
    assert_eq!(url.url.as_deref(), Some("https://example.org"));
}

#[test]
fn mirrored_notification_with_actions_and_reply() {
    let notification: Notification = body(
        r#"{"id":13,"type":"kdeconnect.notification","body":{"id":"0|com.signal|1|null|10001","appName":"Signal","title":"Alice","text":"see you at 6","isClearable":true,"ticker":"Alice: see you at 6","time":"1700000000000","requestReplyId":"reply-1","repliable":true,"actions":[{"key":"reply","title":"Reply"},{"key":"mute","title":"Mute"}]}}"#,
    );
    assert_eq!(notification.app_name.as_deref(), Some("Signal"));
    assert_eq!(notification.display_body(), "Alice: see you at 6");
    assert!(notification.is_repliable());
    assert!(!notification.is_cancellation());
    let actions = notification.actions.as_ref().unwrap();
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0].key(), "reply");
    assert_eq!(actions[1].title(), "Mute");
}

#[test]
fn notification_cancellation_and_requests() {
    let cancel: Notification = body(
        r#"{"id":14,"type":"kdeconnect.notification","body":{"id":"0|com.signal|1|null|10001","isCancel":true}}"#,
    );
    assert!(cancel.is_cancellation());

    let request: NotificationRequest =
        body(r#"{"id":15,"type":"kdeconnect.notification.request","body":{"request":true}}"#);
    assert_eq!(request.request, Some(true));

    let dismiss: NotificationRequest = body(
        r#"{"id":16,"type":"kdeconnect.notification.request","body":{"cancel":"0|com.signal|1|null|10001"}}"#,
    );
    assert_eq!(dismiss.cancel.as_deref(), Some("0|com.signal|1|null|10001"));

    let reply: NotificationReply = body(
        r#"{"id":17,"type":"kdeconnect.notification.reply","body":{"requestReplyId":"reply-1","message":"on my way"}}"#,
    );
    assert_eq!(reply.message, "on my way");

    let action: NotificationActionInvoke = body(
        r#"{"id":18,"type":"kdeconnect.notification.action","body":{"key":"reply","id":"0|com.signal|1|null|10001","isCancel":true}}"#,
    );
    assert_eq!(action.key, "reply");
}

#[test]
fn media_player_updates_and_controls() {
    let list: MprisState =
        body(r#"{"id":19,"type":"kdeconnect.mpris","body":{"playerList":["Plex","Firefox"]}}"#);
    assert_eq!(list.player_list.as_deref(), Some(&["Plex".to_string(), "Firefox".to_string()][..]));

    let update: MprisState = body(
        r#"{"id":20,"type":"kdeconnect.mpris","body":{"player":"Plex","title":"Song","artist":"Band","album":"Record","isPlaying":true,"pos":42,"length":210,"volume":80,"canPlay":true,"canPause":true,"canGoNext":true,"canGoPrevious":true,"canSeek":true,"albumArtUrl":"https://example.org/art.jpg"}}"#,
    );
    assert_eq!(update.track(), "Band - Song");
    assert_eq!(update.pos, Some(42));
    assert_eq!(update.volume, Some(80));

    let request: MprisRequest = body(
        r#"{"id":21,"type":"kdeconnect.mpris.request","body":{"player":"Plex","requestNowPlaying":true,"requestVolume":true}}"#,
    );
    assert_eq!(request.player, "Plex");
    assert_eq!(request.request_now_playing, Some(true));

    let action: MprisRequest = body(
        r#"{"id":22,"type":"kdeconnect.mpris.request","body":{"player":"Plex","action":"PlayPause"}}"#,
    );
    assert_eq!(action.parsed_action(), Some(MprisAction::PlayPause));

    let seek: MprisRequest = body(
        r#"{"id":23,"type":"kdeconnect.mpris.request","body":{"player":"Plex","Seek":1000000,"SetPosition":12}}"#,
    );
    assert_eq!(seek.seek, Some(1_000_000));
    assert_eq!(seek.set_position, Some(12));
}

#[test]
fn media_album_art_payloads() {
    // The player list says whether payloads are available at all.
    let list: MprisState = body(
        r#"{"id":24,"type":"kdeconnect.mpris","body":{"playerList":["Plex"],"supportAlbumArtPayload":true}}"#,
    );
    assert_eq!(list.support_album_art_payload, Some(true));

    // A phone names its own artwork with an opaque `kdeconnect://` URI and
    // answers a request with `transferringAlbumArt` plus a payload.
    let request: MprisRequest = body(
        r#"{"id":25,"type":"kdeconnect.mpris.request","body":{"player":"Plex","albumArtUrl":"kdeconnect://art/5f2e"}}"#,
    );
    assert_eq!(request.album_art_url.as_deref(), Some("kdeconnect://art/5f2e"));
    assert_ne!(request.request_album_art, Some(true), "the URL alone is the request");

    let transfer = parse(
        r#"{"id":26,"type":"kdeconnect.mpris","body":{"player":"Plex","albumArtUrl":"kdeconnect://art/5f2e","transferringAlbumArt":true},"payloadSize":2048,"payloadTransferInfo":{"port":1739}}"#,
    );
    assert_eq!(transfer.payload_size(), Some(2048));
    assert_eq!(transfer.payload_port(), Some(1739));
    let art: MprisState = serde_json::from_value(serde_json::Value::Object(transfer.body)).unwrap();
    assert!(art.is_album_art_transfer());
    assert_eq!(art.player.as_deref(), Some("Plex"));
    assert_eq!(art.album_art_url.as_deref(), Some("kdeconnect://art/5f2e"));
}

#[test]
fn system_volume_sinks() {
    // Raw volume plus `maxVolume` (PulseAudio's PA_VOLUME_NORM is 65536),
    // never a 0-100 percentage.
    let sink: SystemVolume = body(
        r#"{"id":24,"type":"kdeconnect.systemvolume","body":{"name":"sink-0","description":"Speakers","volume":39321,"maxVolume":65536,"muted":false,"enabled":true}}"#,
    );
    assert_eq!(sink.name.as_deref(), Some("sink-0"));
    assert_eq!(sink.volume, Some(39_321));
    assert_eq!(sink.max_volume, Some(SYSTEM_VOLUME_MAX));
    assert_eq!(raw_to_percent(39_321, SYSTEM_VOLUME_MAX), 60);

    let list: SystemVolumeList = body(
        r#"{"id":25,"type":"kdeconnect.systemvolume","body":{"sinkList":[{"name":"sink-0","description":"Speakers","volume":39321,"maxVolume":65536,"muted":false,"enabled":true},{"name":"sink-1","description":"Headphones","volume":0,"maxVolume":65536,"muted":true,"enabled":false}]}}"#,
    );
    assert_eq!(list.sink_list.len(), 2);
    assert_eq!(list.sink_list[1].description.as_deref(), Some("Headphones"));
    assert_eq!(list.sink_list[1].muted, Some(true));
    assert_eq!(list.sink_list[1].enabled, Some(false));

    let change: SystemVolume =
        body(r#"{"id":26,"type":"kdeconnect.systemvolume","body":{"name":"sink-0","muted":true}}"#);
    assert_eq!(change.muted, Some(true));
    assert_eq!(change.volume, None);

    let request: SystemVolumeRequest =
        body(r#"{"id":27,"type":"kdeconnect.systemvolume.request","body":{"requestSinks":true}}"#);
    assert_eq!(request.request_sinks, Some(true));
    assert_eq!(request.name, None);

    // A control request must not be misread as a list request.
    let control: SystemVolumeRequest = body(
        r#"{"id":28,"type":"kdeconnect.systemvolume.request","body":{"name":"sink-0","volume":32768,"muted":false}}"#,
    );
    assert_eq!(control.request_sinks, None);
    assert_eq!(control.name.as_deref(), Some("sink-0"));
    assert_eq!(control.volume, Some(32_768));
    assert_eq!(control.muted, Some(false));
}

#[test]
fn remote_input_events() {
    let movement: MousepadRequest =
        body(r#"{"id":27,"type":"kdeconnect.mousepad.request","body":{"dx":0.3125,"dy":-0.0625}}"#);
    assert!(movement.is_movement());

    let scroll: MousepadRequest = body(
        r#"{"id":28,"type":"kdeconnect.mousepad.request","body":{"scroll":true,"dx":0,"dy":1}}"#,
    );
    assert_eq!(scroll.scroll, Some(true));

    let click: MousepadRequest =
        body(r#"{"id":29,"type":"kdeconnect.mousepad.request","body":{"singleclick":true}}"#);
    assert_eq!(click.singleclick, Some(true));

    let keys: MousepadRequest = body(
        r#"{"id":30,"type":"kdeconnect.mousepad.request","body":{"key":"a","shift":true,"ctrl":false,"alt":false,"superKey":false}}"#,
    );
    assert_eq!(keys.key.as_deref(), Some("a"));
    assert!(keys.has_modifiers());

    let special: MousepadRequest =
        body(r#"{"id":31,"type":"kdeconnect.mousepad.request","body":{"specialKey":22}}"#);
    assert_eq!(special.special_key, Some(22));

    let echo: MousepadRequest =
        body(r#"{"id":32,"type":"kdeconnect.mousepad.echo","body":{"key":"b"}}"#);
    assert_eq!(echo.key.as_deref(), Some("b"));

    let state: MousepadKeyboardState =
        body(r#"{"id":33,"type":"kdeconnect.mousepad.keyboardstate","body":{"state":true}}"#);
    assert!(state.state);
}

#[test]
fn presenter_events() {
    let movement: Presenter =
        body(r#"{"id":34,"type":"kdeconnect.presenter","body":{"dx":0.05,"dy":-0.02}}"#);
    assert!(!movement.is_stop());

    let stop: Presenter = body(r#"{"id":35,"type":"kdeconnect.presenter","body":{"stop":true}}"#);
    assert!(stop.is_stop());
}

#[test]
fn mms_and_contact_responses() {
    let messages: SmsMessages = body(
        r#"{"id":36,"type":"kdeconnect.sms.messages","body":{"version":2,"conversation_id":12,"messages":[{"body":"hi there","address":"+15551234","date":1700000000000,"type":1,"read":true,"thread_id":12,"event":"TEXT_MESSAGE","sub_id":1},{"body":"on my way","address":"+15551234","date":1700000001000,"type":2,"read":true,"thread_id":12,"event":"TEXT_MESSAGE","attachments":[{"part_id":0,"mime_type":"image/jpeg","unique_identifier":"abc"}]}]}}"#,
    );
    assert_eq!(messages.messages.len(), 2);
    assert_eq!(messages.conversation_id, Some(12));
    assert!(messages.messages[0].is_incoming());
    assert!(!messages.messages[1].is_incoming());
    assert_eq!(messages.messages[1].primary_address(), Some("+15551234"));
    assert_eq!(
        messages.messages[1].attachments.as_ref().unwrap()[0].mime_type.as_deref(),
        Some("image/jpeg")
    );

    let uids: ContactsResponseUidsTimestamps = body(
        r#"{"id":37,"type":"kdeconnect.contacts.response_uids_timestamps","body":{"uids":["1","2"],"1":1700000000,"2":1700000001}}"#,
    );
    assert_eq!(uids.uids, vec!["1", "2"]);
    assert_eq!(uids.timestamp("2"), Some(1_700_000_001));

    let vcards: ContactsResponseVcards = body(
        r#"{"id":38,"type":"kdeconnect.contacts.response_vcards","body":{"uids":["1"],"vcards":["QkVHSU46VkNBUkQ="]}}"#,
    );
    assert_eq!(vcards.pairs().count(), 1);
}

#[test]
fn telephony_call_events() {
    let ringing: Telephony = body(
        r#"{"id":39,"type":"kdeconnect.telephony","body":{"event":"ringing","phoneNumber":"+15551234","contactName":"Alice"}}"#,
    );
    assert_eq!(ringing.kind(), TelephonyEvent::Ringing);
    assert_eq!(ringing.notification_id(), "ringing|Alice");

    let ended: Telephony = body(
        r#"{"id":40,"type":"kdeconnect.telephony","body":{"event":"ringing","isCancel":true,"phoneNumber":"+15551234","contactName":"Alice"}}"#,
    );
    assert!(ended.is_cancellation());

    // request_mute is sent with an empty body.
    let mute = parse(r#"{"id":41,"type":"kdeconnect.telephony.request_mute","body":{}}"#);
    assert!(mute.body.is_empty());
}

#[test]
fn sftp_mount_and_commands() {
    let mount: Sftp = body(
        r#"{"id":42,"type":"kdeconnect.sftp","body":{"port":1739,"user":"kdeconnect","password":"secret","path":"/sdcard","ip":"10.0.0.5"}}"#,
    );
    assert_eq!(mount.uri("192.168.0.2"), "sftp://kdeconnect@10.0.0.5:1739/sdcard");

    let shared: Sftp = body(
        r#"{"id":42,"type":"kdeconnect.sftp","body":{"port":1739,"user":"kdeconnect","path":"/storage/emulated/0","multiPaths":["/storage/emulated/0","/storage/0000-0000"],"pathNames":["All files","SD Card"]}}"#,
    );
    assert_eq!(shared.multi_paths, ["/storage/emulated/0", "/storage/0000-0000"]);
    assert_eq!(shared.path_names, ["All files", "SD Card"]);
    assert_eq!(shared.uri_for("192.168.0.2", "/"), "sftp://kdeconnect@192.168.0.2:1739/");

    let error: Sftp =
        body(r#"{"id":43,"type":"kdeconnect.sftp","body":{"errorMessage":"Not supported"}}"#);
    assert!(error.is_error());

    let request: SftpRequest =
        body(r#"{"id":44,"type":"kdeconnect.sftp.request","body":{"startBrowsing":true}}"#);
    assert_eq!(request.start_browsing, Some(true));

    let commands: RunCommandList = body(
        r#"{"id":45,"type":"kdeconnect.runcommand","body":{"commandList":"{\"lock\":{\"name\":\"Lock\",\"command\":\"loginctl lock-session\"}}"}}"#,
    );
    assert_eq!(commands.command_list.entries()["lock"].command, "loginctl lock-session");

    let run: RunCommandRequest =
        body(r#"{"id":46,"type":"kdeconnect.runcommand.request","body":{"key":"lock"}}"#);
    assert_eq!(run.key.as_deref(), Some("lock"));

    let list: RunCommandRequest = body(
        r#"{"id":47,"type":"kdeconnect.runcommand.request","body":{"requestCommandList":true}}"#,
    );
    assert_eq!(list.request_command_list, Some(true));
}

#[test]
fn connectivity_and_find_my_phone() {
    let report: ConnectivityReport = body(
        r#"{"id":48,"type":"kdeconnect.connectivity_report","body":{"signalStrengths":{"0":{"name":"Carrier","networkType":"LTE","signalStrength":75}}}}"#,
    );
    assert_eq!(report.primary().unwrap().network_type.as_deref(), Some("LTE"));

    let request = parse(r#"{"id":49,"type":"kdeconnect.connectivity_report.request","body":{}}"#);
    assert!(request.body.is_empty());

    let ring = parse(r#"{"id":50,"type":"kdeconnect.findmyphone.request","body":{}}"#);
    assert!(ring.body.is_empty());
}

#[test]
fn unknown_packet_types_survive_parsing() {
    // A peer may implement a plugin braid does not know about. The envelope
    // must still round trip so the packet can be logged and ignored.
    let packet = parse(
        r#"{"id":51,"type":"kdeconnect.something.new","body":{"anything":[1,2,3]},"payloadSize":1,"payloadTransferInfo":{"port":1740}}"#,
    );
    assert_eq!(packet.type_(), "kdeconnect.something.new");
    assert_eq!(packet.payload_port(), Some(1740));
    assert!(!Capability::ALL.iter().any(|c| c.as_str() == packet.type_()));
}

#[test]
fn every_capability_has_a_parseable_representative_packet() {
    // Guards against typos in `Capability::as_str`.
    for capability in Capability::ALL {
        let name = capability.as_str();
        assert!(name.starts_with("kdeconnect."), "{name}");
        let line = format!(r#"{{"id":1,"type":"{name}","body":{{}}}}"#);
        let packet = parse(&line);
        assert_eq!(packet.type_(), name);
        assert_eq!(Capability::from_str_opt(name), Some(*capability));
    }
}
