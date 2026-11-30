import CoreGraphics
import Foundation

/// The Mac app's side of `live.sock` (runner/crates/runner/src/live_provider.rs):
/// window share on a Mac. Screen Recording and Accessibility attach to the app that
/// asks, so this app captures windows (ScreenCaptureKit) and posts input (CGEvent) and
/// the runner streams them like any other source. This file is the pure part — the
/// messages, picture packing, and where a viewer's click lands — so the tests cover
/// it; the capture itself is in Live/WindowShareProvider.swift.
enum LiveProvider {
    /// Every source id this app offers starts with this (the runner drops any other).
    static let idPrefix = "window:p-"
    static let socketName = "live.sock"
    /// Windows smaller than this (either side) are not listed.
    static let minSide = 32
    static let maxWindows = 32

    static let needsScreenRecording =
        "Allow Screen Recording for tmuxedo in System Settings → Privacy & Security → Screen Recording, then open the list again."
    static let needsAccessibility =
        "Windows can be watched but not controlled: allow Accessibility for tmuxedo in System Settings → Privacy & Security → Accessibility."

    /// `live.sock` beside the runner's socket.
    static func socket(besides runnerSocket: URL) -> URL {
        runnerSocket.deletingLastPathComponent().appendingPathComponent(socketName)
    }

    /// One window as the picker lists it.
    struct Window: Equatable {
        let windowID: UInt32
        let name: String
        let app: String?
        let pid: Int32?
        let width: Int
        let height: Int
        /// The window's layer (0 is an ordinary app window).
        var layer: Int = 0

        var sourceID: String { idPrefix + String(windowID) }

        var json: [String: Any] {
            var o: [String: Any] = ["id": sourceID, "name": name, "width": width, "height": height]
            if let app { o["app"] = app }
            if let pid { o["pid"] = Int(pid) }
            return o
        }
    }

    /// `window:p-42` → 42.
    static func windowID(_ source: String) -> UInt32? {
        guard source.hasPrefix(idPrefix) else { return nil }
        return UInt32(source.dropFirst(idPrefix.count))
    }

    /// What may be offered: ordinary windows of other apps, big enough to see, frontmost
    /// first as given, never tmuxedo's own (the runner refuses them too).
    static func shareable(_ windows: [Window], ownPid: Int32, ownBundle: String?) -> [Window] {
        windows.filter { w in
            w.layer == 0 && w.width >= minSide && w.height >= minSide && w.pid != ownPid
                && !(w.app.map { isOwn($0, ownBundle: ownBundle) } ?? false)
        }
        .prefix(maxWindows).map { $0 }
    }

    static func isOwn(_ app: String, ownBundle: String?) -> Bool {
        let a = app.lowercased()
        return a == ownBundle?.lowercased() || a.hasPrefix("dev.tmuxedo") || a == "tmuxedo" || a == "tmuxedo-runner"
    }

    /// The display name: "App — Title", or whichever of the two there is.
    static func name(app: String?, title: String?) -> String {
        let t = title?.trimmingCharacters(in: .whitespaces) ?? ""
        let a = app?.trimmingCharacters(in: .whitespaces) ?? ""
        switch (a.isEmpty, t.isEmpty) {
        case (false, false): return "\(a) — \(t)"
        case (false, true): return a
        case (true, false): return t
        case (true, true): return "Window"
        }
    }

    // MARK: Messages

    static func line(_ obj: [String: Any]) -> Data {
        ((try? JSONSerialization.data(withJSONObject: obj, options: [.sortedKeys])) ?? Data()) + Data([0x0A])
    }

    static func sourcesMessage(_ windows: [Window], unavailable: [String]) -> Data {
        line(["t": "sources", "sources": windows.map(\.json), "unavailable": unavailable])
    }

    /// A picture: the header, then `width*height*4` BGRA bytes.
    static func frameHeader(source: String, width: Int, height: Int) -> Data {
        line(["t": "frame", "source": source, "width": width, "height": height, "format": "bgra",
              "bytes": width * height * 4])
    }

