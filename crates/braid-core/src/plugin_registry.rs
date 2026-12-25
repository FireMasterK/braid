//! The plugin registry: routing table, capability advertisement and typed
//! access for the daemon.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use anyhow::Result;
use braid_proto::{Capability, Packet};

use crate::config::Config;
use crate::plugin::{Plugin, PluginContext, PluginMetadata};

/// All enabled plugins, plus the routing table from packet type to plugin.
#[derive(Debug, Default)]
pub struct PluginRegistry {
    plugins: Vec<Arc<dyn Plugin>>,
    typed: HashMap<&'static str, Arc<dyn Any + Send + Sync>>,
    routes: HashMap<String, Vec<usize>>,
    /// Plugins switched off while the daemon runs.
    ///
    /// They stay registered so the UI can list them and turn them back on, but
    /// they receive no packets and are left out of the advertised
    /// capabilities.
    disabled: RwLock<HashSet<String>>,
}

impl PluginRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// The registry every daemon starts with, honouring the config's enable
    /// flags.
    pub fn builtin(config: &Config) -> Self {
        let mut registry = Self::new();
        crate::plugins::register_enabled(&mut registry, config);
        registry
    }

    /// Add one plugin.
    pub fn register<P: Plugin + 'static>(&mut self, plugin: P) {
        let plugin: Arc<P> = Arc::new(plugin);
        let index = self.plugins.len();
        let metadata = plugin.metadata();
        for name in metadata.incoming {
            self.routes.entry((*name).to_string()).or_default().push(index);
        }
        self.typed.insert(metadata.id, plugin.clone());
        self.plugins.push(plugin);
    }

    /// Look a plugin up by id and concrete type.
    pub fn get<T: Plugin + 'static>(&self, id: &str) -> Option<Arc<T>> {
        self.typed.get(id)?.clone().downcast::<T>().ok()
    }

    /// Whether a plugin is registered and switched on.
    pub fn is_enabled(&self, id: &str) -> bool {
        self.plugins.iter().any(|plugin| plugin.metadata().id == id)
            && !self.disabled.read().unwrap_or_else(|error| error.into_inner()).contains(id)
    }

    /// Turn a registered plugin on or off while the daemon runs.
    ///
    /// Returns `false` for an unknown id. The change applies to dispatch and
    /// to the capabilities advertised by [`Self::capabilities`]; peers learn
    /// about it when their connection is next established, because the
    /// identity packet carrying capabilities is sent at handshake time.
    pub fn set_enabled(&self, id: &str, enabled: bool) -> bool {
        if !self.plugins.iter().any(|plugin| plugin.metadata().id == id) {
            return false;
        }
        let mut disabled = self.disabled.write().unwrap_or_else(|error| error.into_inner());
        if enabled {
            disabled.remove(id);
        } else {
            disabled.insert(id.to_string());
        }
        true
    }

    /// The id of every registered plugin, including ones switched off.
    pub fn ids(&self) -> Vec<&'static str> {
        self.plugins.iter().map(|plugin| plugin.metadata().id).collect()
    }

    /// The metadata of every registered plugin.
    pub fn metadata(&self) -> Vec<&'static PluginMetadata> {
        self.plugins.iter().map(|plugin| plugin.metadata()).collect()
    }

    /// The incoming and outgoing capability names to advertise.
    pub fn capabilities(&self) -> (Vec<String>, Vec<String>) {
        let mut incoming = Vec::new();
        let mut outgoing = Vec::new();
        for plugin in self.plugins.iter().filter(|plugin| self.is_enabled(plugin.metadata().id)) {
            let metadata = plugin.metadata();
            for name in metadata.incoming {
                push_unique(&mut incoming, name);
            }
            for name in metadata.outgoing {
                push_unique(&mut outgoing, name);
            }
        }

        // Pairing is core, not a plugin, but must be advertised so peers offer
        // their prompt.
        push_unique(&mut incoming, Capability::Pair.as_str());
        push_unique(&mut outgoing, Capability::Pair.as_str());
        (incoming, outgoing)
    }

    /// Route a packet to every plugin that wants it.
    ///
    /// Returns `false` when no enabled plugin claimed the type, which the
    /// manager logs at trace level (peers may advertise capabilities we chose
    /// not to implement).
    pub async fn dispatch(&self, ctx: &PluginContext, packet: Packet) -> Result<bool> {
        let Some(indices) = self.routes.get(&packet.packet_type) else {
            tracing::trace!(packet_type = %packet.packet_type, "no plugin handles this packet");
            return Ok(false);
        };

        let mut handled = false;
        for index in indices {
            let plugin = &self.plugins[*index];
            if !self.is_enabled(plugin.metadata().id) {
                continue;
            }
            if let Err(error) = plugin.handle(ctx, packet.clone()).await {
                tracing::warn!(
                    plugin = plugin.metadata().id,
                    packet_type = %packet.packet_type,
                    %error,
                    "plugin failed to handle a packet"
                );
            } else {
                handled = true;
            }
        }
        Ok(handled)
    }

    /// Tell every enabled plugin the connection opened.
    pub async fn connected(&self, ctx: &PluginContext) {
        for plugin in self.plugins.iter().filter(|plugin| self.is_enabled(plugin.metadata().id)) {
            if let Err(error) = plugin.on_connected(ctx).await {
                tracing::debug!(
                    plugin = plugin.metadata().id,
                    %error,
                    "plugin failed to start"
                );
            }
        }
    }

    /// Tell every enabled plugin the connection closed.
    pub async fn disconnected(&self, ctx: &PluginContext) {
        for plugin in self.plugins.iter().filter(|plugin| self.is_enabled(plugin.metadata().id)) {
            plugin.on_disconnected(ctx).await;
        }
    }

    /// Tell every enabled plugin the device was unpaired.
    pub async fn unpaired(&self, ctx: &PluginContext) {
        for plugin in self.plugins.iter().filter(|plugin| self.is_enabled(plugin.metadata().id)) {
            plugin.on_unpaired(ctx).await;
        }
    }
}

