//! Native Linux Avahi (`_fips._udp.`) LAN discovery over system D-Bus.
//!
//! Uses `org.freedesktop.Avahi` so both the Linux GTK app and the `iris` CLI
//! advertise and discover `_fips._udp.` peers continuously through the system
//! `avahi-daemon` without FIPS's 55-second blackout windows. If `avahi-daemon`
//! is unavailable, `start()` returns `None` and FIPS keeps its built-in mDNS.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{c_int, c_void};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use dbus::arg::{AppendAll, ReadAll, RefArg};
use dbus::blocking::Connection;
use dbus::channel::MatchingReceiver;
use dbus::message::MatchRule;
use dbus::{Message, Path};

use crate::{FfiApp, NearbyLanAdvertisement};

const AVAHI_DEST: &str = "org.freedesktop.Avahi";
const AVAHI_SERVER_IFACE: &str = "org.freedesktop.Avahi.Server";
const AVAHI_ENTRY_GROUP_IFACE: &str = "org.freedesktop.Avahi.EntryGroup";
const AVAHI_BROWSER_IFACE: &str = "org.freedesktop.Avahi.ServiceBrowser";
const AVAHI_IF_UNSPEC: i32 = -1;
const AVAHI_PROTO_UNSPEC: i32 = -1;
const SERVICE_TYPE: &str = "_fips._udp";
const DBUS_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_TRACKED_INSTANCES: usize = 128;
const MAX_TRACKED_PEERS: usize = 64;
const MAX_ADDRS_PER_INSTANCE: usize = 16;
const MAX_PENDING_SIGNALS: usize = 256;

enum Command {
    SetAdvertisement(Option<NearbyLanAdvertisement>),
    Stop,
}

pub struct LinuxNearbyLan {
    app: Arc<FfiApp>,
    tx: flume::Sender<Command>,
    wake_write_fd: Mutex<Option<c_int>>,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
}

impl LinuxNearbyLan {
    pub fn start(app: Arc<FfiApp>) -> Option<Self> {
        let probe = Connection::new_system().ok()?;
        let proxy = probe.with_proxy(AVAHI_DEST, "/", DBUS_TIMEOUT);
        let (_version,): (u32,) = proxy
            .method_call(AVAHI_SERVER_IFACE, "GetAPIVersion", ())
            .ok()?;
        drop(probe);

        let mut fds = [0 as c_int; 2];
        // SAFETY: `fds` is a valid 2-int buffer for `pipe`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        let wake_read_fd = fds[0];
        let wake_write_fd = fds[1];
        // SAFETY: setting non-blocking mode on owned pipe descriptors.
        unsafe {
            libc::fcntl(wake_read_fd, libc::F_SETFL, libc::O_NONBLOCK);
            libc::fcntl(wake_write_fd, libc::F_SETFL, libc::O_NONBLOCK);
        }

        let (tx, rx) = flume::unbounded();
        let worker_app = app.clone();
        let worker = thread::Builder::new()
            .name("iris-linux-lan".to_string())
            .spawn(move || run_worker(worker_app, rx, wake_read_fd))
            .ok()?;

        app.set_native_lan_discovery_active(true);
        let service = Self {
            app,
            tx,
            wake_write_fd: Mutex::new(Some(wake_write_fd)),
            worker: Mutex::new(Some(worker)),
        };
        if let Some(advert) = service.app.nearby_lan_advertisement() {
            service.set_advertisement(Some(advert));
        }
        Some(service)
    }

    pub fn set_advertisement(&self, advertisement: Option<NearbyLanAdvertisement>) {
        let _ = self.tx.send(Command::SetAdvertisement(advertisement));
        self.wake();
    }

