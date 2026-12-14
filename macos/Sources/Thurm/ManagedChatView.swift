import SwiftUI
import UniformTypeIdentifiers

struct ManagedDestination: View {
    let providers: [ManagedProvider]
    @Binding var provider: String
    @Binding var model: String

    var body: some View {
        Picker("Provider", selection: $provider) {
            if provider.isEmpty { Text("Select provider").tag("") }
            ForEach(providers) { item in
                Text(item.available ? item.name : "\(item.name) (unavailable)").tag(item.id).disabled(!item.available)
            }
        }.onChange(of: provider) { model = "" }
        if let entry = providers.first(where: { $0.id == provider }) {
            if entry.models.isEmpty {
                TextField("Default model", text: $model)
            } else {
                Picker("Model", selection: $model) {
                    Text("Default").tag("")
                    ForEach(entry.models, id: \.self) { Text($0).tag($0) }
                }
            }
        }
    }
}

@MainActor
struct ManagedChatView: View {
    @Bindable var chat: ManagedChat
    @ObservedObject var viewModel: AgentChatPaneViewModel
    let terminal: () -> Void
    var onFocusPane: @MainActor () -> Void = {}
    @State private var deleting = false
    @State private var handoff: ManagedTransfer?
    @State private var taskTree = false
    @State private var importing = false
    @State private var paths: (query: String, items: [AgentPathSuggestion])?
    @State private var follow = true
    @State private var shown = 60
    @FocusState private var composing: Bool
    @FocusState private var searching: Bool

