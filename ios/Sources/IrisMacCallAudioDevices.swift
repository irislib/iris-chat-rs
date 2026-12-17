#if os(macOS)
import AVFoundation
import AudioToolbox
import CoreAudio
import SwiftUI

struct IrisMacAudioDevice: Identifiable, Equatable {
    let id: String
    let name: String
    let deviceID: AudioDeviceID
}

struct IrisMacAudioDeviceSelection: Equatable {
    var input: AudioDeviceID?
    var output: AudioDeviceID?
    var defaultRouteGeneration: UInt64 = 0

    func apply(to engine: AVAudioEngine) throws {
        try apply(write: { isInput, selected in
            var device = selected
            let unit = isInput ? engine.inputNode.audioUnit : engine.outputNode.audioUnit
            guard let unit else { throw NSError(domain: NSOSStatusErrorDomain, code: Int(kAudio_ParamError)) }
            let status = AudioUnitSetProperty(unit, kAudioOutputUnitProperty_CurrentDevice,
                kAudioUnitScope_Global, 0, &device, UInt32(MemoryLayout<AudioDeviceID>.size))
            guard status == noErr else { throw NSError(domain: NSOSStatusErrorDomain, code: Int(status)) }
        }, read: { isInput in
            let unit = isInput ? engine.inputNode.audioUnit : engine.outputNode.audioUnit
            guard let unit else { throw NSError(domain: NSOSStatusErrorDomain, code: Int(kAudio_ParamError)) }
            var actual: AudioDeviceID = 0
            var size = UInt32(MemoryLayout<AudioDeviceID>.size)
            let status = AudioUnitGetProperty(unit, kAudioOutputUnitProperty_CurrentDevice,
                kAudioUnitScope_Global, 0, &actual, &size)
            guard status == noErr else { throw NSError(domain: NSOSStatusErrorDomain, code: Int(status)) }
            return actual
        })
    }

    func apply(write: (Bool, AudioDeviceID) throws -> Void, read: (Bool) throws -> AudioDeviceID) throws {
        if let input { try write(true, input) }
        if let output { try write(false, output) }
        // Some hardware couples input and output. Never claim a different
        // device was selected if the second change replaced the first one.
        for (isInput, expected) in [(true, input), (false, output)] {
            guard let expected else { continue }
            guard try read(isInput) == expected else {
                throw NSError(domain: NSOSStatusErrorDomain, code: Int(kAudio_ParamError))
            }
        }
    }
}

struct IrisMacAudioDeviceSnapshot: Equatable {
    var inputs: [IrisMacAudioDevice] = []
    var outputs: [IrisMacAudioDevice] = []
    var defaultInput: AudioDeviceID?
    var defaultOutput: AudioDeviceID?

    func selection(input: String, output: String) -> IrisMacAudioDeviceSelection {
        if input.isEmpty && output.isEmpty { return .init() }
        return .init(input: inputs.first { $0.id == input }?.deviceID ?? defaultInput,
                     output: outputs.first { $0.id == output }?.deviceID ?? defaultOutput)
    }
}

/// Device discovery reads CoreAudio properties without opening a microphone.
/// Stable UIDs are preferences; transient device IDs are resolved each time.
@MainActor
final class IrisMacCallAudioDevices: ObservableObject {
    @Published private(set) var devices = IrisMacAudioDeviceSnapshot()
    @Published private(set) var input = ""
    @Published private(set) var output = ""
    private let defaults: UserDefaults?
    private let apply: (IrisMacAudioDeviceSelection, @escaping (Bool) -> Void) -> Void
    private var monitor: IrisMacAudioDeviceMonitor?
    private var generation = 0
    private var hasSnapshot = false
    private var defaultRouteGeneration: UInt64 = 0
    private var appliedInput = ""
    private var appliedOutput = ""
    private var appliedGeneration = 0

    init(defaults: UserDefaults? = .standard,
         apply: @escaping (IrisMacAudioDeviceSelection, @escaping (Bool) -> Void) -> Void) {
        self.defaults = defaults
        self.apply = apply
        input = defaults?.string(forKey: "callAudioInput") ?? ""
        output = defaults?.string(forKey: "callAudioOutput") ?? ""
    }

