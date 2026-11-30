import XCTest

/// Window share's messages and mapping (LiveProviderCore.swift), against the runner's
/// side of live.sock (runner/crates/runner/src/live_provider.rs).
final class LiveProviderTests: XCTestCase {
    private func json(_ d: Data) -> [String: Any] {
        XCTAssertEqual(d.last, 0x0A)
        return (try? JSONSerialization.jsonObject(with: d.dropLast())) as? [String: Any] ?? [:]
    }

    func testTheSocketSitsBesideTheRunners() {
        XCTAssertEqual(LiveProvider.socket(besides: URL(fileURLWithPath: "/r/run/runner.sock")).path, "/r/run/live.sock")
    }

    func testOnlyOtherAppsOrdinaryWindowsAreOffered() {
        func w(_ id: UInt32, _ app: String?, pid: Int32 = 9, size: Int = 400, layer: Int = 0) -> LiveProvider.Window {
            LiveProvider.Window(windowID: id, name: "w\(id)", app: app, pid: pid, width: size, height: size, layer: layer)
        }
        let all = [w(1, "com.apple.iphonesimulator"), w(2, "dev.tmuxedo.mac"), w(3, "com.x", pid: 77),
                   w(4, "com.x", size: 20), w(5, "com.x", layer: 25), w(6, "tmuxedo"), w(7, nil)]
        XCTAssertEqual(LiveProvider.shareable(all, ownPid: 77, ownBundle: "dev.tmuxedo.mac").map(\.windowID), [1, 7])
        XCTAssertEqual(all[0].sourceID, "window:p-1")
        XCTAssertEqual(LiveProvider.windowID("window:p-1"), 1)
        XCTAssertNil(LiveProvider.windowID("window:x11-1"))
        XCTAssertEqual(LiveProvider.name(app: "Simulator", title: "iPhone 16"), "Simulator — iPhone 16")
        XCTAssertEqual(LiveProvider.name(app: nil, title: " "), "Window")
    }

    func testMessagesTheRunnerReads() {
        let w = LiveProvider.Window(windowID: 42, name: "Simulator", app: "com.apple.iphonesimulator", pid: 7, width: 400, height: 800)
        let m = json(LiveProvider.sourcesMessage([w], unavailable: [LiveProvider.needsAccessibility]))
        XCTAssertEqual(m["t"] as? String, "sources")
        let s = (m["sources"] as? [[String: Any]])?.first
        XCTAssertEqual(s?["id"] as? String, "window:p-42")
        XCTAssertEqual(s?["width"] as? Int, 400)
        XCTAssertEqual(s?["pid"] as? Int, 7)
        XCTAssertEqual(m["unavailable"] as? [String], [LiveProvider.needsAccessibility])
        let f = json(LiveProvider.frameHeader(source: "window:p-42", width: 2, height: 3))
        XCTAssertEqual(f["format"] as? String, "bgra")
        XCTAssertEqual(f["bytes"] as? Int, 24)
    }

    func testPaddedRowsArePackedTight() {
        // 2×2 pixels with 4 bytes of padding per row.
        let src: [UInt8] = [1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0,
                            9, 10, 11, 12, 13, 14, 15, 16, 0, 0, 0, 0]
        let packed = src.withUnsafeBytes { LiveProvider.pack($0.baseAddress!, width: 2, height: 2, bytesPerRow: 12) }
        XCTAssertEqual(Array(packed), Array(1...16).map(UInt8.init))
        let tight = src.withUnsafeBytes { LiveProvider.pack($0.baseAddress!, width: 3, height: 2, bytesPerRow: 12) }
        XCTAssertEqual(tight.count, 24)
    }

    func testCommandsFromTheRunner() {
        func p(_ s: String) -> LiveProvider.Command? { LiveProvider.parse(Data(s.utf8)) }
        XCTAssertEqual(p(#"{"t":"list"}"#), .list)
        XCTAssertEqual(p(#"{"t":"open","source":"window:p-1","width":640,"height":360,"fps":8}"#),
                       .open(source: "window:p-1", width: 640, height: 360, fps: 8))
        XCTAssertNil(p(#"{"t":"open","source":"window:p-1","width":0,"height":360}"#))
        XCTAssertEqual(p(#"{"t":"close","source":"window:p-1"}"#), .close(source: "window:p-1"))
        XCTAssertEqual(p(#"{"t":"release","source":"window:p-1"}"#), .release(source: "window:p-1"))
        XCTAssertEqual(p(#"{"t":"input","source":"window:p-1","events":[{"type":"pointer","action":"down","x":0.5,"y":0.25,"button":0},{"type":"key","action":"down","key":"Enter"},{"type":"text","text":"hi"},{"type":"scroll","x":0.5,"y":0.5,"dx":0,"dy":120},{"type":"pointer","action":"down","x":2,"y":0}]}"#),
                       .input(source: "window:p-1", events: [.pointer(action: "down", x: 0.5, y: 0.25, button: 0), .key(down: true, key: "Enter"),
                                                             .text("hi"), .scroll(x: 0.5, y: 0.5, dx: 0, dy: 120)]))
        XCTAssertNil(p("junk"))
        XCTAssertNil(p(#"{"t":"later"}"#))
    }

    func testInputLandsInsideTheWindow() {
        let b = CGRect(x: 100, y: 50, width: 400, height: 200)
        XCTAssertEqual(LiveProvider.point(x: 0, y: 0, in: b), CGPoint(x: 100, y: 50))
        XCTAssertEqual(LiveProvider.point(x: 0.5, y: 1, in: b), CGPoint(x: 300, y: 250))
        XCTAssertEqual(LiveProvider.keyCodes["Enter"], 0x24)
        XCTAssertEqual(LiveProvider.scrollLines(120), -3)
        XCTAssertEqual(LiveProvider.scrollLines(-10), 1)
        XCTAssertEqual(LiveProvider.scrollLines(0), 0)
    }
}
