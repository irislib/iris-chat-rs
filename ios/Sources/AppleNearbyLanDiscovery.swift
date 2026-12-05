#if os(iOS) || os(macOS)
import dnssd
import Foundation

/// Native Apple Bonjour (`_fips._udp.`) LAN publisher and browser backed by
/// `mDNSResponder` via `dnssd` + `DNSServiceSetDispatchQueue`.
///
/// Works on both physical iPhone (using `NSBonjourServices` in `Info.plist`,
/// requiring no restricted multicast entitlement) and macOS, with continuous
/// discovery (no 55-second blackout windows) and zero idle CPU wakeups.
final class AppleNearbyLanDiscovery: @unchecked Sendable {
    private static let serviceType = "_fips._udp."
    private static let maxActiveResolves = 64

    fileprivate struct InstanceKey: Hashable {
        let name: String
        let interfaceIndex: UInt32
    }

    private struct ResolvedInstance {
        let npub: String
        var addresses: Set<String>
    }

    fileprivate final class ResolveContext {
        unowned let owner: AppleNearbyLanDiscovery
        let key: InstanceKey
        init(owner: AppleNearbyLanDiscovery, key: InstanceKey) {
            self.owner = owner
            self.key = key
        }
    }

    fileprivate final class AddrContext {
        unowned let owner: AppleNearbyLanDiscovery
        let key: InstanceKey
        let npub: String
        let port: UInt16
        init(owner: AppleNearbyLanDiscovery, key: InstanceKey, npub: String, port: UInt16) {
            self.owner = owner
            self.key = key
            self.npub = npub
            self.port = port
        }
    }

    private let queue = DispatchQueue(label: "to.iris.chat.nearby.lan", qos: .utility)
    private let setNativeActive: @Sendable (Bool) -> Void
    private let reportPeer: @Sendable (String, [String]) -> Void
    private let removePeer: @Sendable (String) -> Void

    private var started = false
    private var paused = false
    private var stopped = false
    private var desiredAdvertisement: NearbyLanAdvertisement?
    private var activeAdvertisement: NearbyLanAdvertisement?

    private var sharedRef: DNSServiceRef?
    private var registerRef: DNSServiceRef?
    private var browseRef: DNSServiceRef?
    private var resolves: [InstanceKey: (ref: DNSServiceRef, context: Unmanaged<ResolveContext>)] = [:]
    private var addrLookups: [InstanceKey: (ref: DNSServiceRef, context: Unmanaged<AddrContext>)] = [:]
    private var instances: [InstanceKey: ResolvedInstance] = [:]
    private var peerInstances: [String: Set<InstanceKey>] = [:]

    init(
        setNativeActive: @escaping @Sendable (Bool) -> Void,
        reportPeer: @escaping @Sendable (String, [String]) -> Void,
        removePeer: @escaping @Sendable (String) -> Void
    ) {
        self.setNativeActive = setNativeActive
        self.reportPeer = reportPeer
        self.removePeer = removePeer
    }

    func start() {
        queue.async { [weak self] in
            guard let self, !self.stopped, !self.started else { return }
            self.started = true
            self.setNativeActive(true)
            self.reconcileOnQueue()
        }
    }

    func updateAdvertisement(_ advertisement: NearbyLanAdvertisement?) {
        queue.async { [weak self] in
            guard let self, !self.stopped else { return }
            self.desiredAdvertisement = advertisement
            self.reconcileOnQueue()
        }
    }

    func pause() {
        queue.async { [weak self] in
            guard let self, !self.stopped, !self.paused else { return }
            self.paused = true
            self.reconcileOnQueue()
        }
    }

    func resume() {
        queue.async { [weak self] in
            guard let self, !self.stopped, self.paused else { return }
            self.paused = false
            self.reconcileOnQueue()
        }
    }

    func stop() {
        queue.sync {
            guard !stopped else { return }
            stopped = true
            desiredAdvertisement = nil
            tearDownAllOnQueue()
            if started {
                started = false
                setNativeActive(false)
            }
        }
    }

    deinit {
        if !stopped {
            tearDownAllOnQueue()
        }
    }

