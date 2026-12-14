import SwiftUI

struct ManagedTransfer: Identifiable {
    static let modes = ["continue", "review", "fork", "delegate"]
    let id = UUID()
    let source: ManagedThread
    let mode: String
    let seq: UInt64

    func refreshed(from thread: ManagedThread?) -> Self {
        guard mode != "fork", let thread, thread.id == source.id else { return self }
        return Self(source: thread, mode: mode, seq: thread.seq)
    }

    func fields(provider: String, model: String, instruction: String, isolation: String) -> [String: Any] {
        var payload: [String: Any] = [
            "thread_id": source.id, "seq": seq, "mode": mode, "provider": provider,
            "text": instruction, "isolation": isolation
        ]
        if !model.isEmpty { payload["model"] = model }
        return payload
    }
}

@MainActor
struct ManagedTransferView: View {
    let chat: ManagedChat
    let transfer: ManagedTransfer
    @Environment(\.dismiss) private var dismiss
    @State private var updated: ManagedTransfer?
    @State private var provider = ""
    @State private var model = ""
    @State private var instruction = ""
    @State private var isolation = "shared"
    @State private var approved = false
    @State private var committing = false

    var body: some View {
        let current = updated ?? transfer
        VStack(alignment: .leading, spacing: 12) {
            Text(transfer.mode.capitalized).font(.title2.bold())
            Text("\(current.source.title) · through event \(current.seq)").lineLimit(2)
            if current.refreshed(from: chat.thread).seq != current.seq {
                Button("Use latest history") {
                    updated = current.refreshed(from: chat.thread)
                    chat.preview = nil
                    chat.discardError()
                    approved = false
                    committing = false
                }.disabled(chat.canRetry)
            }
            if let preview = chat.preview {
                let destination = preview.model ?? model
                Text("\(preview.provider ?? provider) · \(destination.isEmpty ? "Default model" : destination) · \(preview.isolation ?? isolation)")
                Text(preview.cwd).font(.callout.monospaced()).textSelection(.enabled)
                if !preview.omissions.isEmpty {
                    ScrollView { Text(preview.omissions.joined(separator: "\n")).textSelection(.enabled) }.frame(maxHeight: 80).foregroundStyle(.orange)
                }
                Text("Exact outgoing prompt").font(.headline)
                ScrollView {
                    Text(verbatim: preview.content).font(.body.monospaced()).textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }.padding(8).background(.quaternary, in: RoundedRectangle(cornerRadius: 8))
                if (preview.isolation ?? isolation) == "shared" {
                    Toggle("Allow this agent to read and modify the shared checkout, including uncommitted files.", isOn: $approved)
                }
            } else {
                ManagedDestination(providers: chat.catalog?.providers.filter { $0.supports("handoff") } ?? [],
                                   provider: $provider, model: $model).disabled(chat.canRetry)
                TextField("Instructions for the agent", text: $instruction, axis: .vertical).lineLimit(3...8).disabled(chat.canRetry)
                Picker("Checkout", selection: $isolation) {
                    Text("Shared").tag("shared")
                    if !chat.pane.isRemote { Text("New worktree").tag("worktree") }
                }.pickerStyle(.segmented).disabled(chat.canRetry)
                Text(isolation == "shared" ? "The agent can see dirty and untracked files in the current checkout."
                     : "The new checkout starts at HEAD. Uncommitted changes stay in the original checkout.")
                    .font(.callout).foregroundStyle(.secondary)
                Spacer()
            }
            ManagedErrorBar(chat: chat)
            HStack {
                Button("Cancel") {
                    if chat.canRetry { chat.checkOutcomeManually() }
                    else if !committing { chat.discardError() }
                    chat.preview = nil
                    dismiss()
                }.keyboardShortcut(.cancelAction).disabled(chat.busy)
                Spacer()
                if let preview = chat.preview {
                    Button("Edit") { chat.preview = nil; approved = false }.disabled(chat.canRetry)
                    Button("Send to agent") {
                        committing = true
                        chat.commit(preview)
                    }.buttonStyle(.borderedProminent)
                        .disabled(((preview.isolation ?? isolation) == "shared" && !approved) || chat.canRetry || chat.offline != nil)
                } else {
                    Button("Preview") {
                        chat.prepare(current.fields(provider: provider, model: model,
                                                     instruction: instruction, isolation: isolation))
                    }.disabled(provider.isEmpty || instruction.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || chat.canRetry)
                }
            }
        }
        .disabled(chat.busy)
        .interactiveDismissDisabled(chat.busy || chat.canRetry)
        .padding(20).frame(width: 520, height: 500)
        .onChange(of: chat.preview?.previewId) {
            if committing && chat.preview == nil { dismiss() }
        }
        .onChange(of: chat.failure) { if chat.failure != nil && !chat.canRetry { committing = false } }
    }
}

@MainActor
struct ManagedTaskTree: View {
    let chat: ManagedChat
    @Environment(\.dismiss) private var dismiss
    @State private var cancelling: ManagedThread?

    static func descendants(root: String, threads: [ManagedThread]) -> [(thread: ManagedThread, depth: Int)] {
        var visited: Set<String> = [root]
        var output: [(ManagedThread, Int)] = []
        func append(_ parent: String, _ depth: Int) {
            guard depth <= 32 else { return }
            for item in threads where item.parentId == parent && visited.insert(item.id).inserted {
                output.append((item, depth))
                append(item.id, depth + 1)
            }
        }
        append(root, 0)
        return output
    }

    var body: some View {
        VStack(alignment: .leading) {
            Text("Tasks and branches").font(.title2.bold())
            if let root = chat.thread {
                if let parent = chat.catalog?.threads.first(where: { $0.id == root.parentId }) {
                    Button("Open parent · \(parent.title)") { chat.select(parent); dismiss() }
                        .disabled(chat.canRetry || chat.queued != nil)
                }
                Text(root.title).font(.headline)
                let rows = Self.descendants(root: root.id, threads: chat.tasks + (chat.catalog?.threads ?? []))
                List(rows, id: \.thread.id) { row in
                    let child = row.thread
                    HStack {
                        VStack(alignment: .leading) {
                            Text(child.title).lineLimit(2)
                            Text("\(child.provider) · \(child.status)").font(.caption).foregroundStyle(.secondary)
                        }
                        Spacer()
                        Button("Open chat & diffs") { chat.select(child); dismiss() }
                        if child.taskId != nil {
                            if child.active && child.observedTurn != nil {
                                Button("Cancel task", role: .destructive) { cancelling = child }
                            }
                            Button("Result") { chat.showResult(child) }
                        }
                    }.padding(.leading, CGFloat(min(row.depth, 6)) * 12)
                }.disabled(chat.canRetry).overlay {
                    if rows.isEmpty { Text("Delegate from Hand off to create a task.").foregroundStyle(.secondary) }
                }
            }
            if let result = chat.result {
                ScrollView { Text(verbatim: result).textSelection(.enabled) }.frame(maxHeight: 160)
            }
            ManagedErrorBar(chat: chat)
            Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
        }
        .padding(18).frame(width: 540, height: 430)
        .disabled(chat.busy)
        .onDisappear { chat.result = nil }
        .alert("Cancel \(cancelling?.title ?? "task")?", isPresented: Binding(
            get: { cancelling != nil }, set: { if !$0 { cancelling = nil } }
        ), presenting: cancelling) { task in
            Button("Cancel task", role: .destructive) {
                if let id = task.taskId, let turn = task.observedTurn {
                    chat.control("cancel", fields: ["task_id": id, "turn_id": turn])
                }
            }
            Button("Keep running", role: .cancel) {}
        }
    }
}
