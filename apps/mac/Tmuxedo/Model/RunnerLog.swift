import Foundation

/// The runner's log and the remote access log, kept apart from the Supervisor so a busy
/// runner (thousands of lines a second) does not re-render the whole window.
///
/// A line is written to `entries` AT ONCE (the supervisor reads its last words to explain
/// a refusal, and tests read it), and the views see it through `lines`, which is published
/// in batches: at most once per `flushDelay`, however many lines arrived. Only the views
/// that show the log observe this object; the dashboard's header, the menu's state and the
/// tabs observe the Supervisor, which a log line no longer touches.
@MainActor
final class RunnerLog: ObservableObject {
    typealias Line = Supervisor.LogLine

    static let maxLines = 2000
    static let maxRemote = 500
    /// How long a line may wait before the views see it.
    static let flushDelay: TimeInterval = 0.15

    /// What the log views show (newest last), published once per flush.
    @Published private(set) var lines: [Line] = []
    /// Every remote attach and decision the runner reported (newest last), published once per flush.
    @Published private(set) var remote: [Line] = []

    /// Everything written so far, including what the next flush will publish.
    private(set) var entries: [Line] = []
    private(set) var remoteEntries: [Line] = []

    private var nextID = 0
    private var flushQueued = false
    private var linesDirty = false
    private var remoteDirty = false
    private let now: () -> Date
    private let schedule: (TimeInterval, @escaping @MainActor () -> Void) -> Void

    init(now: @escaping () -> Date = Date.init,
         schedule: @escaping (TimeInterval, @escaping @MainActor () -> Void) -> Void = { delay, f in
             DispatchQueue.main.asyncAfter(deadline: .now() + delay) { MainActor.assumeIsolated { f() } }
         }) {
        self.now = now
        self.schedule = schedule
    }

    func append(_ text: String, kind: LogKind) {
        nextID += 1
        entries.append(Line(id: nextID, at: now(), text: text, kind: kind))
        if entries.count > Self.maxLines { entries.removeFirst(entries.count - Self.maxLines) }
        linesDirty = true
        queueFlush()
    }

    func appendRemote(_ text: String, kind: LogKind) {
        nextID += 1
        remoteEntries.append(Line(id: nextID, at: now(), text: text, kind: kind))
        if remoteEntries.count > Self.maxRemote { remoteEntries.removeFirst(remoteEntries.count - Self.maxRemote) }
        remoteDirty = true
        queueFlush()
    }

    /// Clearing is a click: the view empties at once.
    func clear() {
        entries.removeAll()
        linesDirty = true
        flush()
    }

    /// Publish what changed since the last flush: one objectWillChange per changed list.
    func flush() {
        flushQueued = false
        if linesDirty { linesDirty = false; lines = entries }
        if remoteDirty { remoteDirty = false; remote = remoteEntries }
    }

    private func queueFlush() {
        guard !flushQueued else { return }
        flushQueued = true
        schedule(Self.flushDelay) { [weak self] in self?.flush() }
    }

    static let clock: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "HH:mm:ss"
        return f
    }()

    /// The whole log as text (Copy), including lines not yet shown.
    var text: String {
        entries.map { "\(Self.clock.string(from: $0.at)) \($0.text)" }.joined(separator: "\n")
    }
}

/// Runner lines on their way to the main queue: the reader thread puts each line here
/// and queues ONE main-queue hop for all the lines that arrive before it runs, instead
/// of one hop per line. Order is kept: a line is either taken by a hop already queued
/// or queues its own, so every line still lands before the exit queued after it.
final class LineInbox: @unchecked Sendable {
    private let lock = NSLock()
    private var lines: [String] = []
    private var hopQueued = false

    /// Adds a line; true when the caller must queue the hop that will `take()` it.
    func put(_ line: String) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        lines.append(line)
        if hopQueued { return false }
        hopQueued = true
        return true
    }

    func take() -> [String] {
        lock.lock()
        defer { lock.unlock() }
        hopQueued = false
        let out = lines
        lines = []
        return out
    }
}