    var body: some View {
        VStack(spacing: 8) {
            header
            if let message = chat.offline {
                HStack {
                    Text(message).lineLimit(2)
                    Button("Reconnect") { chat.refresh = UUID() }
                }.font(.callout)
            }
            if chat.catalog?.persistent == false {
                Label("Memory only. History is lost on daemon restart.", systemImage: "clock.badge.exclamationmark")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Divider()
            if let thread = chat.thread {
                timeline(thread)
            } else {
                library
            }
            ManagedErrorBar(chat: chat)
            if chat.thread == nil, !chat.recoveredDrafts.isEmpty {
                Menu("Recover draft") {
                    ForEach(chat.recoveredDrafts) { entry in
                        Button("\(entry.title) · \(entry.draft.text.prefix(40)) \(entry.draft.filename ?? "")") {
                            chat.recover(entry.id)
                        }
                    }
                }.disabled(chat.busy || chat.canRetry || chat.imageImport != nil)
            }
            if let event = chat.decision, let id = event.data?.decisionId {
                ManagedDecision(event: event) { answer in
                    chat.control("respond", fields: ["decision_id": id, "turn_id": event.turnId, "answer": answer])
                }.id(id).disabled(chat.busy || chat.offline != nil || chat.canRetry || chat.needsOutcomeCheck)
            }
            composer
        }
        .padding(12)
        .background(.background)
        .task(id: chat.visible ? chat.refresh : nil) { await chat.poll() }
        .onAppear { composing = viewModel.pane == SessionManager.shared.tab(for: chat.pane)?.content.focusedPane }
        .onChange(of: composing) { if composing { onFocusPane() } }
        .onChange(of: searching) { if searching { onFocusPane() } }
        .onDisappear { chat.restoreQueued() }
        .onReceive(Core.shared.connectionDidChange.filter { $0 == chat.pane.host }) { _ in
            chat.restoreQueued()
            chat.refresh = UUID()
        }
        .onChange(of: chat.providerId) {
            chat.cancelImageImport()
            chat.draft.plan = false
            chat.draft.effort = ""
            chat.draft.image = nil
            chat.draft.filename = nil
        }
        .onChange(of: chat.thread?.id) {
            shown = 60
            follow = true
            viewModel.findQuery = ""
            handoff = nil
            taskTree = false
        }
        .onChange(of: viewModel.composerFocusToken) { composing = true }
        .onChange(of: viewModel.findFocusToken) { searching = true }
        .sheet(item: $handoff) { transfer in
            ManagedTransferView(chat: chat, transfer: transfer)
        }
        .sheet(isPresented: $taskTree) { ManagedTaskTree(chat: chat) }
        .alert("Delete this conversation?", isPresented: $deleting) {
            Button("Delete history", role: .destructive) { chat.control("delete") }
            Button("Cancel", role: .cancel) {}
        } message: { Text("This removes the history from the host for all devices.") }
        .fileImporter(isPresented: $importing, allowedContentTypes: [.png, .jpeg]) { selection in
            if case .success(let url) = selection { attach(url) }
        }
    }

    private var header: some View {
        HStack {
            Menu {
                Button("New managed chat") { chat.select(nil) }
                Divider()
                ForEach(chat.catalog?.threads ?? []) { item in
                    Button("\(item.title) · \(item.status)") { chat.select(item) }
                }
            } label: {
                Label(chat.thread?.title ?? "Managed chat", systemImage: "bubble.left.and.bubble.right")
                    .lineLimit(1)
            }.menuStyle(.borderlessButton).disabled(chat.busy || chat.canRetry || chat.queued != nil)
            if let thread = chat.thread {
                Text(thread.status.capitalized).font(.caption).foregroundStyle(.secondary)
                Button("Search", systemImage: "magnifyingglass") {
                    viewModel.isFindVisible.toggle()
                    searching = viewModel.isFindVisible
                }.labelStyle(.iconOnly)
                Menu {
                    Button("Tasks (\(chat.tasks.count))…") { taskTree = true }
                    ForEach(ManagedTransfer.modes, id: \.self) { mode in
                        Button("\(mode.capitalized)…") { openTransfer(mode, thread.seq) }
                    }
                    Divider()
                    Button("Delete history…", role: .destructive) { deleting = true }.disabled(thread.active)
                } label: { Label("Hand off", systemImage: "arrow.triangle.branch") }
                .fixedSize().disabled(chat.busy || chat.canRetry || chat.queued != nil)
            }
            Button("Terminal", systemImage: "terminal", action: terminal).labelStyle(.iconOnly).help("Show Terminal (⇧⌘M)")
        }
    }

    private func openTransfer(_ mode: String, _ seq: UInt64) {
        guard let thread = chat.thread, !chat.busy, !chat.canRetry, chat.queued == nil else { return }
        chat.preview = nil
        handoff = ManagedTransfer(source: thread, mode: mode, seq: seq)
    }

    private var library: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 10) {
                Text("New conversation").font(.title2.bold())
                Text(SessionManager.shared.panes[chat.pane]?.cwd ?? "Current pane directory")
                    .font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
                ManagedDestination(providers: chat.catalog?.providers ?? [], provider: $chat.providerId, model: $chat.model)
                if let threads = chat.catalog?.threads, !threads.isEmpty {
                    Divider()
                    Text("Conversations on this host").font(.headline)
                    ForEach(threads) { item in
                        Button {
                            chat.select(item)
                        } label: {
                            VStack(alignment: .leading, spacing: 3) {
                                Text(item.title).lineLimit(1)
                                Text("\(item.provider) · \(item.status) · \(item.cwd)")
                                    .foregroundStyle(.secondary).font(.caption).lineLimit(1).truncationMode(.middle)
                            }.frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
                        }.buttonStyle(.plain)
                    }
                }
            }.padding(6).disabled(chat.busy || chat.canRetry || chat.queued != nil)
        }
    }

    private func timeline(_ thread: ManagedThread) -> some View {
        let query = viewModel.isFindVisible ? viewModel.findQuery : ""
        let rows = query.isEmpty ? Array(chat.history.rows.suffix(shown))
            : chat.history.rows.filter { $0.text.localizedCaseInsensitiveContains(query) }
        return VStack(spacing: 4) {
            Text([thread.provider, thread.model ?? "", thread.cwd].filter { !$0.isEmpty }.joined(separator: " · "))
                .font(.caption).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle).textSelection(.enabled)
            if viewModel.isFindVisible {
                HStack {
                    TextField("Find in conversation", text: $viewModel.findQuery).focused($searching)
                    Text(rows.isEmpty || query.isEmpty ? "0 matches" : "\(viewModel.activeFindMatchIndex + 1) of \(rows.count)").font(.caption)
                    Button("Previous", systemImage: "chevron.up") { viewModel.stepFind(forward: false) }.labelStyle(.iconOnly)
                    Button("Next", systemImage: "chevron.down") { viewModel.stepFind(forward: true) }.labelStyle(.iconOnly)
                    Button("Done") { viewModel.isFindVisible = false }
                }
            }
            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 12) {
                        if query.isEmpty && chat.history.rows.count > shown {
                            Button("Load earlier messages") {
                                follow = false
                                shown += 60
                                if let top = rows.first { proxy.scrollTo(top.id, anchor: .top) }
                            }
                        } else if chat.history.trimmed {
                            Text("Earlier history unavailable").font(.caption)
                        }
                        ForEach(rows) { event in
                            ManagedMessage(event: event, edit: {
                                guard chat.queued == nil && chat.draft.text.isEmpty && chat.draft.image == nil else {
                                    chat.failure = "Clear the current draft before editing another prompt."
                                    return
                                }
                                chat.draft.text = event.text
                                composing = true
                            }, fork: { openTransfer("fork", event.end) })
                            .background(!query.isEmpty && viewModel.activeFindMatchID == String(event.id) ? Color.accentColor.opacity(0.15) : Color.clear)
                        }
                        Color.clear.frame(height: 1).id("latest")
                            .onAppear { follow = true }.onDisappear { follow = false }
                    }.padding(.vertical, 8)
                }
                .defaultScrollAnchor(.bottom)
                .onChange(of: query.isEmpty ? [] : rows.map { String($0.id) }, initial: true) { _, matches in
                    viewModel.setFindMatches(matches)
                }
                .onChange(of: viewModel.scrollToItemRequest?.token) {
                    if !query.isEmpty, let id = viewModel.scrollToItemRequest?.id, let seq = UInt64(id) {
                        proxy.scrollTo(seq, anchor: .center)
                    }
                }
                .onChange(of: chat.history.cursor) {
                    if follow && query.isEmpty { proxy.scrollTo("latest", anchor: .bottom) }
                }
                .overlay(alignment: .bottomTrailing) {
                    if !follow && query.isEmpty {
                        Button("Latest", systemImage: "arrow.down") { proxy.scrollTo("latest", anchor: .bottom) }
                    }
                }
            }
        }
    }

    private var composer: some View {
        VStack(alignment: .leading, spacing: 6) {
            if chat.catalog != nil && chat.provider?.available != true {
                Text("Check provider installation and login on the host.").font(.callout)
                Button("Refresh providers") { chat.refresh = UUID() }
            }
            if chat.draft.plan || !chat.draft.effort.isEmpty {
                Text([chat.draft.plan ? "Plan mode" : "", chat.draft.effort].filter { !$0.isEmpty }.joined(separator: " · "))
                    .font(.caption).foregroundStyle(.secondary)
            }
            if chat.needsHandoff {
                Text("Use Hand off → Continue to start a new session.").font(.callout)
            }
            if let queued = chat.queued {
                HStack {
                    Text("Queued · " + queued.text).lineLimit(1)
                    Button("Edit queued prompt") { chat.restoreQueued() }
                }
            }
            if let name = chat.draft.filename {
                Button("Remove \(name)", systemImage: "xmark.circle") { chat.draft.image = nil; chat.draft.filename = nil }
            }
            if let paths, !paths.items.isEmpty, paths.query == mention {
                ScrollView(.horizontal) {
                    HStack {
                        ForEach(paths.items) { suggestion in
                            Button(suggestion.path) {
                                guard let query = mention, query == paths.query else { return }
                                chat.draft.completeMention(query, path: suggestion.path)
                                composing = true
                            }
                        }
                    }
                }.fixedSize(horizontal: false, vertical: true)
            }
            TextField("Message agent…", text: $chat.draft.text, axis: .vertical)
                .lineLimit(2...7).textFieldStyle(.plain).focused($composing).disabled(chat.queued != nil)
                .task(id: mention) {
                    paths = nil
                    guard let query = mention else { return }
                    try? await Task.sleep(for: .milliseconds(150))
                    guard !Task.isCancelled else { return }
                    AgentStreamStore.shared.searchPaths(pane: chat.pane, query: query) { matches in
                        if mention == query { paths = (query, Array(matches.prefix(8))) }
                    }
                }
            HStack {
                Menu {
                    Button("Mention file (@)") { insert("@") }
                    if chat.provider?.supports("skills") == true {
                        Button("Use skill ($)") { insert("$") }
                    }
                    if chat.provider?.supports("commands") == true {
                        Button("Slash command (/)") { insert("/") }
                    }
                    if chat.provider?.supports("images") == true {
                        Button("Attach image…") { importing = true }
                    }
                    Divider()
                    if chat.provider?.supports("plan") == true { Toggle("Plan mode", isOn: $chat.draft.plan) }
                    if chat.provider?.supports("effort") == true {
                        Picker("Effort", selection: $chat.draft.effort) {
                            Text("Default").tag("")
                            ForEach(["low", "medium", "high"], id: \.self) { Text($0.capitalized).tag($0) }
                        }
                    }
                } label: {
                    Label("Options", systemImage: "slider.horizontal.3")
                }.fixedSize().disabled(chat.queued != nil)
                Spacer(minLength: 0)
                if let thread = chat.thread, thread.active, let turn = thread.observedTurn {
                    if chat.provider?.supports("interrupt_turn") == true {
                        Button("Stop") { chat.control("interrupt", fields: ["turn_id": turn]) }.disabled(chat.offline != nil)
                    }
                    if chat.provider?.supports("steer") == true {
                        Button("Steer") { chat.send(steer: true, observedTurn: turn) }.disabled(!ready || chat.draft.image != nil)
                    }
                }
                let queueing = chat.thread?.active == true
                let prior = chat.thread?.observedTurn
                Button(queueing ? "Queue" : "Send") {
                    guard prior == chat.thread?.observedTurn, queueing == (chat.thread?.active == true) else { return }
                    chat.send(observedTurn: queueing ? prior : nil)
                }
                    .buttonStyle(.borderedProminent).keyboardShortcut(.return, modifiers: .command)
                    .disabled(!ready || chat.needsHandoff || (queueing && prior == nil))
            }
        }
        .disabled(chat.busy || chat.canRetry || chat.needsOutcomeCheck)
        .padding(10).background(.quaternary, in: RoundedRectangle(cornerRadius: 10))
    }

    private var mention: String? {
        if let thread = chat.thread, thread.pane != chat.pane.id ||
            thread.cwd != SessionManager.shared.panes[chat.pane]?.cwd { return nil }
        return chat.draft.mention
    }

    private func insert(_ marker: String) {
        if chat.draft.text.last?.isWhitespace == false { chat.draft.text += " " }
        chat.draft.text += marker
        composing = true
    }

    private var ready: Bool {
        chat.imageImport == nil && chat.offline == nil && chat.queued == nil && chat.provider?.available == true && !chat.draft.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && (chat.draft.image == nil || chat.provider?.supports("images") == true)
    }

    private func attach(_ url: URL) {
        let token = chat.beginImageImport()
        Task {
            let dataURL = await Task.detached { () -> String? in
                guard let bytes = AgentStreamStore.readRegularFileNoFollow(at: url), bytes.count <= 2 * 1024 * 1024,
                      let mime = AgentMediaPolicy.mimeType(forPathOrURL: url.path),
                      let valid = try? AgentMediaLoader.validateRasterPayload(bytes, declaredMime: mime) else { return nil }
                return "data:\(valid);base64," + bytes.base64EncodedString()
            }.value
            chat.finishImageImport(token, data: dataURL, name: url.lastPathComponent)
        }
    }
}

