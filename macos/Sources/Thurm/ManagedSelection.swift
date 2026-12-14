import SwiftUI

struct ManagedSelection {
    var explicit = false
    var messages = Set<UInt64>()
    var changes: ManagedChanges?
    var files = Set<Int>()

    mutating func replace(_ snapshot: ManagedChanges?) {
        files.removeAll()
        changes = snapshot
    }

    func fields(mode: String) -> [String: Any] {
        guard explicit, mode != "delegate" else { return [:] }
        var fields: [String: Any] = ["selected_seqs": messages.sorted()]
        if let changes, !files.isEmpty {
            fields["change_paths"] = files.sorted().map { changes.files[$0].path }
            fields["change_revision"] = changes.revision
        }
        return fields
    }
}

struct ManagedSelectionView: View {
    let chat: ManagedChat
    let transfer: ManagedTransfer
    @Binding var selection: ManagedSelection
    @State private var reload = UUID()
    @State private var error: String?

    private func selected<T>(_ key: T, in values: Binding<Set<T>>) -> Binding<Bool> {
        Binding(get: { values.wrappedValue.contains(key) }, set: { on in
            if on { values.wrappedValue.insert(key) }
            else { values.wrappedValue.remove(key) }
        })
    }

    var body: some View {
        Toggle("Choose messages and tracked patches", isOn: $selection.explicit)
        if selection.explicit {
            Text("Only checked items enter the prompt. Patches are sent as text and never applied automatically.")
                .font(.caption)
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 8) {
                    HStack {
                        Text("Tracked changes since HEAD").font(.headline)
                        Button("Refresh changes") {
                            selection.replace(nil)
                            reload = UUID()
                        }
                    }
                    if let changes = selection.changes {
                        if changes.truncated { Text("Some changes were omitted by the host.").foregroundStyle(.orange) }
                        if changes.files.isEmpty { Text("No tracked patches available.") }
                        ForEach(changes.files.indices, id: \.self) { index in
                            let file = changes.files[index]
                            DisclosureGroup {
                                Text(verbatim: file.patch).font(.caption.monospaced()).textSelection(.enabled)
                            } label: {
                                Toggle(file.path, isOn: selected(index, in: $selection.files))
                            }
                        }
                    } else if let error { Text(error).foregroundStyle(.orange) }
                    else { ProgressView("Loading changes") }
                    Text("Messages").font(.headline)
                    ForEach(chat.history.rows.filter {
                        $0.end <= transfer.seq && ($0.kind == "user" || $0.kind == "assistant")
                    }) { event in
                        Toggle(isOn: selected(event.seq, in: $selection.messages)) {
                            Text("\(event.kind.capitalized) · \(event.text)").lineLimit(3).help(event.text)
                        }
                    }
                }
            }
            .task(id: reload) {
                guard selection.changes == nil else { return }
                error = nil
                do {
                    let snapshot = try await chat.changes(for: transfer.source.id)
                    if !Task.isCancelled { selection.replace(snapshot) }
                } catch {
                    if !Task.isCancelled { self.error = error.localizedDescription }
                }
            }
        } else {
            Text("The host chooses recent history automatically.").font(.caption)
        }
    }
}
