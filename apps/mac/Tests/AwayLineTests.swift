import XCTest

final class AwayLineTests: XCTestCase {
    private func agent(_ id: String, _ status: LocalAPI.AgentStatus) -> LocalAPI.Agent {
        LocalAPI.Agent(id: id, workspaceId: "w", kind: "claude", name: nil, title: nil, cwd: nil, status: status)
    }

    func testNothingHappenedIsEmpty() {
        XCTAssertEqual(AwayLine.text(finished: 0, needsYou: 0), "")
        XCTAssertEqual(AwayLine.text(agents: []), "")
    }

    func testFinishedAndNeedsYou() {
        XCTAssertEqual(AwayLine.text(finished: 2, needsYou: 1), "2 finished, 1 needs you")
        XCTAssertEqual(AwayLine.text(finished: 1, needsYou: 3), "1 finished, 3 need you")
    }

    func testOnlyOneKind() {
        XCTAssertEqual(AwayLine.text(finished: 4, needsYou: 0), "4 finished")
        XCTAssertEqual(AwayLine.text(finished: 0, needsYou: 1), "1 needs you")
        XCTAssertEqual(AwayLine.text(finished: 0, needsYou: 2), "2 need you")
    }

    func testNegativeCountsAreIgnored() {
        XCTAssertEqual(AwayLine.text(finished: -1, needsYou: 0), "")
    }

    private func away(news: Bool = true, finished: Int = 0, needsYou: Int = 0) -> LocalAPI.AwaySummary {
        LocalAPI.AwaySummary(hasNews: news, finished: finished, needsYou: needsYou, failed: 0)
    }

    func testAwaySummaryWinsWhenItHasNews() {
        let local = [agent("a", .done)]
        XCTAssertEqual(AwayLine.text(away: away(finished: 2, needsYou: 1), agents: local),
                       "Since you were away: 2 finished, 1 needs you")
        XCTAssertEqual(AwayLine.text(away: away(needsYou: 3), agents: []), "Since you were away: 3 need you")
    }

    func testFallsBackToLocalCounts() {
        let local = [agent("a", .done), agent("b", .blocked)]
        // Unavailable (offline, older runner), no news, or news without these two kinds.
        XCTAssertEqual(AwayLine.text(away: nil, agents: local), "1 finished, 1 needs you")
        XCTAssertEqual(AwayLine.text(away: away(news: false, finished: 5), agents: local), "1 finished, 1 needs you")
        XCTAssertEqual(AwayLine.text(away: LocalAPI.AwaySummary(hasNews: true, finished: 0, needsYou: 0, failed: 2), agents: local),
                       "1 finished, 1 needs you")
        XCTAssertEqual(AwayLine.text(away: nil, agents: []), "")
    }

    func testParseAway() {
        let r: [String: Any] = ["type": "away_summary", "window": ["from": "a", "until": "b"], "hasNews": true,
                                "counts": ["finished": 2, "needs_you": 1, "failed": 0, "working": 4]]
        XCTAssertEqual(LocalAPI.parseAway(r), away(finished: 2, needsYou: 1))
        XCTAssertNil(LocalAPI.parseAway(["type": "away_summary", "window": NSNull()]))
        XCTAssertNil(LocalAPI.parseAway(["type": "other"]))
    }

    func testFromAgents() {
        let agents = [agent("a", .done), agent("b", .done), agent("c", .blocked),
                      agent("d", .working), agent("e", .idle), agent("f", .unknown)]
        XCTAssertEqual(AwayLine.text(agents: agents), "2 finished, 1 needs you")
    }
}
