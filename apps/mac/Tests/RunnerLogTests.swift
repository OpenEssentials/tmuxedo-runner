import Combine
import XCTest

/// Regression for "the Mac app gets laggy and switching tabs takes forever while it is in use":
/// every runner line used to publish the Supervisor (re-rendering the whole dashboard and the
/// menu) and animate the log's scroll. Now a line publishes nothing on the Supervisor, and the
/// RunnerLog publishes once per flush, however many lines arrived.
@MainActor
final class RunnerLogTests: XCTestCase {
    var launcher: FakeLauncher!
    var clock: ManualScheduler!
    var logClock: ManualScheduler!
    var sup: Supervisor!
    var subs: Set<AnyCancellable> = []
    var supervisorChanges = 0
    var logChanges = 0

    override func setUp() async throws {
        launcher = FakeLauncher()
        clock = ManualScheduler()
        logClock = ManualScheduler()
        sup = Supervisor(launcher: launcher, now: { [unowned self] in self.clock.now },
                         schedule: { [unowned self] d, f in self.clock.schedule(d, f) },
                         logSchedule: { [unowned self] d, f in self.logClock.schedule(d, f) },
                         makeSpec: {
                             .success((LaunchSpec(executable: URL(fileURLWithPath: "/bin/true"), arguments: ["run"],
                                                  environment: [:], signerFD: nil), nil))
                         })
        sup.start()
        logClock.advance(1) // "starting tmuxedo-runner" is shown
        supervisorChanges = 0
        logChanges = 0
        subs = []
        sup.objectWillChange.sink { [unowned self] in self.supervisorChanges += 1 }.store(in: &subs)
        sup.runnerLog.objectWillChange.sink { [unowned self] in self.logChanges += 1 }.store(in: &subs)
    }

    override func tearDown() async throws {
        subs = []
        sup.terminateNow()
    }

    func testABurstOfLogLinesNeverPublishesTheSupervisorAndPublishesTheLogOnce() {
        let before = sup.runnerLog.lines.count
        for i in 0..<1000 { launcher.last.say("working on step \(i)") }
        drainMain(self)
        XCTAssertEqual(supervisorChanges, 0, "a log-only line re-rendered every view observing the Supervisor")
        XCTAssertEqual(logChanges, 0, "nothing is published before the flush")
        XCTAssertEqual(sup.log.count, before + 1000, "the lines are written at once")
        XCTAssertEqual(logClock.pending.count, 1, "one flush queued for the whole burst")

        logClock.advance(RunnerLog.flushDelay)
        XCTAssertEqual(logChanges, 1, "one publish per flush")
        XCTAssertEqual(sup.runnerLog.lines.count, before + 1000)
        XCTAssertEqual(sup.runnerLog.lines.last?.text, "working on step 999")
        XCTAssertEqual(sup.runnerLog.lines.map(\.id), sup.log.map(\.id))
        XCTAssertTrue(logClock.pending.isEmpty)

        logClock.advance(5)
        XCTAssertEqual(logChanges, 1, "no lines, no publish")
    }

    func testTheCapStillHoldsAfterAFlush() {
        for i in 0..<(Supervisor.maxLog + 500) { launcher.last.say("line \(i)") }
        drainMain(self)
        logClock.advance(RunnerLog.flushDelay)
        XCTAssertEqual(logChanges, 1)
        XCTAssertEqual(sup.runnerLog.lines.count, Supervisor.maxLog)
        XCTAssertEqual(sup.runnerLog.lines.last?.text, "line \(Supervisor.maxLog + 499)")
        XCTAssertEqual(sup.runnerLog.lines.first?.text, "line 500")
    }

    func testStateProofsAndTheAttachLogStayCorrectInsideABurst() {
        var lines = (0..<300).map { "noise \($0)" }
        lines.insert("2026-10-29T12:00:00Z welcomed as machine m1 (user u1, web has events up to 0)", at: 10)
        lines.insert("answered the gateway's key challenge", at: 50)
        lines.insert("remote attach: pane w1:p1", at: 100)
        lines.insert("answered the gateway's key challenge", at: 200)
        for l in lines { launcher.last.say(l) }
        drainMain(self)
        XCTAssertEqual(sup.display, .connected(since: clock.now))
        XCTAssertEqual(sup.signedProofs, 2)
        XCTAssertEqual(sup.remoteLog.map(\.text), ["remote attach: pane w1:p1"])
        // display once, signedProofs twice: the state still publishes, the 300 lines do not.
        XCTAssertLessThanOrEqual(supervisorChanges, 3)

        XCTAssertTrue(sup.runnerLog.remote.isEmpty, "not shown before the flush")
        logClock.advance(RunnerLog.flushDelay)
        XCTAssertEqual(sup.runnerLog.remote.map(\.text), ["remote attach: pane w1:p1"])
        XCTAssertEqual(logChanges, 2, "the log and the attach log, once each")
    }

    func testARefusalStillReadsTheLastLinesBeforeAnyFlush() {
        launcher.last.say("the gateway refused this machine's key proof")
        launcher.last.finish(Supervisor.exitNoRestart)
        drainMain(self)
        guard case let .refused(why) = sup.display else { return XCTFail("\(sup.display)") }
        XCTAssertTrue(why.contains("key proof"), why)
    }

    func testClearEmptiesTheViewAtOnce() {
        launcher.last.say("something")
        drainMain(self)
        logClock.advance(RunnerLog.flushDelay)
        XCTAssertFalse(sup.runnerLog.lines.isEmpty)
        sup.clearLog()
        XCTAssertTrue(sup.runnerLog.lines.isEmpty)
        XCTAssertTrue(sup.log.isEmpty)
    }

    /// Lines that arrive together share one main-queue hop, and keep their order.
    func testTheInboxQueuesOneHopPerBatch() {
        let inbox = LineInbox()
        XCTAssertTrue(inbox.put("a"))
        XCTAssertFalse(inbox.put("b"))
        XCTAssertFalse(inbox.put("c"))
        XCTAssertEqual(inbox.take(), ["a", "b", "c"])
        XCTAssertTrue(inbox.put("d"), "after a take, the next line queues a new hop")
        XCTAssertEqual(inbox.take(), ["d"])
        XCTAssertEqual(inbox.take(), [])
    }
}
