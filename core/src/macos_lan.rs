//! Native macOS Bonjour (`_fips._udp.`) LAN discovery using `libSystem`'s
//! standard `dns_sd.h` API. Multiplexes registration, browsing, resolution,
//! and address lookup over one shared Unix socket to `mDNSResponder`, sleeping
//! in `poll()` with zero idle CPU usage and zero 55-second blackout windows.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ptr;
use std::sync::{Arc, Mutex};
use std::thread;

use crate::{FfiApp, NearbyLanAdvertisement};

const SERVICE_TYPE: &str = "_fips._udp.";
const K_DNS_SERVICE_FLAGS_ADD: u32 = 0x2;
const K_DNS_SERVICE_FLAGS_SHARE_CONNECTION: u32 = 0x4000;
const K_DNS_SERVICE_PROTOCOL_IPV4: u32 = 0x01;
const K_DNS_SERVICE_PROTOCOL_IPV6: u32 = 0x02;
const MAX_ACTIVE_RESOLVES: usize = 64;

type DNSServiceRef = *mut c_void;
type DNSServiceFlags = u32;
type DNSServiceErrorType = i32;
type DNSServiceProtocol = u32;

type DNSServiceRegisterReply = Option<
    unsafe extern "C" fn(
        sd_ref: DNSServiceRef,
        flags: DNSServiceFlags,
        error_code: DNSServiceErrorType,
        name: *const c_char,
        regtype: *const c_char,
        domain: *const c_char,
        context: *mut c_void,
    ),
>;

type DNSServiceBrowseReply = unsafe extern "C" fn(
    sd_ref: DNSServiceRef,
    flags: DNSServiceFlags,
    interface_index: u32,
    error_code: DNSServiceErrorType,
    service_name: *const c_char,
    regtype: *const c_char,
    reply_domain: *const c_char,
    context: *mut c_void,
);

type DNSServiceResolveReply = unsafe extern "C" fn(
    sd_ref: DNSServiceRef,
    flags: DNSServiceFlags,
    interface_index: u32,
    error_code: DNSServiceErrorType,
    fullname: *const c_char,
    hosttarget: *const c_char,
    port: u16,
    txt_len: u16,
    txt_record: *const u8,
    context: *mut c_void,
);

type DNSServiceGetAddrInfoReply = unsafe extern "C" fn(
    sd_ref: DNSServiceRef,
    flags: DNSServiceFlags,
    interface_index: u32,
    error_code: DNSServiceErrorType,
    hostname: *const c_char,
    address: *const libc::sockaddr,
    ttl: u32,
    context: *mut c_void,
);

extern "C" {
    fn DNSServiceCreateConnection(sd_ref: *mut DNSServiceRef) -> DNSServiceErrorType;
    fn DNSServiceRefSockFD(sd_ref: DNSServiceRef) -> c_int;
    fn DNSServiceProcessResult(sd_ref: DNSServiceRef) -> DNSServiceErrorType;
    fn DNSServiceRefDeallocate(sd_ref: DNSServiceRef);
    fn DNSServiceRegister(
        sd_ref: *mut DNSServiceRef,
        flags: DNSServiceFlags,
        interface_index: u32,
        name: *const c_char,
        regtype: *const c_char,
        domain: *const c_char,
        host: *const c_char,
        port: u16,
        txt_len: u16,
        txt_record: *const c_void,
        callback: DNSServiceRegisterReply,
        context: *mut c_void,
    ) -> DNSServiceErrorType;
    fn DNSServiceBrowse(
        sd_ref: *mut DNSServiceRef,
        flags: DNSServiceFlags,
        interface_index: u32,
        regtype: *const c_char,
        domain: *const c_char,
        callback: DNSServiceBrowseReply,
        context: *mut c_void,
    ) -> DNSServiceErrorType;
    fn DNSServiceResolve(
        sd_ref: *mut DNSServiceRef,
        flags: DNSServiceFlags,
        interface_index: u32,
        name: *const c_char,
        regtype: *const c_char,
        domain: *const c_char,
        callback: DNSServiceResolveReply,
        context: *mut c_void,
    ) -> DNSServiceErrorType;
    fn DNSServiceGetAddrInfo(
        sd_ref: *mut DNSServiceRef,
        flags: DNSServiceFlags,
        interface_index: u32,
        protocol: DNSServiceProtocol,
        hostname: *const c_char,
        callback: DNSServiceGetAddrInfoReply,
        context: *mut c_void,
    ) -> DNSServiceErrorType;
}