    private func reconcileOnQueue() {
        let target: NearbyLanAdvertisement? = (started && !paused && !stopped) ? desiredAdvertisement : nil
        guard activeAdvertisement != target else { return }
        tearDownAllOnQueue()
        activeAdvertisement = target
        guard let advert = target, advert.udpPort != 0, !advert.npub.isEmpty else { return }

        var shared: DNSServiceRef?
        let createErr = DNSServiceCreateConnection(&shared)
        guard createErr == kDNSServiceErr_NoError, let shared else { return }
        let queueErr = DNSServiceSetDispatchQueue(shared, queue)
        guard queueErr == kDNSServiceErr_NoError else {
            DNSServiceRefDeallocate(shared)
            return
        }
        sharedRef = shared

        let label = "fips-\(advert.npub.prefix(16))"
        let txtData = Self.encodeTxtRecord(advert)
        var regRef: DNSServiceRef? = shared
        let regErr: DNSServiceErrorType = txtData.withUnsafeBytes { rawBuffer in
            DNSServiceRegister(
                &regRef,
                DNSServiceFlags(kDNSServiceFlagsShareConnection),
                0,
                label,
                Self.serviceType,
                nil,
                nil,
                advert.udpPort.bigEndian,
                UInt16(rawBuffer.count),
                rawBuffer.baseAddress,
                nil,
                nil
            )
        }
        if regErr == kDNSServiceErr_NoError {
            registerRef = regRef
        }

        var browse: DNSServiceRef? = shared
        let ownerPtr = Unmanaged.passUnretained(self).toOpaque()
        let browseErr = DNSServiceBrowse(
            &browse,
            DNSServiceFlags(kDNSServiceFlagsShareConnection),
            0,
            Self.serviceType,
            nil,
            appleLanBrowseCallback,
            ownerPtr
        )
        if browseErr == kDNSServiceErr_NoError {
            browseRef = browse
        }
    }

    private func tearDownAllOnQueue() {
        for (_, entry) in addrLookups {
            DNSServiceRefDeallocate(entry.ref)
            entry.context.release()
        }
        addrLookups.removeAll()
        for (_, entry) in resolves {
            DNSServiceRefDeallocate(entry.ref)
            entry.context.release()
        }
        resolves.removeAll()
        if let browseRef {
            DNSServiceRefDeallocate(browseRef)
            self.browseRef = nil
        }
        if let registerRef {
            DNSServiceRefDeallocate(registerRef)
            self.registerRef = nil
        }
        if let sharedRef {
            DNSServiceRefDeallocate(sharedRef)
            self.sharedRef = nil
        }
        let previousPeers = Array(peerInstances.keys)
        instances.removeAll()
        peerInstances.removeAll()
        activeAdvertisement = nil
        for npub in previousPeers {
            removePeer(npub)
        }
    }

    fileprivate func handleBrowse(
        flags: DNSServiceFlags,
        interfaceIndex: UInt32,
        errorCode: DNSServiceErrorType,
        serviceName: UnsafePointer<CChar>?,
        regtype: UnsafePointer<CChar>?,
        replyDomain: UnsafePointer<CChar>?
    ) {
        guard errorCode == kDNSServiceErr_NoError,
              let serviceName, let regtype, let replyDomain,
              let shared = sharedRef else { return }
        let name = String(cString: serviceName)
        let key = InstanceKey(name: name, interfaceIndex: interfaceIndex)
        if (flags & DNSServiceFlags(kDNSServiceFlagsAdd)) == 0 {
            removeInstanceOnQueue(key)
            return
        }
        guard resolves[key] == nil, resolves.count < Self.maxActiveResolves else { return }
        let ctx = Unmanaged.passRetained(ResolveContext(owner: self, key: key))
        var resolveRef: DNSServiceRef? = shared
        let err = DNSServiceResolve(
            &resolveRef,
            DNSServiceFlags(kDNSServiceFlagsShareConnection),
            interfaceIndex,
            serviceName,
            regtype,
            replyDomain,
            appleLanResolveCallback,
            ctx.toOpaque()
        )
        if err == kDNSServiceErr_NoError, let resolveRef {
            resolves[key] = (resolveRef, ctx)
        } else {
            ctx.release()
        }
    }