struct ManagedErrorBar: View {
    let chat: ManagedChat
    var body: some View {
        if chat.needsOutcomeCheck {
            VStack(alignment: .leading) {
                Text("The host could not verify the previous request. Check conversation history, the provider and the project before starting another operation.")
                Button("I checked the previous outcome") { chat.confirmOutcomeChecked() }
            }
        } else if let error = chat.failure {
            HStack {
                Text(error).foregroundStyle(.red).textSelection(.enabled)
                if chat.canRetry {
                    Button("Check receipt") { chat.retry() }
                    Button("Check manually") { chat.checkOutcomeManually() }
                } else {
                    Button("Dismiss") { chat.discardError() }
                }
            }
        }
    }
}

private struct ManagedDecision: View {
    let event: ManagedEvent
    let answer: (String) -> Void
    @State private var reply = ""
    var body: some View {
        VStack(alignment: .leading) {
            ScrollView { Text(verbatim: event.text).textSelection(.enabled) }.frame(maxHeight: 100)
            if let choices = event.data?.choices, !choices.isEmpty {
                ScrollView(.horizontal) {
                    HStack { ForEach(choices, id: \.self) { choice in Button(choice) { answer(choice) } } }
                }
            }
            if event.allowsFreeText {
                HStack {
                    TextField("Your response", text: $reply)
                    if reply.utf8.count > 4096 { Text("Limit 4 KiB").foregroundStyle(.red) }
                    Button("Respond") { answer(reply) }.disabled(!ManagedChat.validAnswer(reply))
                }
            }
        }.padding(8).background(.tint.opacity(0.1), in: RoundedRectangle(cornerRadius: 8))
    }
}

