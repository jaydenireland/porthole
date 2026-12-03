//! The tab's picture of the tailnet: itself, the other devices, the
//! Tailscale Services they host, and the relays. The control server sends a
//! full picture first and changes after.
//!
//! A Tailscale Service has a name and addresses of its own, which belong to
//! no device. The control server gives its name as an extra MagicDNS record
//! and lists its addresses among the ones a hosting device answers for.

use std::{
    collections::{BTreeMap, HashMap},
    net::IpAddr,
};

use serde::Serialize;
use ts_control::{DerpMap, Node, NodeId, NodeStatus, PeerUpdate, StateUpdate};

use crate::engine::Peer;

#[derive(Default)]
pub struct Netmap {
    me: Option<Node>,
    peers: BTreeMap<NodeId, Node>,
    relays: DerpMap,
    /// The extra MagicDNS records: full name in lower case, and address.
    records: Vec<(String, IpAddr)>,
    /// The engine names devices by small numbers; this keeps each device's
    /// number the same for as long as we know it.
    numbers: HashMap<NodeId, u32>,
    next_number: u32,
    /// Names the checks give to devices that are in no tailnet.
    #[cfg(feature = "diagnostics")]
    aliases: HashMap<String, IpAddr>,
}

impl Netmap {
    /// Take in one update. Returns whether anything the page shows changed.
    pub fn apply(&mut self, update: StateUpdate) -> bool {
        let mut changed = false;
        if let Some(relays) = update.derp {
            self.relays = relays;
        }
        if let Some(records) = update.dns_records {
            self.records = records;
        }
        if let Some(me) = update.node {
            changed |= self.me.as_ref() != Some(&me);
            self.me = Some(me);
        }
        match update.peer_update {
            Some(PeerUpdate::Full(peers)) => {
                self.peers = peers.into_iter().map(|p| (p.id, p)).collect();
                changed = true;
            }
            Some(PeerUpdate::Delta { patch, upsert, remove }) => {
                for update in &patch {
                    if let Some(peer) = self.peers.get_mut(&update.id) {
                        peer.apply_update(update);
                        changed = true;
                    }
                }
                for peer in upsert {
                    self.peers.insert(peer.id, peer);
                    changed = true;
                }
                for id in remove {
                    changed |= self.peers.remove(&id).is_some();
                }
            }
            None => {}
        }
        changed
    }

    pub fn relays(&self) -> &DerpMap {
        &self.relays
    }

    /// This device's tailnet addresses, once the control server has said.
    pub fn addresses(&self) -> Option<Vec<IpAddr>> {
        self.me.as_ref().map(addresses)
    }

    /// Where each relay region can be reached: region number to host name.
    pub fn relay_hosts(&self) -> HashMap<u32, String> {
        self.relays
            .iter()
            .filter_map(|(id, region)| {
                let server = region.servers.iter().find(|s| !s.stun_only)?;
                let host = match server.https_port {
                    443 => server.hostname.clone(),
                    port => format!("{}:{port}", server.hostname),
                };
                Some((id.0.get(), host))
            })
            .collect()
    }

    /// The other devices, as the engine wants them.
    pub fn engine_peers(&mut self) -> Vec<Peer> {
        let known: Vec<NodeId> = self.peers.keys().copied().collect();
        self.numbers.retain(|id, _| known.contains(id));
        let hosts = self.service_hosts();
        let mut peers = Vec::with_capacity(known.len());
        for (id, node) in &self.peers {
            let number = *self.numbers.entry(*id).or_insert_with(|| {
                self.next_number += 1;
                self.next_number
            });
            peers.push(Peer {
                id: number,
                key: node.node_key,
                addresses: addresses(node),
                services: hosts.iter().filter(|(_, host)| **host == *id).map(|(address, _)| *address).collect(),
                relay_region: node.derp_region.map(|r| r.0.get()),
            });
        }
        peers
    }

    /// Which device to reach each service address through. Several devices
    /// can host one service; a packet can only go to one of them, so this
    /// picks one that is online if any is, and otherwise the first.
    fn service_hosts(&self) -> BTreeMap<IpAddr, NodeId> {
        let mut hosts: BTreeMap<IpAddr, &Node> = BTreeMap::new();
        for node in self.peers.values() {
            for address in service_addresses(node) {
                let online = |n: &Node| matches!(n.status, NodeStatus::Online);
                match hosts.get(&address).copied() {
                    Some(chosen) if online(chosen) || !online(node) => {}
                    _ => {
                        hosts.insert(address, node);
                    }
                }
            }
        }
        // A device's own address always goes to that device.
        for node in self.peers.values().chain(self.me.as_ref()) {
            for address in addresses(node) {
                hosts.remove(&address);
            }
        }
        hosts.into_iter().map(|(address, node)| (address, node.id)).collect()
    }