    pub fn stop(&self) {
        let _ = self.tx.send(Command::Stop);
        self.wake();
        if let Ok(mut worker) = self.worker.lock() {
            if let Some(handle) = worker.take() {
                let _ = handle.join();
            }
        }
        if let Ok(mut fd) = self.wake_write_fd.lock() {
            if let Some(write_fd) = fd.take() {
                // SAFETY: closing our owned pipe write end once.
                unsafe { libc::close(write_fd) };
            }
        }
        self.app.set_native_lan_discovery_active(false);
    }

    fn wake(&self) {
        if let Ok(guard) = self.wake_write_fd.lock() {
            if let Some(fd) = *guard {
                let byte: u8 = 1;
                // SAFETY: writing one byte to non-blocking wake pipe.
                unsafe {
                    libc::write(fd, (&byte as *const u8).cast::<c_void>(), 1);
                }
            }
        }
    }
}

impl Drop for LinuxNearbyLan {
    fn drop(&mut self) {
        self.stop();
    }
}

type InstanceKey = (i32, i32, String, String);

struct ResolvedInstance {
    npub: String,
    addresses: BTreeSet<SocketAddr>,
    seq: u64,
}

#[derive(Default, Debug, PartialEq, Eq)]
struct PeerEffects {
    report: Vec<(String, Vec<String>)>,
    remove: Vec<String>,
}

#[derive(Default)]
struct PeerRegistry {
    next_seq: u64,
    instances: BTreeMap<InstanceKey, ResolvedInstance>,
    peer_instances: BTreeMap<String, BTreeSet<InstanceKey>>,
}

impl PeerRegistry {
    fn clear(&mut self) -> Vec<String> {
        let previous: Vec<String> = self.peer_instances.keys().cloned().collect();
        self.instances.clear();
        self.peer_instances.clear();
        previous
    }

    fn bump_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    fn collect_addresses(&self, npub: &str) -> Vec<String> {
        let Some(keys) = self.peer_instances.get(npub) else {
            return Vec::new();
        };
        let mut addresses = Vec::new();
        for key in keys {
            if let Some(instance) = self.instances.get(key) {
                for addr in &instance.addresses {
                    addresses.push(addr.to_string());
                }
            }
        }
        addresses
    }

    fn oldest_instance_key(&self) -> Option<InstanceKey> {
        self.instances
            .iter()
            .min_by_key(|(_, inst)| inst.seq)
            .map(|(k, _)| k.clone())
    }

    fn oldest_peer_npub(&self, exclude: Option<&str>) -> Option<String> {
        self.peer_instances
            .iter()
            .filter(|(npub, _)| exclude != Some(String::as_str(npub)))
            .min_by_key(|(_, keys)| {
                keys.iter()
                    .filter_map(|k| self.instances.get(k).map(|i| i.seq))
                    .max()
                    .unwrap_or(0)
            })
            .map(|(npub, _)| npub.clone())
    }

    fn detach_key_from_peer(&mut self, npub: &str, key: &InstanceKey, effects: &mut PeerEffects) {
        let mut still_present = false;
        if let Some(keys) = self.peer_instances.get_mut(npub) {
            keys.remove(key);
            still_present = !keys.is_empty();
        }
        if still_present {
            let addresses = self.collect_addresses(npub);
            if addresses.is_empty() {
                effects.remove.push(npub.to_string());
            } else {
                effects.report.push((npub.to_string(), addresses));
            }
        } else {
            self.peer_instances.remove(npub);
            effects.remove.push(npub.to_string());
        }
    }

    fn remove_instance_into(&mut self, key: &InstanceKey, effects: &mut PeerEffects) {
        if let Some(instance) = self.instances.remove(key) {
            self.detach_key_from_peer(&instance.npub, key, effects);
        }
    }

    fn evict_peer_into(&mut self, npub: &str, effects: &mut PeerEffects) {
        if let Some(keys) = self.peer_instances.remove(npub) {
            for key in keys {
                self.instances.remove(&key);
            }
            effects.remove.push(npub.to_string());
        }
    }