    func start() {
        guard monitor == nil else { return }
        monitor = IrisMacAudioDeviceMonitor { [weak self] snapshot in
            Task { @MainActor in self?.update(snapshot) }
        }
    }

    func update(_ snapshot: IrisMacAudioDeviceSnapshot) {
        guard devices != snapshot else { return }
        let previous = devices
        let defaultChanged = hasSnapshot
            && (previous.defaultInput != snapshot.defaultInput || previous.defaultOutput != snapshot.defaultOutput)
        hasSnapshot = true
        devices = snapshot
        // Unplugged choices return to the system default immediately. Do not
        // silently steal the route back if that device appears again later.
        if !input.isEmpty && !snapshot.inputs.contains(where: { $0.id == input }) { input = "" }
        if !output.isEmpty && !snapshot.outputs.contains(where: { $0.id == output }) { output = "" }
        if defaultChanged && input.isEmpty && output.isEmpty {
            defaultRouteGeneration &+= 1
        }
        applySelection()
    }

    func select(input: String? = nil, output: String? = nil) {
        if let input {
            guard input.isEmpty || devices.inputs.contains(where: { $0.id == input }) else { return }
            self.input = input
        }
        if let output {
            guard output.isEmpty || devices.outputs.contains(where: { $0.id == output }) else { return }
            self.output = output
        }
        applySelection()
    }

    private func applySelection() {
        generation += 1
        let request = generation
        let requestedInput = self.input, requestedOutput = self.output
        var selection = devices.selection(input: self.input, output: self.output)
        if self.input.isEmpty && self.output.isEmpty {
            selection.defaultRouteGeneration = defaultRouteGeneration
        }
        apply(selection) { [weak self] succeeded in
            guard let self else { return }
            if succeeded && request >= self.appliedGeneration {
                self.appliedInput = requestedInput
                self.appliedOutput = requestedOutput
                self.appliedGeneration = request
            }
            guard self.generation == request else { return }
            if !succeeded {
                self.input = self.devices.inputs.contains { $0.id == self.appliedInput } ? self.appliedInput : ""
                self.output = self.devices.outputs.contains { $0.id == self.appliedOutput } ? self.appliedOutput : ""
            }
            self.save()
        }
    }

    private func save() {
        defaults?.set(input, forKey: "callAudioInput")
        defaults?.set(output, forKey: "callAudioOutput")
    }
}

private final class IrisMacAudioDeviceMonitor {
    private let queue = DispatchQueue(label: "iris.call.audio.devices", qos: .utility)
    private let changed: (IrisMacAudioDeviceSnapshot) -> Void
    private let selectors = [kAudioHardwarePropertyDevices, kAudioHardwarePropertyDefaultInputDevice,
                             kAudioHardwarePropertyDefaultOutputDevice]
    private var listener: AudioObjectPropertyListenerBlock?

    init(changed: @escaping (IrisMacAudioDeviceSnapshot) -> Void) {
        self.changed = changed
        let listener: AudioObjectPropertyListenerBlock = { [weak self] _, _ in self?.refresh() }
        self.listener = listener
        for selector in selectors {
            var property = Self.address(selector)
            AudioObjectAddPropertyListenerBlock(AudioObjectID(kAudioObjectSystemObject), &property, queue, listener)
        }
        queue.async { [weak self] in self?.refresh() }
    }

    deinit {
        guard let listener else { return }
        for selector in selectors {
            var property = Self.address(selector)
            AudioObjectRemovePropertyListenerBlock(AudioObjectID(kAudioObjectSystemObject), &property, queue, listener)
        }
    }

