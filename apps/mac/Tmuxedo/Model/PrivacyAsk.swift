import Foundation

/// A macOS privacy-protected folder the runner was refused (runner/crates/runner/src/privacy.rs;
/// plan tmuxedo-followups/mac-tcc-prompt; docs/design/mac-isolation.md §2.3).
///
/// A terminal or agent that touches ~/Desktop, ~/Documents, ~/Downloads, iCloud Drive or a
/// volume under /Volumes gets "Operation not permitted" from macOS (TCC). The runner checks
/// the refusal is its own (it reads the folder itself and gets EPERM) and opens a machine-level
/// needs-you item; web and the phone show it like any other. This side reads those items from
/// the runner's local socket (`needs.list`) and asks the person AT the Mac: macOS lets no app
/// raise the permission prompt on another program's behalf, and the runner (a launchd job)
/// gets none, so the ask opens System Settings → Privacy & Security at the place's switch.
/// Allowing it is the person's own, per-folder choice there; the runner sees the folder open
/// and closes the item by itself.
///
/// Nothing in the item is trusted to pick a URL: the place is a closed set and the
/// Settings link is chosen here.
struct PrivacyAsk: Equatable, Identifiable {
    enum Place: String, CaseIterable {
        case desktop, documents, downloads, icloud, volume

        var label: String {
            switch self {
            case .desktop: return "Desktop"
            case .documents: return "Documents"
            case .downloads: return "Downloads"
            case .icloud: return "iCloud Drive"
            case .volume: return "removable and network volumes"
            }
        }

        /// System Settings → Privacy & Security, at this place's pane. Desktop, Documents and
        /// Downloads have their own anchors; iCloud Drive and volumes live in Files and Folders.
        var settingsURL: URL {
            let anchor: String
            switch self {
            case .desktop: anchor = "Privacy_DesktopFolder"
            case .documents: anchor = "Privacy_DocumentsFolder"
            case .downloads: anchor = "Privacy_DownloadsFolder"
            case .icloud, .volume: anchor = "Privacy_FilesAndFolders"
            }
            return URL(string: "x-apple.systempreferences:com.apple.preference.security?\(anchor)")!
        }
    }

    /// What this Mac can offer for it (`detail.privacy.grant`).
    enum Grant: String {
        /// Full access: the per-folder switch in Files and Folders.
        case files
        /// The separate user: out of reach by design; grant a project folder in Isolation instead.
        case none
    }

    let id: String
    let place: Place
    /// As the runner shows it (`~/Downloads/x`), for the text only.
    let path: String
    let grant: Grant

    /// The runner's own name in the Files and Folders list (its code identity: dev.tmuxedo.mac.runner).
    static let runnerName = "tmuxedo-runner"

    var title: String { "Allow tmuxedo to open \(place.label)?" }

    var body: String {
        switch grant {
        case .files:
            return "A terminal got “Operation not permitted” opening \(path). Turn on \(place.label) for "
                + "\(Self.runnerName) in System Settings → Privacy & Security → Files and Folders."
        case .none:
            return "A terminal got “Operation not permitted” opening \(path). Terminals run as the separate "
                + "user, which keeps \(place.label) out of reach on purpose: grant a project folder in Settings → Isolation."
        }
    }

    /// The runner's privacy items in a `needs.list` answer (anything else, or malformed, is skipped).
    static func parse(_ r: [String: Any]) -> [PrivacyAsk] {
        guard r["type"] as? String == "needs_list" else { return [] }
        return (r["items"] as? [[String: Any]] ?? []).compactMap { i in
            guard let id = i["id"] as? String, id.hasPrefix("privacy-"), id.count <= 128,
                  i["source"] as? String == "core", i["kind"] as? String == "error",
                  (i["paneId"] as? String ?? "") == "",
                  let p = (i["detail"] as? [String: Any])?["privacy"] as? [String: Any],
                  let place = (p["place"] as? String).flatMap(Place.init(rawValue:)),
                  let grant = (p["grant"] as? String).flatMap(Grant.init(rawValue:))
            else { return nil }
            let path = String((p["path"] as? String ?? place.label).prefix(300))
            return PrivacyAsk(id: id, place: place, path: path, grant: grant)
        }
    }
}

/// Which asks are new since the last look (one notification per item, as with agents).
struct PrivacyAsks {
    private(set) var current: [PrivacyAsk] = []
    private var seen: Set<String> = []

    /// Take a fresh list; answers the ones not seen before. Closed items are forgotten.
    mutating func update(_ asks: [PrivacyAsk]) -> [PrivacyAsk] {
        let fresh = asks.filter { !seen.contains($0.id) }
        seen = Set(asks.map(\.id))
        current = asks
        return fresh
    }
}