    /// Give a device outside any tailnet a name, for the checks.
    #[cfg(feature = "diagnostics")]
    pub fn alias(&mut self, name: &str, address: IpAddr) {
        self.aliases.insert(name.to_ascii_lowercase(), address);
    }

    /// The tailnet address of the device or service called `name`: a short
    /// name (`nas`), a full one (`nas.tail1234.ts.net`), or an address
    /// already. A device's name wins over a service's.
    pub fn resolve(&self, name: &str) -> Option<IpAddr> {
        if let Ok(address) = name.parse() {
            return Some(address);
        }
        let name = name.to_ascii_lowercase();
        #[cfg(feature = "diagnostics")]
        if let Some(address) = self.aliases.get(&name) {
            return Some(*address);
        }
        self.peers
            .values()
            .chain(self.me.as_ref())
            .find(|node| node.matches_name(&name))
            .map(|node| node.tailnet_address.ipv4.addr().into())
            .or_else(|| self.resolve_record(&name))
    }

    /// The full name of the device or service with the short name `name`
    /// (`nas.tail1234.ts.net` for `nas`), which is the name on its
    /// certificate. Nothing if `name` is not a short name of either.
    pub fn full_name(&self, name: &str) -> Option<String> {
        if name.contains(['.', ':']) {
            return None;
        }
        let name = name.to_ascii_lowercase();
        if let Some(node) = self.peers.values().chain(self.me.as_ref()).find(|node| node.matches_name(&name)) {
            return node.fqdn_opt(false);
        }
        let full = self.in_tailnet(&name);
        self.records.iter().any(|(record, _)| *record == full).then_some(full)
    }

    /// `name`, which is in lower case, as a full name: a short name is one
    /// in this tailnet's domain.
    fn in_tailnet(&self, name: &str) -> String {
        let name = name.strip_suffix('.').unwrap_or(name);
        match self.me.as_ref().and_then(|me| me.tailnet.as_deref()) {
            Some(tailnet) if !name.contains('.') => format!("{name}.{}", tailnet.to_ascii_lowercase()),
            _ => name.to_owned(),
        }
    }

    /// The address an extra MagicDNS record gives `name`, which is in lower
    /// case. A short name is looked up in this tailnet's domain. The IPv4
    /// address is preferred, as it is for devices.
    fn resolve_record(&self, name: &str) -> Option<IpAddr> {
        let full = self.in_tailnet(name);
        let mut found = self.records.iter().filter(|(record, _)| *record == full).map(|(_, address)| *address);
        let first = found.next()?;
        if first.is_ipv4() { Some(first) } else { found.find(IpAddr::is_ipv4).or(Some(first)) }
    }

    /// The picture as JSON, in the shape the Go client gave the page:
    /// `{ self: { name, addresses, nodeKey }, peers: [{ ..., online }] }`.
    /// Nothing until the control server has told us who we are.
    pub fn to_json(&self) -> Option<String> {
        let me = self.me.as_ref()?;
        let view = View {
            me: Device::of(me, None),
            peers: self
                .peers
                .values()
                .map(|p| Device::of(p, Some(matches!(p.status, NodeStatus::Online))))
                .collect(),
        };
        serde_json::to_string(&view).ok()
    }
}

fn addresses(node: &Node) -> Vec<IpAddr> {
    vec![
        node.tailnet_address.ipv4.addr().into(),
        node.tailnet_address.ipv6.addr().into(),
    ]
}

/// The addresses `node` answers for besides its own that are single
/// addresses in Tailscale's ranges: the Tailscale Services it hosts. Wider
/// routes and addresses elsewhere are subnet routes, which are not followed.
fn service_addresses(node: &Node) -> impl Iterator<Item = IpAddr> + '_ {
    let own = addresses(node);
    node.accepted_routes
        .iter()
        .filter(|route| route.prefix_len() == route.max_prefix_len())
        .map(|route| route.addr())
        .filter(|address| is_tailscale_address(address))
        .filter(move |address| !own.contains(address))
}

/// Whether `address` is in the ranges Tailscale gives out: 100.64.0.0/10
/// and fd7a:115c:a1e0::/48.
fn is_tailscale_address(address: &IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4.octets()[0] == 100 && v4.octets()[1] & 0xC0 == 64,
        IpAddr::V6(v6) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

#[derive(Serialize)]
struct View {
    #[serde(rename = "self")]
    me: Device,
    peers: Vec<Device>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Device {
    name: String,
    addresses: Vec<String>,
    node_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    online: Option<bool>,
}

impl Device {
    fn of(node: &Node, online: Option<bool>) -> Self {
        Self {
            // With the trailing dot, as the Go client writes names.
            name: node.fqdn(true),
            addresses: vec![
                node.tailnet_address.ipv4.addr().to_string(),
                node.tailnet_address.ipv6.addr().to_string(),
            ],
            node_key: node.node_key.to_string(),
            online,
        }
    }
}