    fn upsert_address(
        &mut self,
        key: InstanceKey,
        npub: String,
        sock_addr: SocketAddr,
    ) -> PeerEffects {
        let seq = self.bump_seq();
        let mut effects = PeerEffects::default();
        let existing_old_npub = if let Some(existing) = self.instances.get_mut(&key) {
            if existing.npub != npub {
                let old = std::mem::replace(&mut existing.npub, npub.clone());
                existing.addresses.clear();
                existing.addresses.insert(sock_addr);
                existing.seq = seq;
                Some(Some(old))
            } else {
                existing.seq = seq;
                if existing.addresses.len() < MAX_ADDRS_PER_INSTANCE {
                    existing.addresses.insert(sock_addr);
                }
                Some(None)
            }
        } else {
            None
        };
        if let Some(old_npub_opt) = existing_old_npub {
            if let Some(old_npub) = old_npub_opt {
                self.detach_key_from_peer(&old_npub, &key, &mut effects);
                if !self.peer_instances.contains_key(&npub) {
                    while self.peer_instances.len() >= MAX_TRACKED_PEERS {
                        let Some(oldest) = self.oldest_peer_npub(Some(&npub)) else {
                            break;
                        };
                        self.evict_peer_into(&oldest, &mut effects);
                    }
                }
            }
            self.peer_instances
                .entry(npub.clone())
                .or_default()
                .insert(key);
        } else {
            while self.instances.len() >= MAX_TRACKED_INSTANCES {
                let Some(oldest) = self.oldest_instance_key() else {
                    break;
                };
                self.remove_instance_into(&oldest, &mut effects);
            }
            if !self.peer_instances.contains_key(&npub) {
                while self.peer_instances.len() >= MAX_TRACKED_PEERS {
                    let Some(oldest) = self.oldest_peer_npub(Some(&npub)) else {
                        break;
                    };
                    self.evict_peer_into(&oldest, &mut effects);
                }
            }
            let mut addresses = BTreeSet::new();
            addresses.insert(sock_addr);
            self.instances.insert(
                key.clone(),
                ResolvedInstance {
                    npub: npub.clone(),
                    addresses,
                    seq,
                },
            );
            self.peer_instances
                .entry(npub.clone())
                .or_default()
                .insert(key);
        }
        let addresses = self.collect_addresses(&npub);
        if !addresses.is_empty() {
            effects.report.push((npub, addresses));
        }
        effects
    }

    fn remove_instance(&mut self, key: &InstanceKey) -> PeerEffects {
        let mut effects = PeerEffects::default();
        self.remove_instance_into(key, &mut effects);
        effects
    }
}

struct AvahiWorker {
    app: Arc<FfiApp>,
    current_advert: Option<NearbyLanAdvertisement>,
    entry_group: Option<Path<'static>>,
    browser_path: Option<Path<'static>>,
    registry: PeerRegistry,
}

impl AvahiWorker {
    fn apply_effects(&self, effects: PeerEffects) {
        for npub in effects.remove {
            self.app.remove_nearby_lan_peer(npub);
        }
        for (npub, addresses) in effects.report {
            self.app.report_nearby_lan_peer(npub, addresses);
        }
    }

    fn clear(&mut self, conn: &Connection) {
        if let Some(browser) = self.browser_path.take() {
            let proxy = conn.with_proxy(AVAHI_DEST, browser, DBUS_TIMEOUT);
            let _: Result<(), _> = proxy.method_call(AVAHI_BROWSER_IFACE, "Free", ());
        }
        if let Some(group) = self.entry_group.take() {
            let proxy = conn.with_proxy(AVAHI_DEST, group, DBUS_TIMEOUT);
            let _: Result<(), _> = proxy.method_call(AVAHI_ENTRY_GROUP_IFACE, "Reset", ());
            let _: Result<(), _> = proxy.method_call(AVAHI_ENTRY_GROUP_IFACE, "Free", ());
        }
        let previous = self.registry.clear();
        for npub in previous {
            self.app.remove_nearby_lan_peer(npub);
        }
    }

