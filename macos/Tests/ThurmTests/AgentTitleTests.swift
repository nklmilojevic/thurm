import XCTest
@testable import Thurm

final class AgentTitleTests: XCTestCase {
    private func agent(
        name: String = "Antigravity",
        kind: String = "agy",
        topic: String? = nil
    ) -> AgentState {
        AgentState(name: name, kind: kind, status: .working, topic: topic)
    }

    func testTopicOverridesPaneTitle() {
        let a = agent(topic: "Fix subagent hooks")
        XCTAssertEqual(a.title(paneTitle: "agy ~/d/p/thurm", cwd: "/Users/me/d/p/thurm"), "Fix subagent hooks")
    }

    func testGenericAgyCommandAndPathTitlesFallBackToAgentName() {
        let a = agent()
        for title in [
            "",
            "   ",
            "agy",
            "AGY",
            "Antigravity",
            "agy ~/d/p/thurm",
            "AGY ~/dev/personal/thurm",
            "agy /Users/me/thurm",
            "agy ~",
            "agy .",
            "agy ..",
            "Antigravity ~/d/p/thurm",
        ] {
            XCTAssertEqual(a.title(paneTitle: title), "Antigravity", "title=\(title)")
        }

        XCTAssertEqual(a.title(paneTitle: "agy thurm", cwd: "/Users/me/thurm"), "Antigravity")
        XCTAssertEqual(a.title(paneTitle: "agy thurm", cwd: "/Users/me/thurm/"), "Antigravity")
        XCTAssertEqual(a.title(paneTitle: "agy /Users/me/thurm", cwd: "/Users/me/thurm"), "Antigravity")
        XCTAssertEqual(a.title(paneTitle: "agy /", cwd: "/"), "Antigravity")
    }

    func testNonGenericAgyAndCommandPrefixTitlesArePreserved() {
        let a = agent()
        XCTAssertEqual(a.title(paneTitle: "agy Fix login bug", cwd: "/Users/me/thurm"), "agy Fix login bug")
        XCTAssertEqual(a.title(paneTitle: "agy-helper", cwd: "/Users/me/thurm"), "agy-helper")
        XCTAssertEqual(a.title(paneTitle: "Fix login bug", cwd: "/Users/me/thurm"), "Fix login bug")
    }

    func testClaudePiAndOpenCodeGenericTitlesMatchDaemon() {
        let claude = agent(name: "Claude Code", kind: "claude")
        XCTAssertEqual(claude.title(paneTitle: "✳ Claude Code"), "Claude Code")
        XCTAssertEqual(claude.title(paneTitle: "claude"), "Claude Code")
        XCTAssertEqual(claude.title(paneTitle: "Claude Code ~/proj"), "Claude Code")
        // Default single-argument call used by iOS HostSession remains source-compatible.
        XCTAssertEqual(claude.title(paneTitle: "✳ Fix login bug"), "Fix login bug")

        let pi = agent(name: "Pi", kind: "pi")
        XCTAssertEqual(pi.title(paneTitle: "π"), "Pi")
        XCTAssertEqual(pi.title(paneTitle: "π - thurm"), "Pi")
        XCTAssertEqual(pi.title(paneTitle: "pi - thurm"), "Pi")
        XCTAssertEqual(pi.title(paneTitle: "pi ~/d/p/thurm"), "Pi")
        XCTAssertEqual(pi.title(paneTitle: "π - Fix login bug - thurm"), "π - Fix login bug - thurm")

        let opencode = agent(name: "OpenCode", kind: "opencode")
        XCTAssertEqual(opencode.title(paneTitle: "opencode ~/proj"), "OpenCode")
        XCTAssertEqual(opencode.title(paneTitle: "opencode"), "OpenCode")
    }

    func testUnicodePrefixStrippingDoesNotCrashOrMisalign() {
        let a = agent(name: "Antigravity", kind: "agy")
        // Combining acute accent / Turkish capital I with dot above should not crash on slice bounds.
        XCTAssertEqual(a.title(paneTitle: "İ ~/proj"), "İ ~/proj")
        XCTAssertEqual(AgentState.programTopic("agy café\u{0301}", agent: "Antigravity", kind: "agy"), "agy café\u{0301}")
    }

    func testAgentPanePassesCwdToAgentTitle() throws {
        let info = try XCTUnwrap(PaneInfo(json: [
            "id": 1,
            "title": "agy thurm",
            "cwd": "/Users/me/thurm/",
        ]))
        let pane = AgentPane(
            pane: .local(1),
            info: info,
            agent: agent(),
            controller: nil,
            hidden: nil
        )
        XCTAssertEqual(pane.title, "Antigravity")
    }
}