    fileprivate func handleResolve(
        key: InstanceKey,
        interfaceIndex: UInt32,
        errorCode: DNSServiceErrorType,
        hosttarget: UnsafePointer<CChar>?,
        portBE: UInt16,
        txtLen: UInt16,
        txtRecord: UnsafePointer<UInt8>?
    ) {
        if let entry = resolves.removeValue(forKey: key) {
            DNSServiceRefDeallocate(entry.ref)
            entry.context.release()
        }
        guard errorCode == kDNSServiceErr_NoError,
              let hosttarget,
              let shared = sharedRef,
              let advert = activeAdvertisement else { return }
        let port = UInt16(bigEndian: portBE)
        guard port != 0 else { return }

        let txt: Data = if let txtRecord, txtLen > 0 {
            Data(bytes: txtRecord, count: Int(txtLen))
        } else {
            Data()
        }
        let parsed = Self.parseTxtRecord(txt)
        guard let npub = parsed["npub"], !npub.isEmpty, npub != advert.npub else { return }
        if !advert.scope.isEmpty, parsed["scope"] != advert.scope {
            return
        }

        if let existing = addrLookups.removeValue(forKey: key) {
            DNSServiceRefDeallocate(existing.ref)
            existing.context.release()
        }
        instances[key] = ResolvedInstance(npub: npub, addresses: [])
        peerInstances[npub, default: []].insert(key)

        let ctx = Unmanaged.passRetained(AddrContext(owner: self, key: key, npub: npub, port: port))
        var addrRef: DNSServiceRef? = shared
        let err = DNSServiceGetAddrInfo(
            &addrRef,
            DNSServiceFlags(kDNSServiceFlagsShareConnection),
            interfaceIndex,
            DNSServiceProtocol(kDNSServiceProtocol_IPv4 | kDNSServiceProtocol_IPv6),
            hosttarget,
            appleLanAddrCallback,
            ctx.toOpaque()
        )
        if err == kDNSServiceErr_NoError, let addrRef {
            addrLookups[key] = (addrRef, ctx)
        } else {
            ctx.release()
        }
    }

    fileprivate func handleAddrInfo(
        context: AddrContext,
        flags: DNSServiceFlags,
        errorCode: DNSServiceErrorType,
        address: UnsafePointer<sockaddr>?
    ) {
        guard errorCode == kDNSServiceErr_NoError,
              let address,
              let formatted = Self.formatSocketAddress(address, port: context.port),
              var instance = instances[context.key] else { return }
        let isAdd = (flags & DNSServiceFlags(kDNSServiceFlagsAdd)) != 0
        let changed: Bool
        if isAdd {
            changed = instance.addresses.insert(formatted).inserted
        } else {
            changed = instance.addresses.remove(formatted) != nil
        }
        if changed {
            instances[context.key] = instance
            reportPeerOnQueue(context.npub)
        }
    }

    private func removeInstanceOnQueue(_ key: InstanceKey) {
        if let entry = addrLookups.removeValue(forKey: key) {
            DNSServiceRefDeallocate(entry.ref)
            entry.context.release()
        }
        if let entry = resolves.removeValue(forKey: key) {
            DNSServiceRefDeallocate(entry.ref)
            entry.context.release()
        }
        guard let removed = instances.removeValue(forKey: key) else { return }
        var keys = peerInstances[removed.npub] ?? []
        keys.remove(key)
        if keys.isEmpty {
            peerInstances.removeValue(forKey: removed.npub)
            removePeer(removed.npub)
        } else {
            peerInstances[removed.npub] = keys
            reportPeerOnQueue(removed.npub)
        }
    }

    private func reportPeerOnQueue(_ npub: String) {
        guard let keys = peerInstances[npub] else { return }
        var addrs: [String] = []
        for key in keys {
            if let instance = instances[key] {
                addrs.append(contentsOf: instance.addresses)
            }
        }
        if !addrs.isEmpty {
            reportPeer(npub, addrs)
        }
    }

    static func encodeTxtRecord(_ advert: NearbyLanAdvertisement) -> Data {
        var data = Data()
        func append(_ key: String, _ value: String) {
            let bytes = Array("\(key)=\(value)".utf8)
            guard bytes.count <= 255 else { return }
            data.append(UInt8(bytes.count))
            data.append(contentsOf: bytes)
        }
        append("npub", advert.npub)
        if !advert.scope.isEmpty {
            append("scope", advert.scope)
        }
        append("v", String(advert.protocolVersion))
        return data
    }