    /// Rows of a pixel buffer (which may pad each row) as tightly packed BGRA.
    static func pack(_ base: UnsafeRawPointer, width: Int, height: Int, bytesPerRow: Int) -> Data {
        let row = width * 4
        if bytesPerRow == row { return Data(bytes: base, count: row * height) }
        var out = Data(capacity: row * height)
        for y in 0..<height { out.append(base.advanced(by: y * bytesPerRow).assumingMemoryBound(to: UInt8.self), count: row) }
        return out
    }

    enum Event: Equatable {
        case pointer(action: String, x: Double, y: Double, button: Int?)
        case scroll(x: Double, y: Double, dx: Double, dy: Double)
        case key(down: Bool, key: String)
        case text(String)
    }

    enum Command: Equatable {
        case list
        case open(source: String, width: Int, height: Int, fps: Int)
        case input(source: String, events: [Event])
        case release(source: String)
        case close(source: String)
    }

    /// One line from the runner, or nil for anything this app does not know.
    static func parse(_ line: Data) -> Command? {
        guard let o = try? JSONSerialization.jsonObject(with: line) as? [String: Any], let t = o["t"] as? String
        else { return nil }
        let source = o["source"] as? String
        switch t {
        case "list": return .list
        case "open":
            guard let source, let w = o["width"] as? Int, let h = o["height"] as? Int, w > 0, h > 0 else { return nil }
            return .open(source: source, width: w, height: h, fps: max(1, min(o["fps"] as? Int ?? 8, 30)))
        case "input":
            guard let source, let evs = o["events"] as? [[String: Any]] else { return nil }
            return .input(source: source, events: evs.compactMap(event))
        case "release": return source.map { .release(source: $0) }
        case "close": return source.map { .close(source: $0) }
        default: return nil
        }
    }

    static func event(_ o: [String: Any]) -> Event? {
        func unit(_ k: String) -> Double? { (o[k] as? Double).flatMap { (0...1).contains($0) ? $0 : nil } }
        switch o["type"] as? String {
        case "pointer":
            guard let a = o["action"] as? String, ["down", "up", "move"].contains(a), let x = unit("x"), let y = unit("y")
            else { return nil }
            return .pointer(action: a, x: x, y: y, button: o["button"] as? Int)
        case "scroll":
            guard let x = unit("x"), let y = unit("y") else { return nil }
            return .scroll(x: x, y: y, dx: o["dx"] as? Double ?? 0, dy: o["dy"] as? Double ?? 0)
        case "key":
            guard let a = o["action"] as? String, let k = o["key"] as? String, !k.isEmpty else { return nil }
            return .key(down: a == "down", key: k)
        case "text":
            return (o["text"] as? String).map { .text($0) }
        default: return nil
        }
    }

    // MARK: Input

    /// Where a viewer's normalised point lands on screen (global display coordinates,
    /// top-left origin, as CGEvent and the window bounds use).
    static func point(x: Double, y: Double, in bounds: CGRect) -> CGPoint {
        CGPoint(x: bounds.minX + x * bounds.width, y: bounds.minY + y * bounds.height)
    }

    /// Virtual key codes for the named keys a viewer sends (DOM `KeyboardEvent.key`).
    static let keyCodes: [String: CGKeyCode] = [
        "Enter": 0x24, "Tab": 0x30, " ": 0x31, "Backspace": 0x33, "Escape": 0x35, "Delete": 0x75,
        "Home": 0x73, "End": 0x77, "PageUp": 0x74, "PageDown": 0x79,
        "ArrowLeft": 0x7B, "ArrowRight": 0x7C, "ArrowDown": 0x7D, "ArrowUp": 0x7E,
        "Shift": 0x38, "Control": 0x3B, "Alt": 0x3A, "Meta": 0x37, "CapsLock": 0x39,
        "F1": 0x7A, "F2": 0x78, "F3": 0x63, "F4": 0x76, "F5": 0x60, "F6": 0x61,
        "F7": 0x62, "F8": 0x64, "F9": 0x65, "F10": 0x6D, "F11": 0x67, "F12": 0x6F,
    ]

    /// Scroll lines from a viewer's pixel delta (a wheel notch is about 100 px in browsers).
    static func scrollLines(_ d: Double) -> Int32 {
        let lines = -d / 40
        return Int32(max(-50, min(50, lines.rounded(lines < 0 ? .down : .up))))
    }
}
