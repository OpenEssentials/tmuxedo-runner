import AppKit
import ApplicationServices
import CoreMedia
import ScreenCaptureKit

/// Window share on this Mac (docs/design/live-view.md §4): lists other apps' windows,
/// captures the ones a viewer opens with ScreenCaptureKit and posts a controller's
/// input with CGEvent, all through the runner's `live.sock` (LiveProvider). The runner
/// keeps every rule (who may watch, control, the indicator); this only does what it
/// is told, for windows it listed.
final class WindowShareProvider: NSObject, @unchecked Sendable {
    private let socket: LiveProviderSocket
    private let q = DispatchQueue(label: "dev.tmuxedo.mac.window-share")
    private var streams: [String: Capture] = [:]
    private var listing = false
    private var askedForRecording = false
    /// The button a viewer holds down, per source (drags).
    private var held: [String: CGMouseButton] = [:]

    init(runnerSocket: URL) {
        socket = LiveProviderSocket(path: LiveProvider.socket(besides: runnerSocket))
        super.init()
        socket.onConnection = { [weak self] up in
            guard let self else { return }
            if up { self.q.async { self.list() } } else { self.q.async { self.stopAll() } }
        }
        socket.onCommand = { [weak self] c in self?.q.async { self?.handle(c) } }
    }

    func start() { socket.start() }

    private func handle(_ c: LiveProvider.Command) {
        switch c {
        case .list: list()
        case let .open(source, w, h, fps): open(source, width: w, height: h, fps: fps)
        case let .input(source, events): input(source, events)
        case let .release(source): release(source)
        case let .close(source): streams.removeValue(forKey: source)?.stop(); held[source] = nil
        }
    }

    // MARK: Listing

    private func list() {
        guard !listing else { return }
        guard CGPreflightScreenCaptureAccess() else {
            if !askedForRecording {
                askedForRecording = true
                DispatchQueue.main.async { _ = CGRequestScreenCaptureAccess() }
            }
            socket.send(LiveProvider.sourcesMessage([], unavailable: [LiveProvider.needsScreenRecording]))
            return
        }
        listing = true
        Task { [weak self] in
            let content = try? await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: true)
            self?.q.async { self?.listed(content) }
        }
    }

    private func listed(_ content: SCShareableContent?) {
        listing = false
        let all = (content?.windows ?? []).map { w in
            LiveProvider.Window(
                windowID: w.windowID,
                name: LiveProvider.name(app: w.owningApplication?.applicationName, title: w.title),
                app: w.owningApplication?.bundleIdentifier,
                pid: w.owningApplication?.processID,
                width: Int(w.frame.width), height: Int(w.frame.height), layer: w.windowLayer)
        }
        let windows = LiveProvider.shareable(all, ownPid: getpid(), ownBundle: Bundle.main.bundleIdentifier)
        known = Dictionary((content?.windows ?? []).map { ($0.windowID, $0) }, uniquingKeysWith: { a, _ in a })
        socket.send(LiveProvider.sourcesMessage(windows, unavailable: AXIsProcessTrusted() ? [] : [LiveProvider.needsAccessibility]))
    }

    private var known: [CGWindowID: SCWindow] = [:]

    // MARK: Capture

    private func open(_ source: String, width: Int, height: Int, fps: Int) {
        guard streams[source] == nil, let id = LiveProvider.windowID(source), let window = known[id],
              !LiveProvider.isOwn(window.owningApplication?.bundleIdentifier ?? "", ownBundle: Bundle.main.bundleIdentifier)
        else { return }
        let c = Capture(source: source, window: window, width: width, height: height, fps: fps, socket: socket)
        streams[source] = c
        c.start()
    }

    private func stopAll() {
        for c in streams.values { c.stop() }
        streams.removeAll()
        held.removeAll()
    }

    // MARK: Input (needs Accessibility; without it the picker said so)

    private func input(_ source: String, _ events: [LiveProvider.Event]) {
        guard streams[source] != nil, AXIsProcessTrusted(), let id = LiveProvider.windowID(source),
              let bounds = Self.bounds(id) else { return }
        let pid = known[id]?.owningApplication?.processID
        for e in events {
            switch e {
            case let .pointer(action, x, y, button):
                let at = LiveProvider.point(x: x, y: y, in: bounds)
                let b: CGMouseButton = button == 2 ? .right : button == 1 ? .center : .left
                switch action {
                case "down":
                    if let pid { NSRunningApplication(processIdentifier: pid)?.activate() }
                    held[source] = b
                    post(Self.mouse(b, down: true), at, b)
                case "up":
                    held[source] = nil
                    post(Self.mouse(b, down: false), at, b)
                default:
                    let drag = held[source]
                    post(drag.map(Self.drag) ?? .mouseMoved, at, drag ?? .left)
                }
            case let .scroll(x, y, dx, dy):
                let ev = CGEvent(scrollWheelEvent2Source: nil, units: .line, wheelCount: 2,
                                 wheel1: LiveProvider.scrollLines(dy), wheel2: LiveProvider.scrollLines(dx), wheel3: 0)
                ev?.location = LiveProvider.point(x: x, y: y, in: bounds)
                ev?.post(tap: .cghidEventTap)
            case let .key(down, key):
                if let code = LiveProvider.keyCodes[key] {
                    CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: down)?.post(tap: .cghidEventTap)
                } else if down {
                    typeText(key)
                }
            case let .text(t):
                typeText(t)
            }
        }
    }

    private func release(_ source: String) {
        guard let b = held.removeValue(forKey: source), let id = LiveProvider.windowID(source),
              let bounds = Self.bounds(id) else { return }
        post(Self.mouse(b, down: false), CGPoint(x: bounds.midX, y: bounds.midY), b)
    }

    private func post(_ type: CGEventType, _ at: CGPoint, _ b: CGMouseButton) {
        CGEvent(mouseEventSource: nil, mouseType: type, mouseCursorPosition: at, mouseButton: b)?.post(tap: .cghidEventTap)
    }

    private func typeText(_ text: String) {
        let units = Array(text.utf16)
        for chunk in stride(from: 0, to: units.count, by: 20) {
            var part = Array(units[chunk..<min(chunk + 20, units.count)])
            for down in [true, false] {
                let ev = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: down)
                ev?.keyboardSetUnicodeString(stringLength: part.count, unicodeString: &part)
                ev?.post(tap: .cghidEventTap)
            }
        }
    }

    private static func mouse(_ b: CGMouseButton, down: Bool) -> CGEventType {
        switch b {
        case .right: return down ? .rightMouseDown : .rightMouseUp
        case .center: return down ? .otherMouseDown : .otherMouseUp
        default: return down ? .leftMouseDown : .leftMouseUp
        }
    }

    private static func drag(_ b: CGMouseButton) -> CGEventType {
        switch b {
        case .right: return .rightMouseDragged
        case .center: return .otherMouseDragged
        default: return .leftMouseDragged
        }
    }

    /// The window's bounds now (it may have moved since it was listed).
    private static func bounds(_ id: CGWindowID) -> CGRect? {
        guard let info = CGWindowListCopyWindowInfo([.optionIncludingWindow], id) as? [[String: Any]],
              let b = info.first?[kCGWindowBounds as String] as? NSDictionary
        else { return nil }
        return CGRect(dictionaryRepresentation: b as CFDictionary)
    }
}

