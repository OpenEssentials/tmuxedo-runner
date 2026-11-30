import Foundation

/// The one-line digest in the menu. When the runner can fetch the owner's away summary
/// (`away.summary` on its local socket, across all their machines, docs/protocol.md
/// "Away summary"), it reads "Since you were away: 2 finished, 1 needs you". Otherwise,
/// offline or with an older runner, it falls back to this Mac's own agent list: an agent
/// that is `done` finished, one that is `blocked` needs the person.
/// Empty when nothing happened, and the menu shows nothing then.
enum AwayLine {
    static let awayPrefix = "Since you were away: "

    /// The sentence for these counts, or "" when both are zero.
    static func text(finished: Int, needsYou: Int) -> String {
        let finished = max(0, finished)
        let needsYou = max(0, needsYou)
        var parts: [String] = []
        if finished > 0 { parts.append("\(finished) finished") }
        if needsYou > 0 { parts.append(needsYou == 1 ? "1 needs you" : "\(needsYou) need you") }
        return parts.joined(separator: ", ")
    }

    /// The sentence for the agents on this Mac.
    static func text(agents: [LocalAPI.Agent]) -> String {
        text(finished: agents.filter { $0.status == .done }.count,
             needsYou: agents.filter { $0.status == .blocked }.count)
    }

    /// The owner's away summary when it has news, else this Mac's own counts.
    static func text(away: LocalAPI.AwaySummary?, agents: [LocalAPI.Agent]) -> String {
        if let away, away.hasNews {
            let line = text(finished: away.finished, needsYou: away.needsYou)
            if !line.isEmpty { return awayPrefix + line }
        }
        return text(agents: agents)
    }
}
