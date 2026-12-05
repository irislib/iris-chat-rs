//! Native Linux BlueZ FIPS BLE v2 (`HostBleIo`) driver.
//!
//! Bridges `FfiFipsBle` commands/events onto BlueZ (`bluer`) GATT + L2CAP CoC
//! sockets for both the Linux GTK app and the Linux `iris` CLI.
//!
//! Unlike the default `BluerIo`, this driver:
//! - Inspects `device.address_type()` (`LeRandom` vs `LePublic`) so L2CAP CoC
//!   connections work with iPhone, macOS, Android, and Linux peers alike.
//! - Uses `discover_devices_with_changes()` so cached BlueZ devices that begin
//!   advertising or rotate their L2CAP PSM are detected immediately.
//! - Invalidates per-peer discovery state after unexpected L2CAP disconnects
//!   so dropped links reconnect reliably without toggling Bluetooth.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bluer::adv::{Advertisement, AdvertisementHandle, Type as AdvType};
use bluer::gatt::local::{
    Application, ApplicationHandle, Characteristic, CharacteristicRead, Service,
};
use bluer::l2cap::{Security, SecurityLevel, SeqPacket, SeqPacketListener, Socket, SocketAddr};
use bluer::{
    Adapter, AdapterEvent, Address, AddressType, DiscoveryFilter, DiscoveryTransport, Uuid,
};
use fips_core::transport::ble::bootstrap::{
    FIPS_BLE_V2_BOOTSTRAP_CHARACTERISTIC_UUID, FIPS_BLE_V2_SERVICE_UUID,
};
use futures_util::{FutureExt, StreamExt};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

use crate::{FfiApp, FfiFipsBle, FipsBleCommand, FipsBleEvent};

const FIPS_SERVICE_UUID: Uuid = Uuid::from_u128(FIPS_BLE_V2_SERVICE_UUID);
const FIPS_BOOTSTRAP_CHARACTERISTIC_UUID: Uuid =
    Uuid::from_u128(FIPS_BLE_V2_BOOTSTRAP_CHARACTERISTIC_UUID);
const DEFAULT_RECV_MTU: u16 = 2048;
const DISCOVERY_CAPACITY: usize = 64;
const REDISCOVERY_COOLDOWN: Duration = Duration::from_secs(2);
const INITIAL_RETRY_BACKOFF: Duration = Duration::from_secs(1);
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(30);
const GATT_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const GATT_READ_TIMEOUT: Duration = Duration::from_secs(8);

fn peer_token_for_characteristic(addr: Address, instance_id: u16) -> String {
    format!("{addr}.{instance_id}")
}

fn parse_peer_token_address(peer_token: &str) -> Option<Address> {
    let addr_part = peer_token.split('.').next().unwrap_or(peer_token);
    addr_part.parse::<Address>().ok()
}

fn ble_debug_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("IRIS_BLE_DEBUG").is_some())
}

macro_rules! ble_dbg {
    ($($arg:tt)*) => {
        if ble_debug_enabled() {
            eprintln!("[linux_ble] {}", format_args!($($arg)*));
        }
    };
}

struct DiscoveryBook {
    pending: HashSet<Address>,
    completed: BTreeSet<Address>,
    retry_after: HashMap<Address, (Duration, Instant)>,
}

impl DiscoveryBook {
    fn new() -> Self {
        Self {
            pending: HashSet::new(),
            completed: BTreeSet::new(),
            retry_after: HashMap::new(),
        }
    }

    fn begin(&mut self, addr: Address, now: Instant) -> bool {
        if self.pending.contains(&addr)
            || self.completed.contains(&addr)
            || self.pending.len() >= DISCOVERY_CAPACITY
        {
            return false;
        }
        if self
            .retry_after
            .get(&addr)
            .is_some_and(|(_, retry_at)| now < *retry_at)
        {
            return false;
        }
        self.pending.insert(addr);
        true
    }

    fn complete(&mut self, addr: Address) -> bool {
        if !self.pending.remove(&addr) {
            return false;
        }
        self.retry_after.remove(&addr);
        self.completed.insert(addr);
        if self.completed.len() > DISCOVERY_CAPACITY {
            if let Some(first) = self.completed.iter().next().copied() {
                self.completed.remove(&first);
            }
        }
        true
    }

