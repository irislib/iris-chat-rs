import Foundation

// Discovery can fail before FIPS receives a peer candidate and can apply its
// connection backoff. Bound those GATT retries separately and report each
// successful discovery once. Re-emitting unchanged ads makes FIPS reopen links
// it deliberately closed after selecting another transport.
struct AppleBleBootstrapDiscovery {
    private var pending: [UUID: TimeInterval] = [:]
    private var resolved: Set<UUID> = []
    private struct Failure {
        let delay: TimeInterval
        let retryAt: TimeInterval
    }
    private var failures: [UUID: Failure] = [:]

    func nextWakeupAt(allowing canRead: (UUID) -> Bool = { _ in true }) -> TimeInterval? {
        [pending.values.min(), nextRetryAt(allowing: canRead)].compactMap { $0 }.min()
    }

    func wakeupDelay(
        now: TimeInterval,
        drainedAt: TimeInterval? = nil,
        allowing canRead: (UUID) -> Bool = { _ in true }
    ) -> TimeInterval? {
        guard let wakeupAt = nextWakeupAt(allowing: canRead) else { return nil }
        let delay = max(0, wakeupAt - now)
        if let drainedAt, wakeupAt <= drainedAt {
            // Never re-arm a zero-delay main-queue wakeup for an entry that was
            // already due at `drainedAt` and remained unconsumed.
            return max(delay, 1)
        }
        return delay
    }

    mutating func expirePending(now: TimeInterval) -> [UUID] {
        let expired = pending.filter { $0.value <= now }.map(\.key)
        for identifier in expired { fail(identifier, now: now) }
        return expired
    }

    func nextRetryAt(allowing canRead: (UUID) -> Bool = { _ in true }) -> TimeInterval? {
        guard pending.count < 64 else { return nil }
        var earliest: TimeInterval?
        for (identifier, failure) in failures {
            guard pending[identifier] == nil, !resolved.contains(identifier), canRead(identifier) else {
                continue
            }
            if let current = earliest {
                if failure.retryAt < current { earliest = failure.retryAt }
            } else {
                earliest = failure.retryAt
            }
        }
        return earliest
    }

    func dueRetries(now: TimeInterval, allowing canRead: (UUID) -> Bool = { _ in true }) -> [UUID] {
        guard pending.count < 64 else { return [] }
        var due: [UUID] = []
        for (identifier, failure) in failures {
            if pending[identifier] == nil,
               !resolved.contains(identifier),
               failure.retryAt <= now,
               canRead(identifier) {
                due.append(identifier)
            }
        }
        return due
    }

    func isPending(_ identifier: UUID) -> Bool {
        pending[identifier] != nil
    }

    mutating func begin(
        _ identifier: UUID,
        refresh: Bool = false,
        canRead: Bool = true,
        now: TimeInterval = ProcessInfo.processInfo.systemUptime
    ) -> Bool {
        if refresh {
            resolved.remove(identifier)
        }
        guard pending[identifier] == nil else { return false }
        guard !resolved.contains(identifier) else { return false }
        guard canRead else {
            if failures[identifier] == nil {
                failures[identifier] = Failure(delay: 0, retryAt: 0)
            }
            return false
        }
        if let failure = failures[identifier], now < failure.retryAt { return false }
        guard pending.count < 64 else { return false }
        // CoreBluetooth does not guarantee a connect/service/read callback when
        // the peripheral disappears. Keep a deadline even when all slots fill.
        pending[identifier] = now + 15
        return true
    }

    @discardableResult
    mutating func complete(_ identifier: UUID) -> Bool {
        guard pending.removeValue(forKey: identifier) != nil else { return false }
        failures.removeValue(forKey: identifier)
        resolved.insert(identifier)
        return true
    }

    mutating func fail(_ identifier: UUID, now: TimeInterval = ProcessInfo.processInfo.systemUptime) {
        guard pending.removeValue(forKey: identifier) != nil else { return }
        let delay = min(max(5, (failures[identifier]?.delay ?? 0) * 2), 60)
        failures[identifier] = Failure(delay: delay, retryAt: now + delay)
    }

    mutating func reset() {
        pending.removeAll()
        resolved.removeAll()
        failures.removeAll()
    }

    // A terminal CoreBluetooth disconnect permits a fresh GATT read. The
    // advertised L2CAP PSM may have changed while either app was suspended.
    mutating func disconnected(_ identifier: UUID) {
        pending.removeValue(forKey: identifier)
        resolved.remove(identifier)
        failures.removeValue(forKey: identifier)
    }

    // An unexpected link or peripheral drop (not requested by FIPS `Close`)
    // clears resolved state and arms a bounded retry so the central refreshes
    // the peer's possibly-rotated L2CAP PSM even when CoreBluetooth coalesces
    // duplicate advertisements.
    mutating func scheduleRediscovery(
        _ identifier: UUID,
        after delay: TimeInterval = 2,
        now: TimeInterval = ProcessInfo.processInfo.systemUptime
    ) {
        pending.removeValue(forKey: identifier)
        resolved.remove(identifier)
        let boundedDelay = min(max(1, delay), 60)
        failures[identifier] = Failure(delay: boundedDelay, retryAt: now + boundedDelay)
    }
}