    static func parseTxtRecord(_ data: Data) -> [String: String] {
        var result: [String: String] = [:]
        var index = data.startIndex
        while index < data.endIndex {
            let length = Int(data[index])
            index = data.index(after: index)
            guard length > 0, data.distance(from: index, to: data.endIndex) >= length else { break }
            let end = data.index(index, offsetBy: length)
            if let entry = String(data: data[index..<end], encoding: .utf8),
               let eq = entry.firstIndex(of: "=") {
                let key = String(entry[..<eq])
                let value = String(entry[entry.index(after: eq)...])
                result[key] = value
            }
            index = end
        }
        return result
    }

    private static func formatSocketAddress(_ sa: UnsafePointer<sockaddr>, port: UInt16) -> String? {
        let family = Int32(sa.pointee.sa_family)
        switch family {
        case AF_INET:
            return sa.withMemoryRebound(to: sockaddr_in.self, capacity: 1) { sin in
                var addr = sin.pointee.sin_addr
                var buf = [CChar](repeating: 0, count: Int(INET_ADDRSTRLEN))
                guard inet_ntop(AF_INET, &addr, &buf, socklen_t(INET_ADDRSTRLEN)) != nil else {
                    return nil
                }
                return "\(String(cString: buf)):\(port)"
            }
        case AF_INET6:
            return sa.withMemoryRebound(to: sockaddr_in6.self, capacity: 1) { sin6 in
                var addr = sin6.pointee.sin6_addr
                var buf = [CChar](repeating: 0, count: Int(INET6_ADDRSTRLEN))
                guard inet_ntop(AF_INET6, &addr, &buf, socklen_t(INET6_ADDRSTRLEN)) != nil else {
                    return nil
                }
                return "[\(String(cString: buf))]:\(port)"
            }
        default:
            return nil
        }
    }
}

private func appleLanBrowseCallback(
    _ sdRef: DNSServiceRef?,
    _ flags: DNSServiceFlags,
    _ interfaceIndex: UInt32,
    _ errorCode: DNSServiceErrorType,
    _ serviceName: UnsafePointer<CChar>?,
    _ regtype: UnsafePointer<CChar>?,
    _ replyDomain: UnsafePointer<CChar>?,
    _ context: UnsafeMutableRawPointer?
) {
    guard let context else { return }
    let owner = Unmanaged<AppleNearbyLanDiscovery>.fromOpaque(context).takeUnretainedValue()
    owner.handleBrowse(
        flags: flags,
        interfaceIndex: interfaceIndex,
        errorCode: errorCode,
        serviceName: serviceName,
        regtype: regtype,
        replyDomain: replyDomain
    )
}

private func appleLanResolveCallback(
    _ sdRef: DNSServiceRef?,
    _ flags: DNSServiceFlags,
    _ interfaceIndex: UInt32,
    _ errorCode: DNSServiceErrorType,
    _ fullname: UnsafePointer<CChar>?,
    _ hosttarget: UnsafePointer<CChar>?,
    _ port: UInt16,
    _ txtLen: UInt16,
    _ txtRecord: UnsafePointer<UInt8>?,
    _ context: UnsafeMutableRawPointer?
) {
    guard let context else { return }
    let ctx = Unmanaged<AppleNearbyLanDiscovery.ResolveContext>.fromOpaque(context).takeUnretainedValue()
    ctx.owner.handleResolve(
        key: ctx.key,
        interfaceIndex: interfaceIndex,
        errorCode: errorCode,
        hosttarget: hosttarget,
        portBE: port,
        txtLen: txtLen,
        txtRecord: txtRecord
    )
}

private func appleLanAddrCallback(
    _ sdRef: DNSServiceRef?,
    _ flags: DNSServiceFlags,
    _ interfaceIndex: UInt32,
    _ errorCode: DNSServiceErrorType,
    _ hostname: UnsafePointer<CChar>?,
    _ address: UnsafePointer<sockaddr>?,
    _ ttl: UInt32,
    _ context: UnsafeMutableRawPointer?
) {
    guard let context else { return }
    let ctx = Unmanaged<AppleNearbyLanDiscovery.AddrContext>.fromOpaque(context).takeUnretainedValue()
    ctx.owner.handleAddrInfo(
        context: ctx,
        flags: flags,
        errorCode: errorCode,
        address: address
    )
}
#endif