    fn fail(&mut self, addr: Address, now: Instant) {
        self.pending.remove(&addr);
        let next = self
            .retry_after
            .get(&addr)
            .map(|(delay, _)| (*delay * 2).min(MAX_RETRY_BACKOFF))
            .unwrap_or(INITIAL_RETRY_BACKOFF);
        self.retry_after.insert(addr, (next, now + next));
    }

    fn invalidate(&mut self, addr: Address, cooldown: Duration, now: Instant) {
        self.completed.remove(&addr);
        self.retry_after.insert(addr, (cooldown, now + cooldown));
    }

    fn clear(&mut self) {
        self.pending.clear();
        self.completed.clear();
        self.retry_after.clear();
    }
}

struct ActiveConnection {
    stream: Arc<SeqPacket>,
    peer_addr: Address,
    closed_by_host: AtomicBool,
    reader_task: Mutex<Option<JoinHandle<()>>>,
}

struct SharedState {
    adapter: Adapter,
    bridge: Arc<FfiFipsBle>,
    next_conn_id: AtomicU64,
    connections: AsyncMutex<BTreeMap<u64, Arc<ActiveConnection>>>,
    discovery: Mutex<DiscoveryBook>,
    peer_addr_types: Mutex<HashMap<Address, AddressType>>,
    gatt_connect_lock: AsyncMutex<()>,
    listen_task: AsyncMutex<Option<JoinHandle<()>>>,
    scan_task: AsyncMutex<Option<JoinHandle<()>>>,
    adv_handle: AsyncMutex<Option<AdvertisementHandle>>,
    gatt_handle: AsyncMutex<Option<ApplicationHandle>>,
}

pub struct LinuxFipsBleRuntime {
    bridge: Arc<FfiFipsBle>,
    pump_task: Mutex<Option<JoinHandle<()>>>,
}

impl LinuxFipsBleRuntime {
    pub fn start(app: Arc<FfiApp>) -> Result<Self, String> {
        let Some(handle) = app.runtime_handle() else {
            return Err("Core runtime is not running".to_string());
        };
        let (session, adapter) = handle.block_on(async {
            let session = bluer::Session::new()
                .await
                .map_err(|e| format!("BlueZ D-Bus unavailable: {e}"))?;
            let adapter = session
                .default_adapter()
                .await
                .map_err(|e| format!("No Bluetooth adapter found: {e}"))?;
            let powered = adapter
                .is_powered()
                .await
                .map_err(|e| format!("Bluetooth adapter query failed: {e}"))?;
            if !powered {
                return Err("Bluetooth adapter is powered off".to_string());
            }
            Ok::<_, String>((session, adapter))
        })?;

        let bridge = FfiFipsBle::new(app).map_err(|e| e.to_string())?;
        let state = Arc::new(SharedState {
            adapter,
            bridge: bridge.clone(),
            next_conn_id: AtomicU64::new(1),
            connections: AsyncMutex::new(BTreeMap::new()),
            discovery: Mutex::new(DiscoveryBook::new()),
            peer_addr_types: Mutex::new(HashMap::new()),
            gatt_connect_lock: AsyncMutex::new(()),
            listen_task: AsyncMutex::new(None),
            scan_task: AsyncMutex::new(None),
            adv_handle: AsyncMutex::new(None),
            gatt_handle: AsyncMutex::new(None),
        });

        let pump_bridge = bridge.clone();
        let pump_handle = handle.clone();
        let pump_task = handle.spawn(async move {
            let _session = session;
            while let Some(command) = pump_bridge.next_command_async().await {
                handle_command(state.clone(), &pump_handle, command).await;
            }
            cleanup_state(&state).await;
        });

        Ok(Self {
            bridge,
            pump_task: Mutex::new(Some(pump_task)),
        })
    }

    pub fn stop(&self) {
        let _ = self.bridge.detach();
        if let Ok(mut task) = self.pump_task.lock() {
            if let Some(handle) = task.take() {
                handle.abort();
            }
        }
    }
}

