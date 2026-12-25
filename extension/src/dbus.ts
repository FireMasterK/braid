// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: Braid Developers

//! The session bus client for the braid daemon.
//!
//! The daemon exports an `org.freedesktop.DBus.ObjectManager` at `/dev/braid`
//! and one `dev.braid.Device1` object per device under `/dev/braid/device/`.
//! This module mirrors that tree into `Device` objects and keeps them in sync
//! through `InterfacesAdded`/`InterfacesRemoved` and per-interface
//! `Gio.DBusProxy` property notifications. The extension never talks to the
//! configuration files — every mutation goes over D-Bus, so the daemon stays
//! the only writer.

import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';

import type {Dict} from './utils';
import {
    BUS_NAME,
    DAEMON_INTERFACE,
    DAEMON_PATH,
    DEVICE_INTERFACE,
    OBJECT_MANAGER_INTERFACE,
    PROPERTIES_INTERFACE,
    PluginInterface,
    ROOT_PATH,
    deviceIdFromPath,
    deviceIconName,
    unpack,
    unpackDict,
} from './utils';

/** One object's interfaces, each with its properties. */
export type InterfaceProps = Record<string, Dict>;

/** The reply to `GetManagedObjects`, keyed by path then by interface. */
export type ManagedObjects = Record<string, InterfaceProps>;

/** The signals `Device` emits. */
interface DeviceSignals extends GObject.SignalSignatures {
    'changed': () => void;
    'signal': (iface: string, name: string, params: GLib.Variant) => void;
}

/** The signals `BraidClient` emits. */
interface ClientSignals extends GObject.SignalSignatures {
    'changed': () => void;
    'daemon-changed': () => void;
    'device-added': (id: string) => void;
    'device-removed': (id: string) => void;
    'device-changed': (id: string) => void;
    'device-signal': (id: string, iface: string, name: string, params: GLib.Variant) => void;
}

/** The daemon's view of a device's pairing state. */
export type PairState = 'unpaired' | 'requested' | 'incoming' | 'paired';

/** One of the phone's audio outputs. */
export interface Sink {
    name?: string;
    description?: string;
    volume?: number;
    muted?: boolean;
    enabled?: boolean;
}

/** A folder the phone shared, as `[name, local path]`. */
export type SftpFolder = [string, string];

/** Commands the phone offers, as `{key: label}`. */
export type Commands = Record<string, string>;

/** The subset of a property cache a caller asks for when it needs a fallback. */
type PropertyMap = Map<string, unknown>;

/**
 * One remote device.
 *
 * Properties are read from the proxy cache when a proxy exists, and from the
 * `GetManagedObjects` reply otherwise, so a device is usable the moment it
 * appears on the bus.
 */