fn push_unique(names: &mut Vec<String>, name: &str) {
    if !names.iter().any(|existing| existing == name) {
        names.push(name.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug, Default)]
    struct Counter {
        handled: AtomicUsize,
    }

    static META: PluginMetadata = PluginMetadata {
        id: "counter",
        name: "Counter",
        description: "counts packets",
        incoming: &["kdeconnect.ping"],
        outgoing: &["kdeconnect.ping"],
        default_enabled: true,
    };

    #[async_trait]
    impl Plugin for Counter {
        fn metadata(&self) -> &'static PluginMetadata {
            &META
        }

        async fn handle(&self, _ctx: &PluginContext, _packet: Packet) -> Result<()> {
            self.handled.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn routes_and_advertises_capabilities() {
        let mut registry = PluginRegistry::new();
        registry.register(Counter::default());
        let (incoming, outgoing) = registry.capabilities();
        assert!(incoming.contains(&"kdeconnect.ping".to_string()));
        assert!(incoming.contains(&"kdeconnect.pair".to_string()));
        assert!(outgoing.contains(&"kdeconnect.ping".to_string()));
        assert_eq!(registry.metadata().len(), 1);
        assert!(registry.is_enabled("counter"));
        assert!(!registry.is_enabled("ping"));
        assert!(registry.get::<Counter>("counter").is_some());
        assert!(registry.get::<Counter>("missing").is_none());
    }

    #[test]
    fn capability_names_are_unique() {
        let mut registry = PluginRegistry::new();
        registry.register(Counter::default());
        registry.register(Counter::default());
        let (incoming, _) = registry.capabilities();
        assert_eq!(incoming.iter().filter(|name| *name == "kdeconnect.ping").count(), 1);
        assert_eq!(registry.metadata().len(), 2);
    }
}
