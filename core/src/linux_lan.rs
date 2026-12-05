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
}

struct AvahiWorker {
    app: Arc<FfiApp>,
    current_advert: Option<NearbyLanAdvertisement>,
    entry_group: Option<Path<'static>>,
    browser_path: Option<Path<'static>>,
    instances: BTreeMap<InstanceKey, ResolvedInstance>,
    peer_instances: BTreeMap<String, BTreeSet<InstanceKey>>,
}

impl AvahiWorker {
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
        let previous: Vec<String> = self.peer_instances.keys().cloned().collect();
        self.instances.clear();
        self.peer_instances.clear();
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
        let entry = self
            .instances
            .entry(key.clone())
            .or_insert_with(|| ResolvedInstance {
                npub: npub.clone(),
                addresses: BTreeSet::new(),
            });
        entry.npub = npub.clone();
        entry.addresses.insert(SocketAddr::new(ip, port));
        self.peer_instances
            .entry(npub.clone())
            .or_default()
            .insert(key);
        self.report_peer(&npub);
    }

    fn remove_instance(&mut self, key: &InstanceKey) {
        if let Some(instance) = self.instances.remove(key) {
            let npub = instance.npub;
            let mut still_present = false;
            if let Some(keys) = self.peer_instances.get_mut(&npub) {
                keys.remove(key);
                still_present = !keys.is_empty();
            }
            if still_present {
                self.report_peer(&npub);
            } else {
                self.peer_instances.remove(&npub);
                self.app.remove_nearby_lan_peer(npub);
            }
        }
    }

    fn report_peer(&self, npub: &str) {
        let Some(keys) = self.peer_instances.get(npub) else {
            return;
        };
        let mut addresses = Vec::new();
        for key in keys {
            if let Some(instance) = self.instances.get(key) {
                for addr in &instance.addresses {
                    addresses.push(addr.to_string());
                }
            }
        }
        if !addresses.is_empty() {
            self.app.report_nearby_lan_peer(npub.to_string(), addresses);
        }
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
        instances: BTreeMap::new(),
        peer_instances: BTreeMap::new(),
    }));

    let pending_signals: Arc<Mutex<Vec<Message>>> = Arc::new(Mutex::new(Vec::new()));
    let signal_queue = pending_signals.clone();
    let _token = conn.start_receive(
        MatchRule::new().with_interface(AVAHI_BROWSER_IFACE),
        Box::new(move |msg: Message, _conn: &Connection| {
            if let Ok(mut queue) = signal_queue.lock() {
                queue.push(msg);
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
