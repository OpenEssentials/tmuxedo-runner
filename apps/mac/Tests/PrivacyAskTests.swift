import XCTest

/// The Mac's side of macOS privacy refusals (Model/PrivacyAsk.swift; runner privacy.rs).
final class PrivacyAskTests: XCTestCase {
    private func item(_ id: String, place: String = "downloads", grant: String = "files",
                      source: String = "core", kind: String = "error", pane: String = "") -> [String: Any] {
        ["id": id, "paneId": pane, "plugin": "tmuxedo", "kind": kind, "title": "macOS blocked tmuxedo", "source": source,
         "risk": "normal", "answerVia": "none", "responses": [], "createdAt": "2026-12-06T00:00:00Z",
         "detail": ["text": "…", "privacy": ["place": place, "path": "~/Downloads/a.pdf", "grant": grant]]]
    }

    // proof:tmuxedo-followups/mac-tcc-prompt
    func testReadsOnlyTheRunnersPrivacyItemsProofTmuxedoFollowupsMacTccPrompt() {
        let r: [String: Any] = ["type": "needs_list", "items": [
            item("privacy-downloads-1"),
            item("privacy-volume-2", place: "volume", grant: "none"),
            item("memory-3"),                                   // not a privacy item
            item("privacy-desktop-4", source: "hook"),          // not the runner's own
            item("privacy-desktop-5", pane: "w1:p1"),           // privacy items are machine-level
            item("privacy-music-6", place: "music"),            // not a place the runner names
            item("privacy-desktop-7", grant: "fulldisk"),       // not a grant the app offers
        ]]
        let asks = PrivacyAsk.parse(r)
        XCTAssertEqual(asks.map(\.id), ["privacy-downloads-1", "privacy-volume-2"])
        XCTAssertEqual(asks[0].place, .downloads)
        XCTAssertEqual(asks[0].grant, .files)
        XCTAssertEqual(asks[0].path, "~/Downloads/a.pdf")
        XCTAssertTrue(asks[0].body.contains("Files and Folders"))
        XCTAssertEqual(asks[1].grant, PrivacyAsk.Grant.none)
        XCTAssertTrue(asks[1].body.contains("Settings → Isolation"))
        XCTAssertEqual(PrivacyAsk.parse(["type": "agent_list", "items": [item("privacy-downloads-1")]]), [])
    }

    func testSettingsLinksAreChosenHereForEveryPlace() {
        for p in PrivacyAsk.Place.allCases {
            let u = p.settingsURL.absoluteString
            XCTAssertTrue(u.hasPrefix("x-apple.systempreferences:com.apple.preference.security?Privacy_"), u)
        }
        XCTAssertEqual(PrivacyAsk.Place.downloads.settingsURL.absoluteString,
                       "x-apple.systempreferences:com.apple.preference.security?Privacy_DownloadsFolder")
        XCTAssertEqual(PrivacyAsk.Place.volume.settingsURL.absoluteString,
                       "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders")
    }

    func testEachAskIsAnnouncedOnceAndGrantedOnesDropOut() {
        var s = PrivacyAsks()
        let a = PrivacyAsk(id: "privacy-downloads-1", place: .downloads, path: "~/Downloads", grant: .files)
        let b = PrivacyAsk(id: "privacy-desktop-2", place: .desktop, path: "~/Desktop", grant: .files)
        XCTAssertEqual(s.update([a]), [a])
        XCTAssertEqual(s.update([a, b]), [b], "only the new one")
        XCTAssertEqual(s.update([b]), [], "a granted (closed) one just goes")
        XCTAssertEqual(s.current, [b])
        XCTAssertEqual(s.update([a, b]), [a], "a new refusal after a grant is news again")
    }
}