/// One window being captured.
private final class Capture: NSObject, SCStreamOutput, SCStreamDelegate, @unchecked Sendable {
    let source: String
    private let window: SCWindow
    private let width: Int
    private let height: Int
    private let fps: Int
    private let socket: LiveProviderSocket
    private var stream: SCStream?
    private let frames = DispatchQueue(label: "dev.tmuxedo.mac.window-share.frames")

    init(source: String, window: SCWindow, width: Int, height: Int, fps: Int, socket: LiveProviderSocket) {
        self.source = source
        self.window = window
        self.width = width
        self.height = height
        self.fps = fps
        self.socket = socket
    }

    func start() {
        let cfg = SCStreamConfiguration()
        cfg.width = width
        cfg.height = height
        cfg.minimumFrameInterval = CMTime(value: 1, timescale: CMTimeScale(fps))
        cfg.pixelFormat = kCVPixelFormatType_32BGRA
        cfg.showsCursor = true
        cfg.queueDepth = 3
        let s = SCStream(filter: SCContentFilter(desktopIndependentWindow: window), configuration: cfg, delegate: self)
        do {
            try s.addStreamOutput(self, type: .screen, sampleHandlerQueue: frames)
        } catch {
            return
        }
        stream = s
        s.startCapture { _ in }
    }

    func stop() {
        stream?.stopCapture { _ in }
        stream = nil
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen, sample.isValid, Self.complete(sample), let px = CMSampleBufferGetImageBuffer(sample) else { return }
        CVPixelBufferLockBaseAddress(px, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(px, .readOnly) }
        guard let base = CVPixelBufferGetBaseAddress(px) else { return }
        let w = CVPixelBufferGetWidth(px), h = CVPixelBufferGetHeight(px)
        let body = LiveProvider.pack(base, width: w, height: h, bytesPerRow: CVPixelBufferGetBytesPerRow(px))
        socket.sendPicture(LiveProvider.frameHeader(source: source, width: w, height: h), body)
    }

    /// Only finished frames carry a picture (idle and blank ones do not).
    private static func complete(_ sample: CMSampleBuffer) -> Bool {
        guard let a = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
              let raw = a.first?[.status] as? Int, let status = SCFrameStatus(rawValue: raw)
        else { return false }
        return status == .complete
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        self.stream = nil
    }
}
