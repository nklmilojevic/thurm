import SwiftUI

struct ManagedRow: Identifiable {
    let event: ManagedEvent
    var activity: [ManagedEvent]
    var id: UInt64 { event.seq }

    static func timeline(_ events: [ManagedEvent], searching: Bool) -> [Self] {
        var rows: [Self] = []
        var latest = Set<[String]>()
        for event in events.reversed() {
            if !searching, ["plan", "usage"].contains(event.kind),
               !latest.insert([event.sessionId, event.turnId, event.kind]).inserted { continue }
            let work = ["tool", "command", "diff"].contains(event.kind)
            if work, !searching, let previous = rows.last?.event,
               previous.sessionId == event.sessionId, previous.turnId == event.turnId,
               rows.last?.activity.isEmpty == false {
                rows[rows.count - 1].activity.append(event)
            } else {
                rows.append(Self(event: event, activity: work ? [event] : []))
            }
        }
        return rows.reversed().map { row in
            guard let first = row.activity.last else { return row }
            return Self(event: first, activity: row.activity.reversed())
        }
    }
}

struct ManagedActivity {
    struct Step: Decodable {
        let step, status: String
    }

    static func plan(_ text: String) -> [Step]? {
        try? JSONDecoder().decode([Step].self, from: Data(text.utf8))
    }

    static func usage(_ text: String) -> String {
        guard let object = JSON.decode(text) as? [String: Any] else { return text }
        let labels = [
            ("Total", ["totalTokens", "total_tokens"]),
            ("Input", ["inputTokens", "input_tokens", "input"]),
            ("Output", ["outputTokens", "output_tokens", "output"]),
            ("Cached input", ["cachedInputTokens", "cached_input_tokens", "cacheRead", "cache_read_input_tokens"]),
            ("Cache write", ["cacheWrite", "cache_creation_input_tokens"]),
            ("Reasoning", ["reasoningOutputTokens", "reasoning_tokens"])
        ]
        let parts = labels.compactMap { label, keys -> String? in
            guard let value = keys.compactMap({ object[$0] as? NSNumber }).first,
                  CFGetTypeID(value) != CFBooleanGetTypeID(), let count = UInt64(value.stringValue) else { return nil }
            return label + " " + count.formatted()
        }
        return parts.isEmpty ? text : "Tokens · " + parts.joined(separator: " · ")
    }

    var tools: [String] = []
    var files: [Data: String] = [:]
    var failed = false
    private var unnamedPatches = 0

    init(_ events: [ManagedEvent]) {
        for event in events {
            if event.kind == "diff" {
                merge(event.text)
            } else {
                let text = event.text
                if let object = JSON.decode(text) as? [String: Any] {
                    let name = (object["tool"] ?? object["name"] ?? object["type"]) as? String ?? "Tool"
                    let status = object["status"] as? String ?? ""
                    failed = failed || status == "failed" || object["isError"] as? Bool == true
                    let details = object.keys.sorted().filter { !["type", "tool", "name", "status"].contains($0) }
                        .map { key in key + " · " + String(describing: object[key]!) }
                    tools.append(([name + " " + status] + details).joined(separator: "\n"))
                } else {
                    failed = failed || text.range(of: #"(?i)\b(failed|error|exit (code |status )?[1-9]\d*)\b"#,
                                                  options: .regularExpression) != nil
                    tools.append(text)
                }
            }
        }
    }

    private mutating func merge(_ text: String) {
        if let changes = JSON.decode(text) as? [[String: Any]] {
            for change in changes {
                guard let path = change["path"] as? String else { continue }
                files[Data(path.utf8)] = change["diff"] as? String ?? change["patch"] as? String ?? "Patch unavailable"
            }
            return
        }
        let lines = text.split(separator: "\n", omittingEmptySubsequences: false)
        var start = lines.startIndex
        for index in lines.indices where index != start && lines[index].hasPrefix("diff --git ") {
            storePatch(lines[start..<index])
            start = index
        }
        storePatch(lines[start...])
    }

    private mutating func storePatch(_ lines: ArraySlice<Substring>) {
        var path: Substring?
        for line in lines {
            if line.hasPrefix("@@") { break }
            if line.hasPrefix("--- a/") || line.hasPrefix("+++ b/") {
                path = line.dropFirst(6)
            } else if line.hasPrefix("rename to ") || line.hasPrefix("copy to ") {
                path = line.dropFirst(line.hasPrefix("rename") ? 10 : 8)
            } else if line.hasPrefix("diff --git a/") {
                // Codex writes raw paths. A filename itself can contain " b/".
                let pair = line.dropFirst("diff --git a/".count)
                let width = (pair.utf8.count - 3) / 2
                if width > 0, pair.utf8.count == 2 * width + 3, pair.utf8.prefix(width).elementsEqual(pair.utf8.suffix(width)),
                   pair.utf8.dropFirst(width).starts(with: " b/".utf8) {
                    path = Substring(String(decoding: pair.utf8.prefix(width), as: UTF8.self))
                }
            }
        }
        let key: Data
        if let path, !path.isEmpty {
            key = Data(path.utf8)
            let suffix = Data(("/" + path).utf8)
            let matches = files.keys.filter { $0.first == 47 && $0.suffix(suffix.count) == suffix }
            if matches.count == 1, let absolute = matches.first { files.removeValue(forKey: absolute) }
        } else {
            unnamedPatches += 1
            // NUL keeps unnamed sections distinct from real filenames.
            key = Data("\0Patch \(unnamedPatches)".utf8)
        }
        files[key] = lines.joined(separator: "\n")
    }
}

struct ManagedWorkView: View {
    let work: ManagedActivity
    @State private var path = Data()
    @State private var expanded = false
    var body: some View {
        DisclosureGroup(isExpanded: $expanded) {
            ForEach(work.tools.indices, id: \.self) { index in
                Text(verbatim: work.tools[index]).font(.callout.monospaced())
                Divider()
            }
            let paths = work.files.keys.sorted { $0.lexicographicallyPrecedes($1) }
            if let first = paths.first {
                let current = work.files[path] == nil ? first : path
                Picker("File", selection: Binding(get: { current }, set: { path = $0 })) {
                    ForEach(paths, id: \.self) { Text(verbatim: String(decoding: $0.drop(while: { $0 == 0 }), as: UTF8.self)).tag($0) }
                }
                Text(verbatim: work.files[current] ?? "").font(.callout.monospaced())
            }
        } label: {
            HStack {
                Text("\(work.tools.count) tools · \(work.files.count) files")
                if work.failed { Label("Reported error", systemImage: "exclamationmark.triangle").foregroundStyle(.orange) }
            }
        }
    }
}