    fn apply_advertisement(
        &mut self,
        conn: &Connection,
        advertisement: Option<NearbyLanAdvertisement>,
    ) {
        if self.current_advert == advertisement {
            return;
        }
        self.clear(conn);
        self.current_advert = advertisement.clone();
        let Some(advert) = advertisement else {
            return;
        };
        if advert.udp_port == 0 || advert.npub.is_empty() {
            return;
        }
        let server = conn.with_proxy(AVAHI_DEST, "/", DBUS_TIMEOUT);

        // Publish our `_fips._udp` service via Avahi EntryGroup.
        if let Ok((group_path,)) =
            server.method_call::<(Path<'static>,), _, _, _>(AVAHI_SERVER_IFACE, "EntryGroupNew", ())
        {
            let label_len = advert.npub.len().min(16);
            let instance_name = format!("fips-{}", &advert.npub[..label_len]);
            let mut txt: Vec<Vec<u8>> = vec![
                format!("npub={}", advert.npub).into_bytes(),
                format!("v={}", advert.protocol_version).into_bytes(),
            ];
            if !advert.scope.is_empty() {
                txt.push(format!("scope={}", advert.scope).into_bytes());
            }
            let group = conn.with_proxy(AVAHI_DEST, group_path.clone(), DBUS_TIMEOUT);
            let add_ok = group
                .method_call::<(), _, _, _>(
                    AVAHI_ENTRY_GROUP_IFACE,
                    "AddService",
                    (
                        AVAHI_IF_UNSPEC,
                        AVAHI_PROTO_UNSPEC,
                        0u32,
                        instance_name.as_str(),
                        SERVICE_TYPE,
                        "",
                        "",
                        advert.udp_port,
                        txt,
                    ),
                )
                .is_ok();
            if add_ok
                && group
                    .method_call::<(), _, _, _>(AVAHI_ENTRY_GROUP_IFACE, "Commit", ())
                    .is_ok()
            {
                self.entry_group = Some(group_path);
            } else {
                let _: Result<(), _> = group.method_call(AVAHI_ENTRY_GROUP_IFACE, "Free", ());
            }
        }

        // Start continuous ServiceBrowser for `_fips._udp`.
        if let Ok((browser_path,)) = server.method_call::<(Path<'static>,), _, _, _>(
            AVAHI_SERVER_IFACE,
            "ServiceBrowserNew",
            (AVAHI_IF_UNSPEC, AVAHI_PROTO_UNSPEC, SERVICE_TYPE, "", 0u32),
        ) {
            self.browser_path = Some(browser_path);
        }
    }

    fn handle_signal(&mut self, conn: &Connection, msg: &Message) {
        let Some(browser_path) = self.browser_path.as_ref() else {
            return;
        };
        if msg.path().as_deref() != Some(browser_path.as_ref()) {
            return;
        }
        let Some(member) = msg.member() else {
            return;
        };
        match member.as_ref() {
            "ItemNew" => {
                if let Ok((iface, proto, name, stype, domain, _flags)) =
                    msg.read_all::<(i32, i32, String, String, String, u32)>()
                {
                    self.resolve_item(conn, iface, proto, name, stype, domain);
                }
            }
            "ItemRemove" => {
                if let Ok((iface, proto, name, _stype, domain, _flags)) =
                    msg.read_all::<(i32, i32, String, String, String, u32)>()
                {
                    let key = (iface, proto, name, domain);
                    self.remove_instance(&key);
                }
            }
            _ => {}
        }
    }

    fn resolve_item(
        &mut self,
        conn: &Connection,
        iface: i32,
        proto: i32,
        name: String,
        stype: String,
        domain: String,
    ) {
        let Some(advert) = self.current_advert.as_ref() else {
            return;
        };
        let server = conn.with_proxy(AVAHI_DEST, "/", DBUS_TIMEOUT);
        type ResolveResult = (
            i32,
            i32,
            String,
            String,
            String,
            String,
            i32,
            String,
            u16,
            Vec<Vec<u8>>,
            u32,
        );
        let Ok((_, _, _, _, _, _, _, address, port, txt, _)) = server
            .method_call::<ResolveResult, _, _, _>(
                AVAHI_SERVER_IFACE,
                "ResolveService",
                (
                    iface,
                    proto,
                    name.as_str(),
                    stype.as_str(),
                    domain.as_str(),
                    AVAHI_PROTO_UNSPEC,
                    0u32,
                ),
            )
        else {
            return;
        };
        if port == 0 {
            return;
        }
        let parsed = parse_avahi_txt(&txt);
        let Some(npub) = parsed.get("npub").cloned() else {
            return;
        };
        if npub == advert.npub {
            return;
        }
        if !advert.scope.is_empty()
            && parsed.get("scope").map(String::as_str) != Some(advert.scope.as_str())
        {
            return;
        }
        let Ok(ip) = address.parse::<IpAddr>() else {
            return;
        };
        if !crate::local_interfaces::is_local_ip(ip) {
            return;
        }
        let key = (iface, proto, name, domain);
        let effects = self
            .registry
            .upsert_address(key, npub, SocketAddr::new(ip, port));
        self.apply_effects(effects);
    }

    fn remove_instance(&mut self, key: &InstanceKey) {
        let effects = self.registry.remove_instance(key);
        self.apply_effects(effects);
    }
}

fn run_worker(app: Arc<FfiApp>, rx: flume::Receiver<Command>, wake_read_fd: c_int) {
    let Ok(mut channel) = dbus::channel::Channel::get_private(dbus::channel::BusType::System)
    else {
        // SAFETY: close wake pipe read end on failure.
        unsafe { libc::close(wake_read_fd) };
        return;
    };
    channel.set_watch_enabled(true);
    let conn = Connection::from(channel);

    let rule = MatchRule::new_signal(AVAHI_BROWSER_IFACE, "ItemNew");
    let _ = conn.add_match_no_cb(&rule.match_str());
    let rule_rm = MatchRule::new_signal(AVAHI_BROWSER_IFACE, "ItemRemove");
    let _ = conn.add_match_no_cb(&rule_rm.match_str());

    let worker = Arc::new(Mutex::new(AvahiWorker {
        app,
        current_advert: None,
        entry_group: None,
        browser_path: None,
        registry: PeerRegistry::default(),
    }));

    let pending_signals: Arc<Mutex<Vec<Message>>> = Arc::new(Mutex::new(Vec::new()));
    let signal_queue = pending_signals.clone();
    let _token = conn.start_receive(
        MatchRule::new().with_interface(AVAHI_BROWSER_IFACE),
        Box::new(move |msg: Message, _conn: &Connection| {
            if let Ok(mut queue) = signal_queue.lock() {
                if queue.len() < MAX_PENDING_SIGNALS {
                    queue.push(msg);
                }
            }
            true
        }),
    );

    let mut running = true;
    while running {
        while let Ok(command) = rx.try_recv() {
            match command {
                Command::SetAdvertisement(advert) => {
                    if let Ok(mut guard) = worker.lock() {
                        guard.apply_advertisement(&conn, advert);
                    }
                }
                Command::Stop => {
                    running = false;
                    break;
                }
            }
        }
        if !running {
            break;
        }
        // Drain any signals already buffered in libdbus during blocking method calls
        // (such as ServiceBrowserNew or ResolveService) before blocking in poll().
        drain_dbus_and_signals(&conn, &worker, &pending_signals);

        let watch = conn.channel().watch();
        let mut events: i16 = 0;
        if watch.read {
            events |= libc::POLLIN;
        }
        if watch.write {
            events |= libc::POLLOUT;
        }
        let mut poll_fds = [
            libc::pollfd {
                fd: wake_read_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: watch.fd,
                events,
                revents: 0,
            },
        ];
        // SAFETY: `poll_fds` has length 2; sleeps in kernel with zero idle wakeups.
        let ready = unsafe { libc::poll(poll_fds.as_mut_ptr(), 2, -1) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if (poll_fds[0].revents & libc::POLLIN) != 0 {
            let mut buf = [0u8; 64];
            // SAFETY: draining non-blocking wake pipe.
            while unsafe { libc::read(wake_read_fd, buf.as_mut_ptr().cast::<c_void>(), buf.len()) }
                > 0
            {}
        }
        if poll_fds[1].revents != 0 {
            drain_dbus_and_signals(&conn, &worker, &pending_signals);
        }
    }

    if let Ok(mut guard) = worker.lock() {
        guard.clear(&conn);
    }
    // SAFETY: close owned wake pipe read descriptor.
    unsafe { libc::close(wake_read_fd) };
}

fn drain_dbus_and_signals(
    conn: &Connection,
    worker: &Arc<Mutex<AvahiWorker>>,
    pending_signals: &Arc<Mutex<Vec<Message>>>,
) {
    loop {
        while conn.process(Duration::ZERO).unwrap_or(false) {}
        if !drain_signals(conn, worker, pending_signals) {
            break;
        }
    }
}

fn drain_signals(
    conn: &Connection,
    worker: &Arc<Mutex<AvahiWorker>>,
    pending_signals: &Arc<Mutex<Vec<Message>>>,
) -> bool {
    let drained = pending_signals
        .lock()
        .map(|mut queue| std::mem::take(&mut *queue))
        .unwrap_or_default();
    if drained.is_empty() {
        return false;
    }
    if let Ok(mut guard) = worker.lock() {
        for msg in drained {
            guard.handle_signal(conn, &msg);
        }
    }
    true
}

fn parse_avahi_txt(records: &[Vec<u8>]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for entry in records {
        if let Ok(text) = std::str::from_utf8(entry) {
            if let Some((key, value)) = text.split_once('=') {
                map.insert(key.to_string(), value.to_string());
            }
        }
    }
    map
}

// Keep unused imports silent when dbus generics infer types without direct traits.
fn _assert_dbus_traits<T: AppendAll + ReadAll + RefArg>() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_registry_prevents_npub_cross_pollution_and_enforces_caps() {
        let mut reg = PeerRegistry::default();
        let key = (2, 0, "fips-shared".to_string(), "local".to_string());
        let old_addr: SocketAddr = "192.168.1.10:5000".parse().unwrap();
        let new_addr: SocketAddr = "192.168.1.20:5001".parse().unwrap();

        let fx = reg.upsert_address(key.clone(), "npub_old".to_string(), old_addr);
        assert_eq!(
            fx.report,
            vec![("npub_old".to_string(), vec![old_addr.to_string()])]
        );

        let fx = reg.upsert_address(key.clone(), "npub_new".to_string(), new_addr);
        assert_eq!(fx.remove, vec!["npub_old".to_string()]);
        assert_eq!(
            fx.report,
            vec![("npub_new".to_string(), vec![new_addr.to_string()])]
        );
        assert!(!reg.peer_instances.contains_key("npub_old"));

        for i in 0..(MAX_TRACKED_INSTANCES + 40) {
            let k = (2, 0, format!("fips-flood-{i}"), "local".to_string());
            let addr: SocketAddr = format!("192.168.1.{}:5000", (i % 250) + 1).parse().unwrap();
            let _ = reg.upsert_address(k, format!("npub_peer_{i}"), addr);
        }
        assert!(reg.instances.len() <= MAX_TRACKED_INSTANCES);
        assert!(reg.peer_instances.len() <= MAX_TRACKED_PEERS);
    }
}