enum Command {
    SetAdvertisement(Option<NearbyLanAdvertisement>),
    Stop,
}

pub struct MacosNearbyLan {
    app: Arc<FfiApp>,
    tx: flume::Sender<Command>,
    wake_write_fd: Mutex<Option<c_int>>,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
}

impl MacosNearbyLan {
    pub fn start(app: Arc<FfiApp>) -> Option<Self> {
        let mut fds = [0 as c_int; 2];
        // SAFETY: `fds` is a valid 2-int buffer for `pipe`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        let wake_read_fd = fds[0];
        let wake_write_fd = fds[1];
        // SAFETY: configuring non-blocking flag on newly created pipe ends.
        unsafe {
            libc::fcntl(wake_read_fd, libc::F_SETFL, libc::O_NONBLOCK);
            libc::fcntl(wake_write_fd, libc::F_SETFL, libc::O_NONBLOCK);
        }

        let mut shared: DNSServiceRef = ptr::null_mut();
        // SAFETY: `DNSServiceCreateConnection` initializes `shared` on return code 0.
        if unsafe { DNSServiceCreateConnection(&mut shared) } != 0 || shared.is_null() {
            // SAFETY: close both pipe descriptors on failure.
            unsafe {
                libc::close(wake_read_fd);
                libc::close(wake_write_fd);
            }
            return None;
        }
        // SAFETY: deallocate probe connection; the worker owns its own connection.
        unsafe { DNSServiceRefDeallocate(shared) };

        let (tx, rx) = flume::unbounded();
        let worker_app = app.clone();
        let worker = thread::Builder::new()
            .name("iris-macos-lan".to_string())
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

impl Drop for MacosNearbyLan {
    fn drop(&mut self) {
        self.stop();
    }
}

type InstanceKey = (String, u32);

struct ActiveResolve {
    sd_ref: DNSServiceRef,
    context: *mut ResolveCtx,
}

struct ActiveAddrLookup {
    sd_ref: DNSServiceRef,
    context: *mut AddrCtx,
}

struct ResolveCtx {
    worker: *mut WorkerState,
    key: InstanceKey,
}

struct AddrCtx {
    worker: *mut WorkerState,
    key: InstanceKey,
    npub: String,
    port: u16,
}

struct ResolvedInstance {
    npub: String,
    addresses: BTreeSet<SocketAddr>,
}

struct WorkerState {
    app: Arc<FfiApp>,
    shared: DNSServiceRef,
    register_ref: DNSServiceRef,
    browse_ref: DNSServiceRef,
    current_advert: Option<NearbyLanAdvertisement>,
    resolves: BTreeMap<InstanceKey, ActiveResolve>,
    addr_lookups: BTreeMap<InstanceKey, ActiveAddrLookup>,
    instances: BTreeMap<InstanceKey, ResolvedInstance>,
    peer_instances: BTreeMap<String, BTreeSet<InstanceKey>>,
}

impl WorkerState {
    fn clear_operations(&mut self) {
        for (_, lookup) in std::mem::take(&mut self.addr_lookups) {
            // SAFETY: subordinate ref deallocated before parent shared ref.
            unsafe {
                DNSServiceRefDeallocate(lookup.sd_ref);
                drop(Box::from_raw(lookup.context));
            }
        }
        for (_, resolve) in std::mem::take(&mut self.resolves) {
            // SAFETY: subordinate ref deallocated before parent shared ref.
            unsafe {
                DNSServiceRefDeallocate(resolve.sd_ref);
                drop(Box::from_raw(resolve.context));
            }
        }
        if !self.browse_ref.is_null() {
            // SAFETY: subordinate ref deallocated before parent shared ref.
            unsafe { DNSServiceRefDeallocate(self.browse_ref) };
            self.browse_ref = ptr::null_mut();
        }
        if !self.register_ref.is_null() {
            // SAFETY: subordinate ref deallocated before parent shared ref.
            unsafe { DNSServiceRefDeallocate(self.register_ref) };
            self.register_ref = ptr::null_mut();
        }
        let previous_npubs: Vec<String> = self.peer_instances.keys().cloned().collect();
        self.instances.clear();
        self.peer_instances.clear();
        for npub in previous_npubs {
            self.app.remove_nearby_lan_peer(npub);
        }
    }

    fn apply_advertisement(&mut self, advertisement: Option<NearbyLanAdvertisement>) {
        if self.current_advert == advertisement {
            return;
        }
        self.clear_operations();
        self.current_advert = advertisement.clone();
        let Some(advert) = advertisement else {
            return;
        };
        if advert.udp_port == 0 || advert.npub.is_empty() {
            return;
        }
        let label_len = advert.npub.len().min(16);
        let instance_name = format!("fips-{}", &advert.npub[..label_len]);
        let Ok(c_name) = CString::new(instance_name) else {
            return;
        };
        let Ok(c_type) = CString::new(SERVICE_TYPE) else {
            return;
        };
        let txt = encode_txt_record(&advert);
        let mut reg_ref = self.shared;
        // SAFETY: `reg_ref` is a copy of `self.shared` with `kDNSServiceFlagsShareConnection`.
        let reg_err = unsafe {
            DNSServiceRegister(
                &mut reg_ref,
                K_DNS_SERVICE_FLAGS_SHARE_CONNECTION,
                0,
                c_name.as_ptr(),
                c_type.as_ptr(),
                ptr::null(),
                ptr::null(),
                advert.udp_port.to_be(),
                txt.len() as u16,
                if txt.is_empty() {
                    ptr::null()
                } else {
                    txt.as_ptr().cast::<c_void>()
                },
                None,
                ptr::null_mut(),
            )
        };
        if reg_err == 0 {
            self.register_ref = reg_ref;
        }

        let mut browse_ref = self.shared;
        let self_ptr = (self as *mut WorkerState).cast::<c_void>();
        // SAFETY: `self` stays pinned in a `Box<WorkerState>` for the entire thread lifetime.
        let browse_err = unsafe {
            DNSServiceBrowse(
                &mut browse_ref,
                K_DNS_SERVICE_FLAGS_SHARE_CONNECTION,
                0,
                c_type.as_ptr(),
                ptr::null(),
                on_browse,
                self_ptr,
            )
        };
        if browse_err == 0 {
            self.browse_ref = browse_ref;
        }
    }

    fn remove_instance(&mut self, key: &InstanceKey) {
        if let Some(lookup) = self.addr_lookups.remove(key) {
            // SAFETY: subordinate ref deallocated cleanly.
            unsafe {
                DNSServiceRefDeallocate(lookup.sd_ref);
                drop(Box::from_raw(lookup.context));
            }
        }
        if let Some(resolve) = self.resolves.remove(key) {
            // SAFETY: subordinate ref deallocated cleanly.
            unsafe {
                DNSServiceRefDeallocate(resolve.sd_ref);
                drop(Box::from_raw(resolve.context));
            }
        }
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
    let mut shared: DNSServiceRef = ptr::null_mut();
    // SAFETY: creates the single shared mDNSResponder Unix socket for this worker thread.
    if unsafe { DNSServiceCreateConnection(&mut shared) } != 0 || shared.is_null() {
        // SAFETY: close wake pipe read end before exit.
        unsafe { libc::close(wake_read_fd) };
        return;
    }

    let mut state = Box::new(WorkerState {
        app,
        shared,
        register_ref: ptr::null_mut(),
        browse_ref: ptr::null_mut(),
        current_advert: None,
        resolves: BTreeMap::new(),
        addr_lookups: BTreeMap::new(),
        instances: BTreeMap::new(),
        peer_instances: BTreeMap::new(),
    });

    let mut running = true;
    while running {
        while let Ok(command) = rx.try_recv() {
            match command {
                Command::SetAdvertisement(advert) => state.apply_advertisement(advert),
                Command::Stop => {
                    running = false;
                    break;
                }
            }
        }
        if !running {
            break;
        }
        // SAFETY: `state.shared` is valid for the duration of the loop.
        let dns_fd = unsafe { DNSServiceRefSockFD(state.shared) };
        if dns_fd < 0 {
            break;
        }
        let mut poll_fds = [
            libc::pollfd {
                fd: wake_read_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: dns_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `poll_fds` has length 2; blocks in kernel until Bonjour event or command.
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
        if (poll_fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            // SAFETY: `state` is heap-pinned in `Box` and callbacks run synchronously on this thread.
            if unsafe { DNSServiceProcessResult(state.shared) } != 0 {
                break;
            }
        }
    }

    state.clear_operations();
    // SAFETY: all subordinate refs have been deallocated; now close shared connection and wake pipe.
    unsafe {
        DNSServiceRefDeallocate(state.shared);
        libc::close(wake_read_fd);
    }
}

unsafe extern "C" fn on_browse(
    _sd_ref: DNSServiceRef,
    flags: DNSServiceFlags,
    interface_index: u32,
    error_code: DNSServiceErrorType,
    service_name: *const c_char,
    regtype: *const c_char,
    reply_domain: *const c_char,
    context: *mut c_void,
) {
    if error_code != 0
        || service_name.is_null()
        || regtype.is_null()
        || reply_domain.is_null()
        || context.is_null()
    {
        return;
    }
    let state = &mut *context.cast::<WorkerState>();
    let Ok(name) = CStr::from_ptr(service_name).to_str() else {
        return;
    };
    let key = (name.to_string(), interface_index);
    if (flags & K_DNS_SERVICE_FLAGS_ADD) == 0 {
        state.remove_instance(&key);
        return;
    }
    if state.resolves.contains_key(&key) || state.resolves.len() >= MAX_ACTIVE_RESOLVES {
        return;
    }
    let ctx = Box::into_raw(Box::new(ResolveCtx {
        worker: state as *mut WorkerState,
        key: key.clone(),
    }));
    let mut resolve_ref = state.shared;
    let err = DNSServiceResolve(
        &mut resolve_ref,
        K_DNS_SERVICE_FLAGS_SHARE_CONNECTION,
        interface_index,
        service_name,
        regtype,
        reply_domain,
        on_resolve,
        ctx.cast::<c_void>(),
    );
    if err == 0 {
        state.resolves.insert(
            key,
            ActiveResolve {
                sd_ref: resolve_ref,
                context: ctx,
            },
        );
    } else {
        drop(Box::from_raw(ctx));
    }
}

unsafe extern "C" fn on_resolve(
    _sd_ref: DNSServiceRef,
    _flags: DNSServiceFlags,
    interface_index: u32,
    error_code: DNSServiceErrorType,
    _fullname: *const c_char,
    hosttarget: *const c_char,
    port_be: u16,
    txt_len: u16,
    txt_record: *const u8,
    context: *mut c_void,
) {
    if context.is_null() {
        return;
    }
    let ctx = &*context.cast::<ResolveCtx>();
    let state = &mut *ctx.worker;
    let key = ctx.key.clone();
    // One-shot resolve completed; stop resolving further updates for this browse hit.
    if let Some(resolve) = state.resolves.remove(&key) {
        DNSServiceRefDeallocate(resolve.sd_ref);
        drop(Box::from_raw(resolve.context));
    }
    if error_code != 0 || hosttarget.is_null() {
        return;
    }
    let port = u16::from_be(port_be);
    if port == 0 {
        return;
    }
    let txt = if txt_record.is_null() || txt_len == 0 {
        &[][..]
    } else {
        std::slice::from_raw_parts(txt_record, txt_len as usize)
    };
    let parsed = parse_txt_record(txt);
    let Some(npub) = parsed.get("npub").cloned() else {
        return;
    };
    let Some(advert) = state.current_advert.as_ref() else {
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
    if let Some(existing) = state.addr_lookups.remove(&key) {
        DNSServiceRefDeallocate(existing.sd_ref);
        drop(Box::from_raw(existing.context));
    }
    state.instances.insert(
        key.clone(),
        ResolvedInstance {
            npub: npub.clone(),
            addresses: BTreeSet::new(),
        },
    );
    state
        .peer_instances
        .entry(npub.clone())
        .or_default()
        .insert(key.clone());

    let addr_ctx = Box::into_raw(Box::new(AddrCtx {
        worker: state as *mut WorkerState,
        key: key.clone(),
        npub,
        port,
    }));
    let mut addr_ref = state.shared;
    let err = DNSServiceGetAddrInfo(
        &mut addr_ref,
        K_DNS_SERVICE_FLAGS_SHARE_CONNECTION,
        interface_index,
        K_DNS_SERVICE_PROTOCOL_IPV4 | K_DNS_SERVICE_PROTOCOL_IPV6,
        hosttarget,
        on_addr_info,
        addr_ctx.cast::<c_void>(),
    );
    if err == 0 {
        state.addr_lookups.insert(
            key,
            ActiveAddrLookup {
                sd_ref: addr_ref,
                context: addr_ctx,
            },
        );
    } else {
        drop(Box::from_raw(addr_ctx));
    }
}

unsafe extern "C" fn on_addr_info(
    _sd_ref: DNSServiceRef,
    flags: DNSServiceFlags,
    _interface_index: u32,
    error_code: DNSServiceErrorType,
    _hostname: *const c_char,
    address: *const libc::sockaddr,
    _ttl: u32,
    context: *mut c_void,
) {
    if error_code != 0 || address.is_null() || context.is_null() {
        return;
    }
    let ctx = &*context.cast::<AddrCtx>();
    let state = &mut *ctx.worker;
    let Some(ip) = sockaddr_to_ip(address) else {
        return;
    };
    if !crate::local_interfaces::is_local_ip(ip) {
        return;
    }
    let sock_addr = SocketAddr::new(ip, ctx.port);
    let Some(instance) = state.instances.get_mut(&ctx.key) else {
        return;
    };
    if (flags & K_DNS_SERVICE_FLAGS_ADD) != 0 {
        if instance.addresses.insert(sock_addr) {
            let npub = ctx.npub.clone();
            state.report_peer(&npub);
        }
    } else if instance.addresses.remove(&sock_addr) {
        let npub = ctx.npub.clone();
        state.report_peer(&npub);
    }
}

unsafe fn sockaddr_to_ip(addr: *const libc::sockaddr) -> Option<IpAddr> {
    match (*addr).sa_family as i32 {
        libc::AF_INET => {
            let addr_in = &*addr.cast::<libc::sockaddr_in>();
            Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(
                addr_in.sin_addr.s_addr,
            ))))
        }
        libc::AF_INET6 => {
            let addr_in6 = &*addr.cast::<libc::sockaddr_in6>();
            Some(IpAddr::V6(Ipv6Addr::from(addr_in6.sin6_addr.s6_addr)))
        }
        _ => None,
    }
}

pub(crate) fn encode_txt_record(advert: &NearbyLanAdvertisement) -> Vec<u8> {
    let mut out = Vec::new();
    push_txt_entry(&mut out, "npub", &advert.npub);
    if !advert.scope.is_empty() {
        push_txt_entry(&mut out, "scope", &advert.scope);
    }
    push_txt_entry(&mut out, "v", &advert.protocol_version.to_string());
    out
}

fn push_txt_entry(out: &mut Vec<u8>, key: &str, value: &str) {
    let entry = format!("{key}={value}");
    if entry.len() <= u8::MAX as usize {
        out.push(entry.len() as u8);
        out.extend_from_slice(entry.as_bytes());
    }
}

pub(crate) fn parse_txt_record(raw: &[u8]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut i = 0;
    while let Some(&len_byte) = raw.get(i) {
        let len = len_byte as usize;
        i += 1;
        if len == 0 {
            break;
        }
        let Some(slice) = raw.get(i..i + len) else {
            break;
        };
        if let Ok(entry) = std::str::from_utf8(slice) {
            if let Some((key, value)) = entry.split_once('=') {
                map.insert(key.to_string(), value.to_string());
            }
        }
        i += len;
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn txt_record_round_trips_fips_lan_fields() {
        let advert = NearbyLanAdvertisement {
            npub: "npub1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqw2l5n8".to_string(),
            scope: "iris-chat-nearby-v1".to_string(),
            udp_port: 54321,
            protocol_version: 1,
        };
        let encoded = encode_txt_record(&advert);
        let decoded = parse_txt_record(&encoded);
        assert_eq!(decoded.get("npub"), Some(&advert.npub));
        assert_eq!(decoded.get("scope"), Some(&advert.scope));
        assert_eq!(decoded.get("v").map(String::as_str), Some("1"));
    }
}