export const Device = GObject.registerClass({
    GTypeName: 'BraidDevice',
    Signals: {
        'changed': {},
        'signal': {
            param_types: [
                GObject.TYPE_STRING,
                GObject.TYPE_STRING,
                GLib.Variant.$gtype,
            ],
        },
    },
}, class Device extends GObject.Object {
    declare connect: GObject.SignalMethods<this, DeviceSignals>['connect'];
    declare emit: GObject.SignalMethods<this, DeviceSignals>['emit'];

    declare private _path: string;
    declare private _id: string;
    declare private _interfaces: Map<string, PropertyMap>;
    declare private _proxies: Map<string, Gio.DBusProxy>;
    declare private _pending: Map<string, boolean>;
    declare private _destroyed: boolean;

    override _init(path: string, interfaces: InterfaceProps): void {
        super._init();

        this._path = path;
        this._id = deviceIdFromPath(path) ?? path;
        this._interfaces = new Map();
        this._proxies = new Map();
        this._pending = new Map();
        this._destroyed = false;

        for (const [iface, props] of Object.entries(interfaces ?? {}))
            this._interfaces.set(iface, new Map(Object.entries(unpackDict(props))));

        // A proxy per interface, not just for the device: a device that was
        // already exported when the extension started never gets another
        // `InterfacesAdded`, so without these proxies its call and transfer
        // signals would never reach the shell.
        for (const iface of this._interfaces.keys())
            this._ensureProxy(iface);
    }

    /** The device id. */
    get id(): string {
        return this._id;
    }

    /** The D-Bus object path. */
    get path(): string {
        return this._path;
    }

    /** The name the user sees. */
    get name(): string {
        return (this.get(DEVICE_INTERFACE, 'Name') as string | null) ?? this._id;
    }

    /** `phone`, `tablet`, `desktop`, … */
    get type(): string {
        return (this.get(DEVICE_INTERFACE, 'Type') as string | null) ?? 'phone';
    }

    /** A symbolic icon for the device. */
    get iconName(): string {
        return deviceIconName(this.type);
    }

    /** Whether a transport is up. */
    get connected(): boolean {
        return Boolean(this.get(DEVICE_INTERFACE, 'Connected'));
    }

    /** Whether the pair handshake finished. */
    get paired(): boolean {
        return Boolean(this.get(DEVICE_INTERFACE, 'Paired'));
    }

    /** `unpaired`, `requested`, `incoming` or `paired`. */
    get pairState(): PairState {
        return (this.get(DEVICE_INTERFACE, 'PairState') as PairState | null) ?? 'unpaired';
    }

    /** The key both sides show during pairing. */
    get verificationKey(): string {
        return (this.get(DEVICE_INTERFACE, 'VerificationKey') as string | null) ?? '';
    }

    /** Whether the phone asked us to pair and is waiting for an answer. */
    get hasIncomingPairRequest(): boolean {
        return this.pairState === 'incoming';
    }

    /** Enabled plugin ids. */
    get plugins(): string[] {
        return (this.get(DEVICE_INTERFACE, 'Plugins') as string[] | null) ?? [];
    }

    /** Battery percentage, or `-1` when the phone has not reported one. */
    get batteryCharge(): number {
        const charge = this.get(PluginInterface.battery, 'Charge');

        return typeof charge === 'number' ? charge : -1;
    }

    /** Whether the phone is charging. */
    get charging(): boolean {
        return Boolean(this.get(PluginInterface.battery, 'Charging'));
    }

    /**
     * The battery threshold the phone just crossed: `1` low, `2` full, `0`
     * none.
     *
     * The phone only sends the event once per crossing, so it is the right
     * trigger for a notification; the charge level alone would fire again on
     * every reconnect.
     */
    get batteryThresholdEvent(): number {
        const event = this.get(PluginInterface.battery, 'ThresholdEvent');

        return typeof event === 'number' ? event : 0;
    }

    /** The last telephony event (`ringing`, `talking`, `missedCall`, `sms`). */
    get telephonyEvent(): string {
        return (this.get(PluginInterface.telephony, 'Event') as string | null) ?? '';
    }

    /** The phone's mobile network type (`LTE`, `5G`, …), when it reported one. */
    get networkType(): string {
        return (this.get(PluginInterface.connectivity_report, 'NetworkType') as string | null) ?? '';
    }

    /**
     * The phone's cellular signal, in bars (`0`–`4`) or percent.
     *
     * Negative when the phone has not reported its connectivity: the plugin has
     * no property for that, so an empty report is all zeros.
     */
    get signalStrength(): number {
        const strength = this.get(PluginInterface.connectivity_report, 'SignalStrength');

        return typeof strength === 'number' ? strength : -1;
    }

    /** The subscription (SIM) the connectivity report is for. */
    get subscriptionName(): string {
        return (this.get(PluginInterface.connectivity_report, 'SubscriptionName') as string | null) ?? '';
    }

    /** The remote party of the last telephony event, when known. */
    get telephonyDisplayName(): string {
        return (this.get(PluginInterface.telephony, 'DisplayName') as string | null) ?? '';
    }

    /**
     * The number of the remote party.
     *
     * A caller the phone cannot match to a contact has no display name, and
     * showing the number beats showing nothing.
     */
    get telephonyAddress(): string {
        return (this.get(PluginInterface.telephony, 'Address') as string | null) ?? '';
    }

    /**
     * Base64 PNG of the caller's photo, when the phone sent one.
     *
     * Empty for a caller the phone cannot resolve, or for a phone that does
     * not send contact photos at all.
     */
    get telephonyThumbnail(): string {
        return (this.get(PluginInterface.telephony, 'Thumbnail') as string | null) ?? '';
    }

    /** Commands the phone offers, as `{key: label}`. */
    get commands(): Commands {
        return (this.get(PluginInterface.runcommand, 'Commands') as Commands | null) ?? {};
    }

    /** Where an SFTP mount lives, when one is up. */
    get sftpMountPoint(): string {
        return (this.get(PluginInterface.sftp, 'MountPoint') as string | null) ?? '';
    }

    /** The `sftp://` URI of an SFTP mount, when one is up. */
    get sftpUri(): string {
        return (this.get(PluginInterface.sftp, 'Uri') as string | null) ?? '';
    }

    /** Folders the phone shared, as `[name, local path]` pairs. */
    get sftpFolders(): SftpFolder[] {
        return (this.get(PluginInterface.sftp, 'Folders') as SftpFolder[] | null) ?? [];
    }

    /** The phone's audio outputs. */
    get sinks(): Sink[] {
        return (this.get(PluginInterface.systemvolume, 'Sinks') as Sink[] | null) ?? [];
    }

    /**
     * Read one property.
     *
     * The proxy cache wins when there is a proxy, because it is refreshed by
     * the daemon; the snapshot from `GetManagedObjects` fills the gap while a
     * proxy is still being created.
     */
    get(iface: string, property: string, fallback: unknown = null): unknown {
        const proxy = this._proxies.get(iface);

        if (proxy !== undefined) {
            const value = proxy.get_cached_property(property);

            if (value !== null)
                return unpack(value);
        }

        const props = this._interfaces.get(iface);

        return props?.has(property) ? props.get(property) : fallback;
    }

    /** Whether the object exports an interface. */
    hasInterface(iface: string): boolean {
        return this._interfaces.has(iface);
    }

    /** Whether a plugin is enabled on this device. */
    pluginEnabled(plugin: keyof typeof PluginInterface): boolean {
        return this.hasInterface(PluginInterface[plugin]);
    }

    /** Merge an `InterfacesAdded` payload. */
    update(interfaces: InterfaceProps): void {
        for (const [iface, props] of Object.entries(interfaces ?? {})) {
            const existing = this._interfaces.get(iface) ?? new Map();

            for (const [key, value] of Object.entries(unpackDict(props)))
                existing.set(key, value);

            this._interfaces.set(iface, existing);
            this._ensureProxy(iface);
        }

        this.emit('changed');
    }

    /** Drop interfaces after `InterfacesRemoved`. */
    removeInterfaces(ifaces: string[]): void {
        for (const iface of ifaces) {
            this._interfaces.delete(iface);
            this._proxies.get(iface)?.run_dispose();
            this._proxies.delete(iface);
        }

        this.emit('changed');
    }

    /** Call a method on one of the device's interfaces. */
    async invoke(iface: string, method: string, params: GLib.Variant | null = null): Promise<GLib.Variant> {
        const proxy = await this._proxy(iface);

        return new Promise((resolve, reject) => {
            proxy.call(method, params, Gio.DBusCallFlags.NONE, -1, null, (self, result) => {
                try {
                    resolve((self ?? proxy).call_finish(result));
                } catch (error) {
                    reject(error);
                }
            });
        });
    }

    /** Read a property straight from the bus, refreshing the cache. */
    async fetch(iface: string, property: string): Promise<unknown> {
        const reply = await this._callBus(
            PROPERTIES_INTERFACE,
            'Get',
            new GLib.Variant('(ss)', [iface, property]));

        return unpack(reply.get_child_value(0).get_variant());
    }

    /** Ask the device to pair with us. */
    pair(): Promise<GLib.Variant> {
        return this.invoke(DEVICE_INTERFACE, 'Pair');
    }

    /** Forget the pairing. */
    unpair(): Promise<GLib.Variant> {
        return this.invoke(DEVICE_INTERFACE, 'Unpair');
    }

    /** Accept the pending pairing request. */
    acceptPair(): Promise<GLib.Variant> {
        return this.invoke(DEVICE_INTERFACE, 'AcceptPair');
    }

    /** Refuse the pending pairing request. */
    rejectPair(): Promise<GLib.Variant> {
        return this.invoke(DEVICE_INTERFACE, 'RejectPair');
    }

    /** Turn one plugin on or off on this device. */
    setPluginEnabled(plugin: string, enabled: boolean): Promise<GLib.Variant> {
        return this.invoke(
            DEVICE_INTERFACE,
            'SetPluginEnabled',
            new GLib.Variant('(sb)', [plugin, enabled]));
    }

    /** Send a ping message. */
    sendPing(message = ''): Promise<GLib.Variant> {
        return this.invoke(PluginInterface.ping, 'Send', new GLib.Variant('(s)', [message]));
    }

    /** Ring the phone. */
    ring(silent = false): Promise<GLib.Variant> {
        return this.invoke(PluginInterface.findmyphone, 'Ring', new GLib.Variant('(b)', [silent]));
    }

    /** Send file URIs to the phone. */
    shareFiles(uris: string[]): Promise<GLib.Variant> {
        return this.invoke(PluginInterface.share, 'ShareFiles', new GLib.Variant('(as)', [uris]));
    }

    /** Send a URL to the phone. */
    shareUrl(url: string): Promise<GLib.Variant> {
        return this.invoke(PluginInterface.share, 'ShareUrl', new GLib.Variant('(s)', [url]));
    }

    /** Send text to the phone's clipboard. */
    sendClipboard(content: string): Promise<GLib.Variant> {
        return this.invoke(
            PluginInterface.clipboard,
            'SendClipboard',
            new GLib.Variant('(s)', [content]));
    }

    /** Mount the phone's filesystem over SSHFS. */
    mountSftp(): Promise<GLib.Variant> {
        return this.invoke(PluginInterface.sftp, 'Mount');
    }

    /** Unmount the phone's filesystem. */
    unmountSftp(): Promise<GLib.Variant> {
        return this.invoke(PluginInterface.sftp, 'Unmount');
    }

    /** Ask the phone for its list of commands. */
    requestCommands(): Promise<GLib.Variant> {
        return this.invoke(PluginInterface.runcommand, 'RequestCommands');
    }

    /** Ask the phone for its audio outputs. */
    requestSinks(): Promise<GLib.Variant> {
        return this.invoke(PluginInterface.systemvolume, 'RequestSinks');
    }

    /** Set one phone audio output's volume, as 0-100. */
    setSinkVolume(name: string, volume: number): Promise<GLib.Variant> {
        return this.invoke(
            PluginInterface.systemvolume,
            'SetVolume',
            new GLib.Variant('(si)', [name, Math.round(volume)]));
    }

    /** Mute or unmute one phone audio output. */
    setSinkMuted(name: string, muted: boolean): Promise<GLib.Variant> {
        return this.invoke(
            PluginInterface.systemvolume,
            'SetMuted',
            new GLib.Variant('(sb)', [name, muted]));
    }

    /** Make one phone audio output the phone's default. */
    setSinkDefault(name: string): Promise<GLib.Variant> {
        return this.invoke(
            PluginInterface.systemvolume,
            'SetDefault',
            new GLib.Variant('(s)', [name]));
    }

    /** The phone's media players, under the names the controls take. */
    get mediaPlayers(): string[] {
        return (this.get(PluginInterface.mpris, 'Players') as string[] | null) ?? [];
    }

    /** Ask the phone for its media player list. */
    requestPlayers(): Promise<GLib.Variant> {
        return this.invoke(PluginInterface.mpris, 'RequestPlayerList');
    }

    /** A transport action on one phone player: `Play`, `Pause`, `Next`, … */
    controlPlayer(player: string, action: string): Promise<GLib.Variant> {
        return this.invoke(
            PluginInterface.mpris,
            'Control',
            new GLib.Variant('(ss)', [player, action]));
    }

    /** Run one of the phone's commands. */
    runCommand(key: string): Promise<GLib.Variant> {
        return this.invoke(PluginInterface.runcommand, 'Run', new GLib.Variant('(s)', [key]));
    }

    /** Ask for a fresh battery report. */
    requestBattery(): Promise<GLib.Variant> {
        return this.invoke(PluginInterface.battery, 'Request');
    }

    /** Mute the active call or ringtone. */
    muteCall(): Promise<GLib.Variant> {
        return this.invoke(PluginInterface.telephony, 'Mute');
    }

    /** Answer a notification that allows an inline reply. */
    replyNotification(requestReplyId: string, message: string): Promise<GLib.Variant> {
        return this.invoke(
            PluginInterface.notification,
            'Reply',
            new GLib.Variant('(ss)', [requestReplyId, message]));
    }

    /** Press one of a notification's action buttons. */
    invokeNotificationAction(id: string, key: string): Promise<GLib.Variant> {
        return this.invoke(
            PluginInterface.notification,
            'InvokeAction',
            new GLib.Variant('(ss)', [id, key]));
    }

    /** Ask the phone to withdraw a notification the user dismissed here. */
    dismissNotification(id: string): Promise<GLib.Variant> {
        return this.invoke(
            PluginInterface.notification,
            'Close',
            new GLib.Variant('(s)', [id]));
    }

    /** Send a pointer event to the phone as a `kdeconnect.mousepad.request`. */
    sendPointer(event: Record<string, GLib.Variant>): Promise<GLib.Variant> {
        return this.invoke(
            PluginInterface.mousepad,
            'SendPointer',
            new GLib.Variant('(a{sv})', [event]));
    }

    /** Release the proxies held for this device. */
    destroy(): void {
        this._destroyed = true;

        for (const proxy of this._proxies.values())
            proxy.run_dispose();

        this._proxies.clear();
        this.emit('changed');
    }

    private async _proxy(iface: string): Promise<Gio.DBusProxy> {
        const existing = this._proxies.get(iface);

        if (existing !== undefined)
            return existing;

        return new Promise((resolve, reject) => {
            this._createProxy(iface, (proxy, error) => {
                if (proxy === null) {
                    reject(error ?? new Error(`no ${iface} on ${this._path}`));
                    return;
                }

                resolve(proxy);
            });
        });
    }

    private _callBus(iface: string, method: string, params: GLib.Variant): Promise<GLib.Variant> {
        return new Promise((resolve, reject) => {
            Gio.DBus.session.call(
                BUS_NAME,
                this._path,
                iface,
                method,
                params,
                null,
                Gio.DBusCallFlags.NONE,
                -1,
                null,
                (_connection, result) => {
                    try {
                        resolve(Gio.DBus.session.call_finish(result));
                    } catch (error) {
                        reject(error);
                    }
                });
        });
    }

    private _ensureProxy(iface: string): void {
        if (this._destroyed || this._proxies.has(iface) || this._pending.has(iface))
            return;

        this._createProxy(iface, (proxy, error) => {
            if (proxy === null) {
                if (iface !== DEVICE_INTERFACE)
                    log(`braid: no ${iface} on ${this._path}: ${error?.message ?? ''}`);

                return;
            }

            const props = this._interfaces.get(iface) ?? new Map();

            for (const name of proxy.get_cached_property_names() ?? [])
                props.set(name, unpack(proxy.get_cached_property(name)));

            this._interfaces.set(iface, props);
            this.emit('changed');
        });
    }

    private _createProxy(iface: string,
        callback: (proxy: Gio.DBusProxy | null, error: Error | null) => void): void {
        this._pending.set(iface, true);

        Gio.DBusProxy.new(
            Gio.DBus.session,
            Gio.DBusProxyFlags.NONE,
            null,
            BUS_NAME,
            this._path,
            iface,
            null,
            (_source, result) => {
                this._pending.delete(iface);

                if (this._destroyed) {
                    callback(null, new Error('the device is gone'));
                    return;
                }

                let proxy: Gio.DBusProxy;

                try {
                    proxy = Gio.DBusProxy.new_finish(result);
                } catch (error) {
                    callback(null, error as Error);
                    return;
                }

                this._proxies.set(iface, proxy);
                proxy.connect('g-properties-changed', this._onPropertiesChanged.bind(this));
                proxy.connect('g-signal', this._onSignal.bind(this));
                callback(proxy, null);
            });
    }

    private _onPropertiesChanged(proxy: Gio.DBusProxy, changed: GLib.Variant): void {
        const iface = proxy.g_interface_name;
        const props = this._interfaces.get(iface) ?? new Map();

        for (const [key, value] of Object.entries(unpackDict(changed.deepUnpack() as Dict)))
            props.set(key, value);

        this._interfaces.set(iface, props);
        this.emit('changed');
    }

    private _onSignal(proxy: Gio.DBusProxy, _sender: string | null, name: string, params: GLib.Variant): void {
        this.emit('signal', proxy.g_interface_name, name, params);
    }
});