private struct ManagedMessage: View {
    let event: ManagedEvent
    let edit, fork: () -> Void
    @State private var expanded = false
    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack {
                Text(event.kind == "user" ? "You" : event.kind.capitalized).font(.caption.bold())
                Spacer()
                Menu {
                    Button("Copy") {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(event.text, forType: .string)
                    }
                    if event.kind == "user" { Button("Edit as draft", action: edit) }
                    Button("Fork here…", action: fork)
                } label: { Image(systemName: "ellipsis") }.menuStyle(.borderlessButton).fixedSize()
                    .accessibilityLabel("Message actions")
            }.foregroundStyle(.secondary)
            switch event.kind {
            case "tool", "diff", "command":
                DisclosureGroup(isExpanded: $expanded) {
                    Text(verbatim: event.text).font(.system(.callout, design: .monospaced))
                } label: { Text(verbatim: event.text).lineLimit(1) }
            case "assistant", "plan":
                let pieces = event.text.components(separatedBy: "```")
                ForEach(pieces.indices, id: \.self) { i in
                    if i.isMultiple(of: 2) {
                        Text((try? AttributedString(markdown: pieces[i],
                            options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace))) ?? AttributedString(pieces[i]))
                    } else {
                        Text(verbatim: pieces[i]).font(.system(.callout, design: .monospaced))
                            .padding(8).background(.quaternary, in: RoundedRectangle(cornerRadius: 6))
                    }
                }
            default:
                Text(verbatim: event.text).foregroundStyle(event.kind == "error" ? Color.red : Color.primary)
            }
        }
        .textSelection(.enabled)
        .environment(\.openURL, OpenURLAction { ["http", "https"].contains($0.scheme?.lowercased()) ? .systemAction : .discarded })
    }
}