    private func refresh() {
        let system = AudioObjectID(kAudioObjectSystemObject)
        var property = Self.address(kAudioHardwarePropertyDevices)
        var size: UInt32 = 0
        guard AudioObjectGetPropertyDataSize(system, &property, 0, nil, &size) == noErr else { return }
        var ids = [AudioDeviceID](repeating: 0, count: Int(size) / MemoryLayout<AudioDeviceID>.size)
        guard AudioObjectGetPropertyData(system, &property, 0, nil, &size, &ids) == noErr else { return }
        var snapshot = IrisMacAudioDeviceSnapshot()
        for id in ids {
            guard value(id, kAudioDevicePropertyIsHidden) != 1,
                  value(id, kAudioDevicePropertyDeviceIsAlive) == 1 else { continue }
            guard let uid = string(id, kAudioDevicePropertyDeviceUID), let name = string(id, kAudioObjectPropertyName) else { continue }
            let device = IrisMacAudioDevice(id: uid, name: name, deviceID: id)
            if hasChannels(id, scope: kAudioDevicePropertyScopeInput) { snapshot.inputs.append(device) }
            if hasChannels(id, scope: kAudioDevicePropertyScopeOutput) { snapshot.outputs.append(device) }
        }
        snapshot.inputs.sort { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
        snapshot.outputs.sort { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
        snapshot.defaultInput = value(system, kAudioHardwarePropertyDefaultInputDevice)
        snapshot.defaultOutput = value(system, kAudioHardwarePropertyDefaultOutputDevice)
        changed(snapshot)
    }

    private func hasChannels(_ device: AudioDeviceID, scope: AudioObjectPropertyScope) -> Bool {
        var property = Self.address(kAudioDevicePropertyStreamConfiguration, scope: scope)
        var size: UInt32 = 0
        guard AudioObjectGetPropertyDataSize(device, &property, 0, nil, &size) == noErr, size > 0 else { return false }
        let storage = UnsafeMutableRawPointer.allocate(byteCount: Int(size), alignment: MemoryLayout<AudioBufferList>.alignment)
        defer { storage.deallocate() }
        guard AudioObjectGetPropertyData(device, &property, 0, nil, &size, storage) == noErr else { return false }
        return UnsafeMutableAudioBufferListPointer(storage.assumingMemoryBound(to: AudioBufferList.self))
            .contains { $0.mNumberChannels > 0 }
    }

    private func string(_ object: AudioObjectID, _ selector: AudioObjectPropertySelector) -> String? {
        var property = Self.address(selector)
        var result: Unmanaged<CFString>?
        var size = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
        guard AudioObjectGetPropertyData(object, &property, 0, nil, &size, &result) == noErr else { return nil }
        return result?.takeRetainedValue() as String?
    }

    private func value(_ object: AudioObjectID, _ selector: AudioObjectPropertySelector) -> AudioDeviceID? {
        var property = Self.address(selector)
        var result: AudioDeviceID = 0
        var size = UInt32(MemoryLayout<AudioDeviceID>.size)
        guard AudioObjectGetPropertyData(object, &property, 0, nil, &size, &result) == noErr, result != 0 else { return nil }
        return result
    }

    private static func address(_ selector: AudioObjectPropertySelector,
                                scope: AudioObjectPropertyScope = kAudioObjectPropertyScopeGlobal) -> AudioObjectPropertyAddress {
        .init(mSelector: selector, mScope: scope, mElement: kAudioObjectPropertyElementMain)
    }
}

struct IrisMacCameraDevice: Identifiable, Equatable {
    let id: String
    let name: String
}

/// Camera discovery observes AVFoundation device connect/disconnect without starting capture.
@MainActor
final class IrisMacCallCameraDevices: ObservableObject {
    @Published private(set) var cameras: [IrisMacCameraDevice] = []
    @Published private(set) var selected = ""
    private let defaults: UserDefaults?
    private let apply: (String, @escaping (Bool) -> Void) -> Void
    private var observers: [NSObjectProtocol] = []
    private var started = false
    private var defaultCameraID: String?
    private var generation = 0
    private var appliedSelected = ""
    private var appliedGeneration = 0

    init(defaults: UserDefaults? = .standard,
         apply: @escaping (String, @escaping (Bool) -> Void) -> Void) {
        self.defaults = defaults
        self.apply = apply
        selected = defaults?.string(forKey: "callCameraDevice") ?? ""
    }

    func start() {
        guard !started else { return }
        started = true
        let center = NotificationCenter.default
        let handle: @Sendable (Notification) -> Void = { [weak self] _ in
            Task { @MainActor in self?.refreshFromSystem() }
        }
        observers = [
            center.addObserver(forName: AVCaptureDevice.wasConnectedNotification, object: nil, queue: nil, using: handle),
            center.addObserver(forName: AVCaptureDevice.wasDisconnectedNotification, object: nil, queue: nil, using: handle),
        ]
        refreshFromSystem()
    }

    deinit {
        let center = NotificationCenter.default
        for observer in observers { center.removeObserver(observer) }
    }

    func refreshFromSystem() {
        let discovery = AVCaptureDevice.DiscoverySession(
            deviceTypes: [.builtInWideAngleCamera, .external, .continuityCamera],
            mediaType: .video,
            position: .unspecified
        )
        let list = discovery.devices
            .map { IrisMacCameraDevice(id: $0.uniqueID, name: $0.localizedName) }
            .sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
        update(list, defaultID: AVCaptureDevice.default(for: .video)?.uniqueID ?? "")
    }

    func update(_ list: [IrisMacCameraDevice], defaultID: String? = nil) {
        let defaultChanged = defaultID != nil && defaultCameraID != defaultID
        guard cameras != list || defaultChanged else { return }
        cameras = list
        if let defaultID { defaultCameraID = defaultID }
        if !selected.isEmpty && !list.contains(where: { $0.id == selected }) { selected = "" }
        applySelection()
    }

    func select(_ id: String) {
        guard id.isEmpty || cameras.contains(where: { $0.id == id }) else { return }
        selected = id
        applySelection()
    }

    private func applySelection() {
        generation += 1
        let request = generation
        let requested = selected
        apply(requested) { [weak self] succeeded in
            guard let self else { return }
            if succeeded && request >= self.appliedGeneration {
                self.appliedSelected = requested
                self.appliedGeneration = request
            }
            guard self.generation == request else { return }
            if !succeeded {
                self.selected = self.cameras.contains { $0.id == self.appliedSelected } ? self.appliedSelected : ""
            }
            self.defaults?.set(self.selected, forKey: "callCameraDevice")
        }
    }
}

struct IrisCallAudioDevicesSheet: View {
    @ObservedObject var devices: IrisMacCallAudioDevices
    var cameras: IrisMacCallCameraDevices? = nil
    var showCamera = false
    var cameraDisabled = false
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        VStack(alignment: .leading, spacing: 20) {
            Text(showCamera ? "Devices" : "Audio").font(.title2.bold())
            Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 20) {
                GridRow {
                    Text("Microphone")
                    Picker("Microphone", selection: Binding(get: { devices.input }, set: { devices.select(input: $0) })) {
                        Text("System default").tag("")
                        ForEach(devices.devices.inputs) { Text($0.name).tag($0.id) }
                    }
                    .irisHoverPointer().labelsHidden().accessibilityIdentifier("callMicrophonePicker")
                }
                GridRow {
                    Text("Speaker")
                    Picker("Speaker", selection: Binding(get: { devices.output }, set: { devices.select(output: $0) })) {
                        Text("System default").tag("")
                        ForEach(devices.devices.outputs) { Text($0.name).tag($0.id) }
                    }
                    .irisHoverPointer().labelsHidden().accessibilityIdentifier("callOutputPicker")
                }
                if showCamera, let cameras {
                    IrisMacCameraPickerRow(cameras: cameras, disabled: cameraDisabled)
                }
            }
            HStack { Spacer(); Button("Done") { dismiss() }.irisHoverPointer().keyboardShortcut(.defaultAction) }
        }
        .padding(24).frame(minWidth: 380)
        .onAppear {
            devices.start()
            if showCamera { cameras?.start() }
        }
    }
}

private struct IrisMacCameraPickerRow: View {
    @ObservedObject var cameras: IrisMacCallCameraDevices
    let disabled: Bool

    var body: some View {
        if !cameras.cameras.isEmpty {
            GridRow {
                Text("Camera")
                Picker("Camera", selection: Binding(get: { cameras.selected }, set: { cameras.select($0) })) {
                    Text("System default").tag("")
                    ForEach(cameras.cameras) { Text($0.name).tag($0.id) }
                }
                .disabled(disabled)
                .irisHoverPointer().labelsHidden().accessibilityIdentifier("callCameraPicker")
            }
        }
    }
}
#endif