/** The device instances `Device` produces. */
export type Device = InstanceType<typeof Device>;

/**
 * The daemon, its devices and its object tree.
 */
export const BraidClient = GObject.registerClass({
    GTypeName: 'BraidClient',
    Signals: {
        'changed': {},
        'daemon-changed': {},
        'device-added': {param_types: [GObject.TYPE_STRING]},
        'device-removed': {param_types: [GObject.TYPE_STRING]},
        'device-changed': {param_types: [GObject.TYPE_STRING]},
        'device-signal': {
            param_types: [
                GObject.TYPE_STRING,
                GObject.TYPE_STRING,
                GObject.TYPE_STRING,
                GLib.Variant.$gtype,
            ],
        },
    },
}, class BraidClient extends GObject.Object {
    declare connect: GObject.SignalMethods<this, ClientSignals>['connect'];
    declare emit: GObject.SignalMethods<this, ClientSignals>['emit'];

    declare private _devices: Map<string, Device>;
    declare private _daemon: Gio.DBusProxy | null;
    declare private _manager: Gio.DBusProxy | null;
    declare private _daemonProps: Map<string, unknown>;
    declare private _destroyed: boolean;
    declare private _nameId: number;

    override _init(): void {
        super._init();

        this._devices = new Map();
        this._daemon = null;
        this._manager = null;
        this._daemonProps = new Map();
        this._destroyed = false;

        this._nameId = Gio.bus_watch_name(
            Gio.BusType.SESSION,
            BUS_NAME,
            Gio.BusNameWatcherFlags.AUTO_START,
            () => this._onDaemonAppeared(),
            () => this._onDaemonVanished());
    }

    /** The daemon's `dev.braid.Daemon1` proxy, or `null`. */
    get daemon(): Gio.DBusProxy | null {
        return this._daemon;
    }

    /** Whether the daemon owns its bus name. */
    get available(): boolean {
        return this._daemon !== null;
    }

    /** Every known device. */
    get devices(): Device[] {
        return [...this._devices.values()];
    }

    /** How many paired devices have a transport up. */
    get connectedCount(): number {
        return this.devices.filter(device => device.paired && device.connected).length;
    }

    /** Look a device up by id. */
    getDevice(id: string): Device | undefined {
        return this._devices.get(id);
    }

    /** The local device name. */
    get name(): string {
        return (this._daemonProperty('Name') as string | null) ?? '';
    }

    /** Whether we answer discovery broadcasts. */
    get discoverable(): boolean {
        return Boolean(this._daemonProperty('Discoverable'));
    }

    /** Read a daemon property from the proxy cache or the initial snapshot. */
    get(property: string, fallback: unknown = null): unknown {
        return this._daemonProperty(property) ?? fallback;
    }

    /** Rename the local device. */
    setName(name: string): Promise<GLib.Variant> {
        return this._call(DAEMON_PATH, DAEMON_INTERFACE, 'SetName', new GLib.Variant('(s)', [name]));
    }

    /** Write the `Discoverable` property. */
    setDiscoverable(value: boolean): Promise<GLib.Variant> {
        return this._call(
            DAEMON_PATH,
            PROPERTIES_INTERFACE,
            'Set',
            new GLib.Variant('(ssv)', [DAEMON_INTERFACE, 'Discoverable', GLib.Variant.new_boolean(value)]));
    }

    /** Send a discovery broadcast to one `host:port` address. */
    broadcast(address: string): Promise<GLib.Variant> {
        return this._call(
            DAEMON_PATH,
            DAEMON_INTERFACE,
            'Broadcast',
            new GLib.Variant('(s)', [address]));
    }

    /** Ask the bus to start the daemon if it is not running. */
    start(): Promise<void> {
        return new Promise(resolve => {
            Gio.DBus.session.call(
                BUS_NAME,
                DAEMON_PATH,
                'org.freedesktop.DBus.Peer',
                'Ping',
                null,
                null,
                Gio.DBusCallFlags.NONE,
                -1,
                null,
                (_connection, result) => {
                    try {
                        Gio.DBus.session.call_finish(result);
                    } catch (error) {
                        log(`braid: starting the daemon failed: ${(error as Error).message}`);
                    }

                    resolve();
                });
        });
    }

    /** Stop watching the bus and release every proxy. */
    destroy(): void {
        this._destroyed = true;

        if (this._nameId !== 0)
            Gio.bus_unwatch_name(this._nameId);

        this._nameId = 0;
        this._clearDaemon();
        this._clearDevices();
    }

    private _daemonProperty(property: string): unknown {
        const cached = this._daemon?.get_cached_property(property);

        if (cached !== null && cached !== undefined)
            return unpack(cached);

        return this._daemonProps.has(property) ? this._daemonProps.get(property) : null;
    }

    private _call(path: string, iface: string, method: string, params: GLib.Variant): Promise<GLib.Variant> {
        return new Promise((resolve, reject) => {
            Gio.DBus.session.call(
                BUS_NAME,
                path,
                iface,
                method,
                params,
                null,
                Gio.DBusCallFlags.NONE,
                -1,
                null,
                (_connection, result) => {
                    try {
                        resolve(Gio.DBus.session.call_finish(result));
                    } catch (error) {
                        reject(error);
                    }
                });
        });
    }

    private _onDaemonAppeared(): void {
        this._openDaemon();
        this._openObjectManager();
    }

    private _onDaemonVanished(): void {
        this._clearDaemon();
        this._clearDevices();
        this.emit('daemon-changed');
        this.emit('changed');
    }

    private _clearDaemon(): void {
        this._daemon?.run_dispose();
        this._daemon = null;
        this._manager?.run_dispose();
        this._manager = null;
        this._daemonProps.clear();
    }

    private _clearDevices(): void {
        for (const [id, device] of this._devices) {
            device.destroy();
            this.emit('device-removed', id);
        }

        this._devices.clear();
    }

    private _openDaemon(): void {
        Gio.DBusProxy.new(
            Gio.DBus.session,
            Gio.DBusProxyFlags.NONE,
            null,
            BUS_NAME,
            DAEMON_PATH,
            DAEMON_INTERFACE,
            null,
            (_source, result) => {
                if (this._destroyed)
                    return;

                try {
                    this._daemon = Gio.DBusProxy.new_finish(result);
                } catch (error) {
                    log(`braid: no daemon proxy: ${(error as Error).message}`);
                    return;
                }

                this._daemon.connect('g-properties-changed', (_proxy, changed) => {
                    for (const [key, value] of Object.entries(unpackDict(changed.deepUnpack() as Dict)))
                        this._daemonProps.set(key, value);

                    this.emit('daemon-changed');
                    this.emit('changed');
                });

                for (const name of this._daemon.get_cached_property_names() ?? [])
                    this._daemonProps.set(name, unpack(this._daemon.get_cached_property(name)));

                this.emit('daemon-changed');
                this.emit('changed');
            });
    }

    private _openObjectManager(): void {
        Gio.DBusProxy.new(
            Gio.DBus.session,
            Gio.DBusProxyFlags.NONE,
            null,
            BUS_NAME,
            ROOT_PATH,
            OBJECT_MANAGER_INTERFACE,
            null,
            (_source, result) => {
                if (this._destroyed)
                    return;

                try {
                    this._manager = Gio.DBusProxy.new_finish(result);
                } catch (error) {
                    log(`braid: no object manager: ${(error as Error).message}`);
                    return;
                }

                const manager = this._manager;

                manager.connect('g-signal', this._onManagerSignal.bind(this));
                manager.call(
                    'GetManagedObjects',
                    null,
                    Gio.DBusCallFlags.NONE,
                    -1,
                    null,
                    (_manager, reply) => {
                        if (this._destroyed)
                            return;

                        try {
                            const [objects] = manager.call_finish(reply).deepUnpack() as [ManagedObjects];
                            this._applyManagedObjects(objects);
                        } catch (error) {
                            log(`braid: GetManagedObjects failed: ${(error as Error).message}`);
                        }
                    });
            });
    }

    private _applyManagedObjects(objects: ManagedObjects): void {
        for (const [path, interfaces] of Object.entries(objects ?? {})) {
            if (path === ROOT_PATH)
                continue;

            if (path === DAEMON_PATH) {
                this._mergeDaemonProps(interfaces[DAEMON_INTERFACE]);
                continue;
            }

            if (deviceIdFromPath(path) !== null)
                this._addDevice(path, interfaces);
        }

        this.emit('changed');
    }

    private _mergeDaemonProps(props: Dict | undefined): void {
        const values = unpackDict(props);

        if (Object.keys(values).length === 0)
            return;

        for (const [key, value] of Object.entries(values))
            this._daemonProps.set(key, value);

        this.emit('daemon-changed');
    }

    private _onManagerSignal(_proxy: Gio.DBusProxy, _sender: string | null, name: string, params: GLib.Variant): void {
        if (name === 'InterfacesAdded') {
            const [path, interfaces] = params.deepUnpack() as [string, ManagedObjects[string]];

            if (path === DAEMON_PATH) {
                this._mergeDaemonProps(interfaces[DAEMON_INTERFACE]);
            } else if (deviceIdFromPath(path) !== null) {
                this._addDevice(path, interfaces);
            }

            this.emit('changed');
            return;
        }

        if (name === 'InterfacesRemoved') {
            const [path, ifaces] = params.deepUnpack() as [string, string[]];

            if (path === DAEMON_PATH) {
                this._daemonProps.clear();
                this.emit('daemon-changed');
            } else {
                const id = deviceIdFromPath(path);
                const device = id === null ? undefined : this._devices.get(id);

                if (device !== undefined) {
                    if (ifaces.includes(DEVICE_INTERFACE))
                        this._removeDevice(device.id);
                    else
                        device.removeInterfaces(ifaces);
                }
            }

            this.emit('changed');
        }
    }

    private _addDevice(path: string, interfaces: ManagedObjects[string]): void {
        const id = deviceIdFromPath(path);

        if (id === null)
            return;

        const existing = this._devices.get(id);

        if (existing !== undefined) {
            existing.update(interfaces);
            return;
        }

        const device = new Device(path, interfaces);

        device.connect('changed', () => {
            this.emit('device-changed', id);
            this.emit('changed');
        });
        device.connect('signal', (_device, iface, signalName, signalParams) => {
            this.emit('device-signal', id, iface, signalName, signalParams);
        });

        this._devices.set(id, device);
        this.emit('device-added', id);
    }

    private _removeDevice(id: string): void {
        const device = this._devices.get(id);

        if (device === undefined)
            return;

        device.destroy();
        this._devices.delete(id);
        this.emit('device-removed', id);
    }
});

/** The client instances `BraidClient` produces. */
export type BraidClient = InstanceType<typeof BraidClient>;