impl Drop for LinuxFipsBleRuntime {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn cleanup_state(state: &Arc<SharedState>) {
    if let Some(task) = state.scan_task.lock().await.take() {
        task.abort();
    }
    if let Some(task) = state.listen_task.lock().await.take() {
        task.abort();
    }
    let _ = state.adv_handle.lock().await.take();
    let _ = state.gatt_handle.lock().await.take();
    let conns: Vec<Arc<ActiveConnection>> =
        state.connections.lock().await.values().cloned().collect();
    state.connections.lock().await.clear();
    for conn in conns {
        conn.closed_by_host.store(true, Ordering::Release);
        if let Ok(mut task) = conn.reader_task.lock() {
            if let Some(handle) = task.take() {
                handle.abort();
            }
        }
    }
}

async fn handle_command(
    state: Arc<SharedState>,
    runtime: &tokio::runtime::Handle,
    command: FipsBleCommand,
) {
    match command {
        FipsBleCommand::Listen {
            request_id,
            preferred_psm,
        } => {
            if let Some(task) = state.listen_task.lock().await.take() {
                task.abort();
            }
            match bind_listener(&state.adapter, preferred_psm).await {
                Ok((listener, actual_psm)) => {
                    ble_dbg!("listening psm={actual_psm} (preferred={preferred_psm})");
                    state
                        .bridge
                        .emit_async(FipsBleEvent::Listening {
                            request_id,
                            psm: actual_psm,
                        })
                        .await;
                    let accept_state = state.clone();
                    let accept_handle = runtime.clone();
                    let task = runtime.spawn(async move {
                        loop {
                            match listener.accept().await {
                                Ok((stream, peer_sa)) => {
                                    ble_dbg!(
                                        "incoming_l2cap addr={} type={:?} psm={}",
                                        peer_sa.addr,
                                        peer_sa.addr_type,
                                        peer_sa.psm
                                    );
                                    register_connection(
                                        accept_state.clone(),
                                        &accept_handle,
                                        stream,
                                        peer_sa.addr,
                                        peer_sa.addr_type,
                                        None,
                                    )
                                    .await;
                                }
                                Err(err) => {
                                    ble_dbg!("accept loop ended: {err}");
                                    break;
                                }
                            }
                        }
                    });
                    *state.listen_task.lock().await = Some(task);
                }
                Err(message) => {
                    ble_dbg!("listen FAIL: {message}");
                    state
                        .bridge
                        .emit_async(FipsBleEvent::Failed {
                            request_id,
                            message,
                        })
                        .await;
                }
            }
        }
        FipsBleCommand::StopListening => {
            if let Some(task) = state.listen_task.lock().await.take() {
                task.abort();
            }
        }
        FipsBleCommand::StartAdvertising {
            request_id,
            bootstrap,
        } => {
            let _ = state.adv_handle.lock().await.take();
            let _ = state.gatt_handle.lock().await.take();
            match start_advertising(&state.adapter, bootstrap).await {
                Ok((gatt, adv)) => {
                    ble_dbg!("advertising started");
                    *state.gatt_handle.lock().await = Some(gatt);
                    *state.adv_handle.lock().await = Some(adv);
                    state
                        .bridge
                        .emit_async(FipsBleEvent::AdvertisingStarted { request_id })
                        .await;
                }
                Err(message) => {
                    ble_dbg!("advertising FAIL: {message}");
                    state
                        .bridge
                        .emit_async(FipsBleEvent::Failed {
                            request_id,
                            message,
                        })
                        .await;
                }
            }
        }
        FipsBleCommand::StopAdvertising { request_id } => {
            let _ = state.adv_handle.lock().await.take();
            let _ = state.gatt_handle.lock().await.take();
            state
                .bridge
                .emit_async(FipsBleEvent::AdvertisingStopped { request_id })
                .await;
        }
        FipsBleCommand::StartScanning { request_id } => {
            if let Some(task) = state.scan_task.lock().await.take() {
                task.abort();
            }
            if let Ok(mut book) = state.discovery.lock() {
                book.clear();
            }
            match start_scanning(state.clone(), runtime).await {
                Ok(task) => {
                    ble_dbg!("scanning started");
                    *state.scan_task.lock().await = Some(task);
                    state
                        .bridge
                        .emit_async(FipsBleEvent::ScanningStarted { request_id })
                        .await;
                }
                Err(message) => {
                    ble_dbg!("scanning FAIL: {message}");
                    state
                        .bridge
                        .emit_async(FipsBleEvent::Failed {
                            request_id,
                            message,
                        })
                        .await;
                }
            }
        }
        FipsBleCommand::StopScanning => {
            if let Some(task) = state.scan_task.lock().await.take() {
                task.abort();
            }
            if let Ok(mut book) = state.discovery.lock() {
                book.clear();
            }
        }
        FipsBleCommand::Connect {
            request_id,
            peer_token,
            psm,
        } => {
            let connect_state = state.clone();
            let connect_handle = runtime.clone();
            runtime.spawn(async move {
                let Some(addr) = parse_peer_token_address(&peer_token) else {
                    connect_state
                        .bridge
                        .emit_async(FipsBleEvent::Failed {
                            request_id,
                            message: format!("Invalid BLE peer address: {peer_token}"),
                        })
                        .await;
                    return;
                };
                let preferred_type = resolve_address_type(&connect_state, addr).await;
                ble_dbg!("connect_l2cap addr={addr} type={preferred_type:?} psm={psm}");
                match connect_l2cap(&connect_state.adapter, addr, preferred_type, psm).await {
                    Ok((stream, used_type)) => {
                        ble_dbg!("connect_l2cap OK addr={addr} type={used_type:?} psm={psm}");
                        register_connection(
                            connect_state,
                            &connect_handle,
                            stream,
                            addr,
                            used_type,
                            Some((request_id, peer_token)),
                        )
                        .await;
                    }
                    Err(message) => {
                        ble_dbg!("connect_l2cap FAIL addr={addr} psm={psm}: {message}");
                        if let Ok(mut book) = connect_state.discovery.lock() {
                            book.invalidate(addr, REDISCOVERY_COOLDOWN, Instant::now());
                        }
                        connect_state
                            .bridge
                            .emit_async(FipsBleEvent::Failed {
                                request_id,
                                message,
                            })
                            .await;
                    }
                }
            });
        }
        FipsBleCommand::Write {
            request_id,
            connection_id,
            bytes,
        } => {
            let conn = state.connections.lock().await.get(&connection_id).cloned();
            let Some(conn) = conn else {
                state
                    .bridge
                    .emit_async(FipsBleEvent::Failed {
                        request_id,
                        message: "Unknown BLE connection".to_string(),
                    })
                    .await;
                return;
            };
            let write_state = state.clone();
            runtime.spawn(async move {
                match conn.stream.send(&bytes).await {
                    Ok(_) => {
                        write_state
                            .bridge
                            .emit_async(FipsBleEvent::WriteCompleted { request_id })
                            .await;
                    }
                    Err(error) => {
                        let reason = format!("BLE write failed: {error}");
                        write_state
                            .bridge
                            .emit_async(FipsBleEvent::Failed {
                                request_id,
                                message: reason.clone(),
                            })
                            .await;
                        close_connection(&write_state, connection_id, false, Some(reason)).await;
                    }
                }
            });
        }
        FipsBleCommand::Close { connection_id } => {
            close_connection(&state, connection_id, true, None).await;
        }
    }
}

async fn bind_listener(
    adapter: &Adapter,
    preferred_psm: u16,
) -> Result<(SeqPacketListener, u16), String> {
    let local_addr = adapter
        .address()
        .await
        .map_err(|e| format!("BLE local address failed: {e}"))?;
    let candidates = if preferred_psm != 0 {
        vec![
            SocketAddr::new(local_addr, AddressType::LePublic, preferred_psm),
            SocketAddr::new(local_addr, AddressType::LePublic, 0),
        ]
    } else {
        vec![SocketAddr::new(local_addr, AddressType::LePublic, 0)]
    };
    let mut last_err = String::from("no candidate L2CAP bind address");
    for sa in candidates {
        match SeqPacketListener::bind(sa).await {
            Ok(listener) => {
                let _ = listener.as_ref().set_recv_mtu(DEFAULT_RECV_MTU);
                let _ = listener.as_ref().set_security(Security {
                    level: SecurityLevel::Low,
                    key_size: 0,
                });
                let _ = listener.as_ref().set_power_forced_active(true);
                let actual_psm = listener
                    .as_ref()
                    .local_addr()
                    .map(|addr| addr.psm)
                    .unwrap_or(sa.psm);
                if actual_psm != 0 {
                    return Ok((listener, actual_psm));
                }
                last_err = "L2CAP listener returned PSM 0".to_string();
            }
            Err(error) => {
                last_err = format!("L2CAP bind failed: {error}");
            }
        }
    }
    Err(last_err)
}

async fn start_advertising(
    adapter: &Adapter,
    bootstrap: Vec<u8>,
) -> Result<(ApplicationHandle, AdvertisementHandle), String> {
    let app = Application {
        services: vec![Service {
            uuid: FIPS_SERVICE_UUID,
            primary: true,
            characteristics: vec![Characteristic {
                uuid: FIPS_BOOTSTRAP_CHARACTERISTIC_UUID,
                read: Some(CharacteristicRead {
                    read: true,
                    fun: Box::new(move |req| {
                        let offset = usize::from(req.offset);
                        let value = if offset <= bootstrap.len() {
                            bootstrap[offset..].to_vec()
                        } else {
                            Vec::new()
                        };
                        async move { Ok(value) }.boxed()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    let gatt_handle = adapter
        .serve_gatt_application(app)
        .await
        .map_err(|e| format!("BLE GATT serve failed: {e}"))?;
    let adv = Advertisement {
        advertisement_type: AdvType::Peripheral,
        service_uuids: BTreeSet::from([FIPS_SERVICE_UUID]),
        discoverable: Some(true),
        discoverable_timeout: Some(Duration::ZERO),
        min_interval: Some(Duration::from_millis(100)),
        max_interval: Some(Duration::from_millis(200)),
        ..Default::default()
    };
    let adv_handle = match adapter.advertise(adv).await {
        Ok(handle) => handle,
        Err(first_err) => {
            ble_dbg!(
                "advertise (discoverable+fast) failed ({first_err}); retrying basic peripheral adv"
            );
            let fallback = Advertisement {
                advertisement_type: AdvType::Peripheral,
                service_uuids: BTreeSet::from([FIPS_SERVICE_UUID]),
                min_interval: Some(Duration::from_millis(100)),
                max_interval: Some(Duration::from_millis(200)),
                ..Default::default()
            };
            adapter
                .advertise(fallback)
                .await
                .map_err(|e| format!("BLE advertise failed: {e}"))?
        }
    };
    Ok((gatt_handle, adv_handle))
}

async fn start_scanning(
    state: Arc<SharedState>,
    runtime: &tokio::runtime::Handle,
) -> Result<JoinHandle<()>, String> {
    let filter = DiscoveryFilter {
        transport: DiscoveryTransport::Le,
        uuids: HashSet::from([FIPS_SERVICE_UUID]),
        ..Default::default()
    };
    state
        .adapter
        .set_discovery_filter(filter)
        .await
        .map_err(|e| format!("BLE discovery filter failed: {e}"))?;
    let mut events = state
        .adapter
        .discover_devices_with_changes()
        .await
        .map_err(|e| format!("BLE discover_devices failed: {e}"))?;

    let mut seeded = Vec::new();
    if let Ok(addresses) = state.adapter.device_addresses().await {
        for addr in addresses {
            if let Ok(device) = state.adapter.device(addr) {
                let is_active = device.is_connected().await.unwrap_or(false)
                    || device.rssi().await.ok().flatten().is_some();
                if is_active
                    && device
                        .uuids()
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|uuids| uuids.contains(&FIPS_SERVICE_UUID))
                {
                    seeded.push(addr);
                }
            }
        }
    }

    let scan_runtime = runtime.clone();
    Ok(runtime.spawn(async move {
        for addr in seeded {
            maybe_probe_device(state.clone(), &scan_runtime, addr);
        }
        while let Some(event) = events.next().await {
            if let AdapterEvent::DeviceAdded(addr) = event {
                maybe_probe_device(state.clone(), &scan_runtime, addr);
            }
        }
    }))
}

fn maybe_probe_device(state: Arc<SharedState>, runtime: &tokio::runtime::Handle, addr: Address) {
    let should_probe = state
        .discovery
        .lock()
        .map(|mut book| book.begin(addr, Instant::now()))
        .unwrap_or(false);
    if !should_probe {
        return;
    }
    runtime.spawn(async move {
        let Ok(device) = state.adapter.device(addr) else {
            if let Ok(mut book) = state.discovery.lock() {
                book.fail(addr, Instant::now());
            }
            return;
        };
        let has_fips = device
            .uuids()
            .await
            .ok()
            .flatten()
            .is_some_and(|uuids| uuids.contains(&FIPS_SERVICE_UUID));
        if !has_fips {
            if let Ok(mut book) = state.discovery.lock() {
                book.pending.remove(&addr);
            }
            return;
        }
        if let Ok(addr_type) = device.address_type().await {
            if let Ok(mut map) = state.peer_addr_types.lock() {
                map.insert(addr, addr_type);
            }
        }
        // Serialize GATT connects: Linux/Intel controllers only permit one
        // concurrent LE Create Connection at a time, aborting parallel calls
        // with `le-connection-abort-by-local`.
        let result = {
            let _guard = state.gatt_connect_lock.lock().await;
            tokio::time::timeout(GATT_READ_TIMEOUT, read_gatt_bootstraps(&device)).await
        };
        match result {
            Ok(Ok(bootstraps)) => {
                ble_dbg!(
                    "read_gatt_bootstraps OK addr={addr} count={}",
                    bootstraps.len()
                );
                let completed = state
                    .discovery
                    .lock()
                    .map(|mut book| book.complete(addr))
                    .unwrap_or(false);
                if completed {
                    for (instance_id, bootstrap) in bootstraps {
                        state
                            .bridge
                            .emit_async(FipsBleEvent::PeerDiscovered {
                                peer_token: peer_token_for_characteristic(addr, instance_id),
                                bootstrap,
                            })
                            .await;
                    }
                }
            }
            Ok(Err(err)) => {
                ble_dbg!("read_gatt_bootstraps ERR addr={addr}: {err}");
                if let Ok(mut book) = state.discovery.lock() {
                    book.fail(addr, Instant::now());
                }
            }
            Err(_) => {
                ble_dbg!("read_gatt_bootstraps TIMEOUT addr={addr}");
                if let Ok(mut book) = state.discovery.lock() {
                    book.fail(addr, Instant::now());
                }
            }
        }
    });
}

async fn read_gatt_bootstraps(device: &bluer::Device) -> Result<Vec<(u16, Vec<u8>)>, String> {
    if !device.is_connected().await.unwrap_or(false) {
        match tokio::time::timeout(GATT_CONNECT_TIMEOUT, device.connect()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                if !device.is_connected().await.unwrap_or(false) {
                    return Err(format!("GATT connect failed: {error}"));
                }
            }
            Err(_) => {
                // Cancel BlueZ's pending LE Create Connection so subsequent
                // probes on other devices do not hit `In Progress`.
                let _ = device.disconnect().await;
                return Err("GATT connect timed out".to_string());
            }
        }
    }
    let resolve_deadline = Instant::now() + Duration::from_secs(4);
    while !device.is_services_resolved().await.unwrap_or(false) {
        if Instant::now() >= resolve_deadline {
            break;
        }
        if !device.is_connected().await.unwrap_or(false) {
            return Err("GATT disconnected before services resolved".to_string());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let services = device
        .services()
        .await
        .map_err(|e| format!("GATT services failed: {e}"))?;
    let mut found = Vec::new();
    let mut last_read_err = None;
    for service in services {
        if service.uuid().await.ok() != Some(FIPS_SERVICE_UUID) {
            continue;
        }
        let chars = match service.characteristics().await {
            Ok(chars) => chars,
            Err(err) => {
                last_read_err = Some(format!("GATT characteristics failed: {err}"));
                continue;
            }
        };
        for ch in chars {
            if ch.uuid().await.ok() == Some(FIPS_BOOTSTRAP_CHARACTERISTIC_UUID) {
                match ch.read().await {
                    Ok(bytes) => {
                        found.push((ch.id(), bytes));
                        if found.len() >= DISCOVERY_CAPACITY {
                            return Ok(found);
                        }
                    }
                    Err(err) => {
                        last_read_err = Some(format!("GATT bootstrap read failed: {err}"));
                    }
                }
            }
        }
    }
    if !found.is_empty() {
        Ok(found)
    } else {
        Err(last_read_err
            .unwrap_or_else(|| "FIPS BLE bootstrap characteristic not found".to_string()))
    }
}

async fn resolve_address_type(state: &SharedState, addr: Address) -> AddressType {
    if let Ok(device) = state.adapter.device(addr) {
        if let Ok(addr_type) = device.address_type().await {
            if matches!(addr_type, AddressType::LePublic | AddressType::LeRandom) {
                if let Ok(mut map) = state.peer_addr_types.lock() {
                    map.insert(addr, addr_type);
                }
                return addr_type;
            }
        }
    }
    state
        .peer_addr_types
        .lock()
        .ok()
        .and_then(|map| map.get(&addr).copied())
        .filter(|t| matches!(t, AddressType::LePublic | AddressType::LeRandom))
        .unwrap_or(AddressType::LeRandom)
}

async fn connect_l2cap(
    adapter: &Adapter,
    addr: Address,
    preferred_type: AddressType,
    psm: u16,
) -> Result<(SeqPacket, AddressType), String> {
    let local_bind = adapter
        .address()
        .await
        .map(|local_addr| SocketAddr::new(local_addr, AddressType::LePublic, 0))
        .unwrap_or_else(|_| SocketAddr::any_le());
    let fallback_type = if preferred_type == AddressType::LeRandom {
        AddressType::LePublic
    } else {
        AddressType::LeRandom
    };
    let mut last_err = String::new();
    for addr_type in [preferred_type, fallback_type] {
        let socket = Socket::<SeqPacket>::new_seq_packet()
            .map_err(|e| format!("L2CAP socket failed: {e}"))?;
        socket
            .bind(local_bind)
            .map_err(|e| format!("L2CAP bind failed: {e}"))?;
        let _ = socket.set_recv_mtu(DEFAULT_RECV_MTU);
        let _ = socket.set_security(Security {
            level: SecurityLevel::Low,
            key_size: 0,
        });
        let _ = socket.set_power_forced_active(true);
        let target = SocketAddr::new(addr, addr_type, psm);
        match tokio::time::timeout(Duration::from_secs(10), socket.connect(target)).await {
            Ok(Ok(stream)) => return Ok((stream, addr_type)),
            Ok(Err(error)) => {
                let refused = error.kind() == std::io::ErrorKind::ConnectionRefused;
                last_err = format!("L2CAP connect ({addr_type:?}) failed: {error}");
                if refused {
                    break;
                }
            }
            Err(_) => {
                last_err = format!("L2CAP connect ({addr_type:?}) timed out");
            }
        }
    }
    Err(last_err)
}

async fn register_connection(
    state: Arc<SharedState>,
    runtime: &tokio::runtime::Handle,
    stream: SeqPacket,
    peer_addr: Address,
    peer_addr_type: AddressType,
    outgoing: Option<(u64, String)>,
) {
    if let Ok(mut map) = state.peer_addr_types.lock() {
        map.insert(peer_addr, peer_addr_type);
    }
    let send_mtu = stream
        .send_mtu()
        .unwrap_or(usize::from(DEFAULT_RECV_MTU))
        .clamp(256, usize::from(u16::MAX)) as u16;
    let recv_mtu = stream
        .recv_mtu()
        .unwrap_or(usize::from(DEFAULT_RECV_MTU))
        .clamp(256, usize::from(u16::MAX)) as u16;
    let id = state.next_conn_id.fetch_add(1, Ordering::Relaxed);
    let stream = Arc::new(stream);
    let conn = Arc::new(ActiveConnection {
        stream: stream.clone(),
        peer_addr,
        closed_by_host: AtomicBool::new(false),
        reader_task: Mutex::new(None),
    });
    state.connections.lock().await.insert(id, conn.clone());

    let peer_token = outgoing
        .as_ref()
        .map(|(_, token)| token.clone())
        .unwrap_or_else(|| peer_addr.to_string());
    if let Some((request_id, _)) = outgoing {
        state
            .bridge
            .emit_async(FipsBleEvent::Connected {
                request_id,
                connection_id: id,
                peer_token,
                send_segment_mtu: send_mtu,
                receive_segment_mtu: recv_mtu,
            })
            .await;
    } else {
        state
            .bridge
            .emit_async(FipsBleEvent::IncomingConnection {
                connection_id: id,
                peer_token,
                send_segment_mtu: send_mtu,
                receive_segment_mtu: recv_mtu,
            })
            .await;
    }

    let read_state = state.clone();
    let reader = runtime.spawn(async move {
        let mut buf = vec![0u8; recv_mtu as usize];
        let reason = loop {
            match stream.recv(&mut buf).await {
                Ok(0) => break None,
                Ok(n) => {
                    read_state
                        .bridge
                        .emit_async(FipsBleEvent::BytesReceived {
                            connection_id: id,
                            bytes: buf[..n].to_vec(),
                        })
                        .await;
                }
                Err(error) => break Some(format!("BLE read failed: {error}")),
            }
        };
        close_connection(&read_state, id, false, reason).await;
    });
    if let Ok(mut slot) = conn.reader_task.lock() {
        *slot = Some(reader);
    };
}

async fn close_connection(
    state: &Arc<SharedState>,
    connection_id: u64,
    by_host: bool,
    reason: Option<String>,
) {
    let conn = state.connections.lock().await.remove(&connection_id);
    let Some(conn) = conn else {
        return;
    };
    let host_initiated = by_host || conn.closed_by_host.swap(true, Ordering::AcqRel);
    if let Ok(mut slot) = conn.reader_task.lock() {
        if let Some(handle) = slot.take() {
            handle.abort();
        }
    }
    if !host_initiated {
        ble_dbg!(
            "connection_closed unexpected id={connection_id} addr={} reason={reason:?}",
            conn.peer_addr
        );
        // Unexpected link drop or peer restart: invalidate discovery cache so
        // BlueZ re-reads the peer's bootstrap/PSM and reconnects cleanly.
        if let Ok(mut book) = state.discovery.lock() {
            book.invalidate(conn.peer_addr, REDISCOVERY_COOLDOWN, Instant::now());
        }
    }
    state
        .bridge
        .emit_async(FipsBleEvent::Disconnected {
            connection_id,
            reason,
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_token_round_trips_address_with_and_without_instance_suffix() {
        let addr = Address::new([0x70, 0x5e, 0x2d, 0x72, 0x84, 0x98]);
        let token = peer_token_for_characteristic(addr, 42);
        assert_eq!(token, "70:5E:2D:72:84:98.42");
        assert_eq!(parse_peer_token_address(&token), Some(addr));
        assert_eq!(parse_peer_token_address("70:5E:2D:72:84:98"), Some(addr));
        assert_eq!(parse_peer_token_address("not-an-address"), None);
    }

    #[test]
    fn discovery_book_retries_with_backoff_and_reprobes_after_invalidation() {
        let addr = Address::new([0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
        let t0 = Instant::now();
        let mut book = DiscoveryBook::new();

        assert!(book.begin(addr, t0));
        assert!(!book.begin(addr, t0));
        book.fail(addr, t0);
        assert!(!book.begin(addr, t0 + Duration::from_millis(500)));
        assert!(book.begin(addr, t0 + INITIAL_RETRY_BACKOFF));
        assert!(book.complete(addr));
        assert!(!book.begin(addr, t0 + Duration::from_secs(60)));

        let t_drop = t0 + Duration::from_secs(61);
        book.invalidate(addr, REDISCOVERY_COOLDOWN, t_drop);
        assert!(!book.begin(addr, t_drop + Duration::from_secs(1)));
        assert!(book.begin(addr, t_drop + REDISCOVERY_COOLDOWN));
    }
}
