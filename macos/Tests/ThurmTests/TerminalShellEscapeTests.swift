import Foundation
import XCTest
@testable import Thurm

@MainActor
final class TerminalShellEscapeTests: XCTestCase {
    private var shells: [String] {
        var list = ["/bin/sh", "/bin/bash", "/bin/zsh"]
        if let fish = (ProcessInfo.processInfo.environment["PATH"] ?? "").split(separator: ":")
            .map({ String($0) + "/fish" })
            .first(where: { FileManager.default.isExecutableFile(atPath: $0) }) {
            list.append(fish)
        }
        return list
    }

    private func evaluateLiteral(_ escaped: String, in shell: String) throws -> (status: Int32, stdout: Data) {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: shell)
        process.arguments = shell.hasSuffix("/fish") ? ["--no-config"] : shell.hasSuffix("/zsh") ? ["-f"] : []
        let input = Pipe()
        let output = Pipe()
        process.standardInput = input
        process.standardOutput = output
        process.standardError = Pipe()
        try process.run()
        input.fileHandleForWriting.write(Data(("printf '%s\\0' " + escaped).utf8))
        try input.fileHandleForWriting.close()
        let data = output.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        return (process.terminationStatus, data)
    }

    func testRejectsControlFormatAndLineParagraphSeparators() {
        let dangerous = [
            "a\nb",
            "a\rb",
            "a\0b",
            "a\u{1b}[201~b",
            "a\tb",
            "foo\u{0600};id;\u{0301}",
            "foo\u{0600}`id`\u{0301}",
            "a\u{2028}b",
            "a\u{2029}b",
            "a\u{202E}b",
            "a\u{200B}b",
        ]
        for sample in dangerous {
            XCTAssertNil(TerminalView.shellEscape(sample), "expected nil for \(sample.debugDescription)")
        }
        XCTAssertEqual(TerminalView.shellEscape(""), "")
        XCTAssertEqual(TerminalView.shellEscape("--output=foo"), "--output\\=foo")
    }

    func testCombiningAndMetacharacterInputsEvaluateLiterallyInAllShells() throws {
        let cases: [(input: String, expectedEscaped: String)] = [
            ("foo;\u{034F}id", "foo\\;\\\u{034F}id"),
            ("foo`id`\u{034F}", "foo\\`id\\`\\\u{034F}"),
            ("foo;\u{0301}id", "foo\\;\\\u{0301}id"),
            ("=cmd", "\\=cmd"),
            ("^old^new", "\\^old\\^new"),
            ("~root", "\\~root"),
            ("%1", "\\%1"),
            ("$(touch /tmp/should-not-run)", "\\$\\(touch\\ /tmp/should-not-run\\)"),
            ("a'b\"c\\d|&!#*?[]{}<>", "a\\'b\\\"c\\\\d\\|\\&\\!\\#\\*\\?\\[\\]\\{\\}\\<\\>"),
        ]
        for (input, expectedEscaped) in cases {
            let escaped = try XCTUnwrap(TerminalView.shellEscape(input))
            XCTAssertEqual(escaped, expectedEscaped, "escaped mismatch for \(input.debugDescription)")
            for shell in shells {
                let res = try evaluateLiteral(escaped, in: shell)
                XCTAssertEqual(res.status, 0, "\(shell): \(input)")
                XCTAssertEqual(res.stdout, Data((input + "\0").utf8), "\(shell): \(input)")
            }
        }
    }
}
