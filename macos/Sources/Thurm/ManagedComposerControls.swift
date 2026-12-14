import SwiftUI

struct ManagedQueueControls: View {
    let chat: ManagedChat
    let queue: ManagedQueue
    @State private var expanded = false

    var body: some View {
        DisclosureGroup(isExpanded: $expanded) {
            ScrollView {
                VStack(alignment: .leading) {
                    ForEach(queue.entries) { item in
                        HStack {
                            Text(verbatim: item.text).lineLimit(2).help(item.text)
                            Spacer()
                            Button("Edit") {
                                chat.queueEdit = .init(snapshot: queue, id: item.id, text: item.text)
                            }.disabled(chat.queueEdit != nil)
                                .accessibilityLabel("Edit queued prompt \(item.text.prefix(40))")
                            Button("Remove", role: .destructive) { chat.updateQueue(queue, .remove(item.id)) }
                                .accessibilityLabel("Remove queued prompt \(item.text.prefix(40))")
                        }
                    }
                }
            }.frame(maxHeight: 140)
        } label: {
            HStack {
                Text("Host queue · \(queue.entries.count) · \(queue.paused ? "Paused" : "After success")")
                Spacer()
                Button(queue.paused ? "Resume" : "Pause") {
                    chat.updateQueue(queue, queue.paused ? .resume : .pause)
                }.disabled(queue.paused && queue.turn == nil)
            }
        }.disabled(chat.offline != nil)
    }
}

struct ManagedQueueEditor: View {
    let chat: ManagedChat
    @Binding var edit: ManagedChat.QueueEdit

    var body: some View {
        let stale = edit.snapshot != chat.serverQueue
        VStack(alignment: .leading) {
            if stale {
                Text("Queue changed. Copy your edits before discarding them.").foregroundStyle(.orange)
            }
            TextField("Queued prompt", text: $edit.text, axis: .vertical).lineLimit(1...5)
            HStack {
                Button("Save") {
                    chat.updateQueue(edit.snapshot, .edit(edit.id, edit.text))
                }.disabled(stale || chat.offline != nil || edit.text.utf8.count > 32768 ||
                           edit.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                Button("Discard edit", role: .destructive) { chat.queueEdit = nil }
            }
        }
    }
}

struct ManagedAttachments: View {
    @Binding var images: [ManagedImage]
    var body: some View {
        ScrollView(.horizontal) {
            HStack {
                ForEach(images.indices, id: \.self) { index in
                    let item = images[index]
                    ManagedThumbnail(item: item)
                    Button("Remove \(item.name)", systemImage: "xmark.circle") {
                        images.remove(at: index)
                    }.labelStyle(.iconOnly).help("Remove \(item.name)")
                }
            }
        }.fixedSize(horizontal: false, vertical: true)
    }
}

private struct ManagedThumbnail: View {
    let item: ManagedImage
    @State private var preview: NSImage?
    @State private var showing = false

    var body: some View {
        Button {
            showing = true
        } label: {
            if let preview {
                Image(nsImage: preview).resizable().scaledToFit().frame(width: 36, height: 36)
            }
            Text(item.name).lineLimit(1).frame(maxWidth: 105)
        }
        .accessibilityLabel("Preview \(item.name)")
        .popover(isPresented: $showing) {
            if let preview {
                Image(nsImage: preview).resizable().scaledToFit().frame(width: 360, height: 300)
            }
        }
        .task(id: item) {
            preview = nil
            let thumbnail = await Task.detached { () -> CGImage? in
                guard let bytes = Data(base64Encoded: String(item.data.drop(while: { $0 != "," }).dropFirst())) else { return nil }
                return AgentMediaLoader.decodeThumbnailCGImage(from: bytes, maxPixelSize: 720)
            }.value
            guard let thumbnail, !Task.isCancelled else { return }
            preview = NSImage(cgImage: thumbnail, size: .zero)
        }
    }
}

struct ManagedOrganization: View {
    let chat: ManagedChat
    let thread: ManagedThread

    var body: some View {
        Button(thread.pin == true ? "Unpin" : "Pin") { chat.organize(thread, .pin, thread.pin != true) }
        Button(thread.archived == true ? "Restore" : "Archive") {
            chat.organize(thread, .archived, thread.archived != true)
        }
        if thread.taskId != nil {
            Button(thread.unread == true ? "Mark read" : "Mark unread") {
                chat.organize(thread, .unread, thread.unread != true)
            }
        }
    }
}

struct ManagedSuggestions: View {
    let chat: ManagedChat
    let activate: (ManagedShortcut) -> Void
    let resumeEditing: () -> Void

    var body: some View {
        if !chat.shortcuts.isEmpty {
            ScrollView(.horizontal) {
                HStack {
                    Text("Mac shortcuts").font(.caption)
                    ForEach(chat.shortcuts, id: \.self) { shortcut in
                        Button("/" + shortcut.rawValue + " · " + shortcut.title) {
                            guard chat.shortcuts.contains(shortcut) else { return }
                            activate(shortcut)
                        }
                    }
                }
            }.fixedSize(horizontal: false, vertical: true)
        }
        if let suggestions = chat.metadata?.suggestions(chat.draft.text), !suggestions.isEmpty {
            ScrollView(.horizontal) {
                HStack {
                    Text("Provider").font(.caption)
                    ForEach(suggestions, id: \.name) { action in
                        Button(action.name + " · " + action.description) {
                            guard chat.metadata?.suggestions(chat.draft.text).contains(where: { $0.name == action.name }) == true else { return }
                            let word = chat.draft.text.reversed().prefix { !$0.isWhitespace }
                            chat.draft.text = String(chat.draft.text.dropLast(word.count)) + action.name + " "
                            resumeEditing()
                        }
                    }
                }
            }.fixedSize(horizontal: false, vertical: true)
        }
    }
}

struct ManagedLibrary: View {
    let chat: ManagedChat
    @State private var archived = false
    @State private var filter = ""

    var body: some View {
        if let threads = chat.catalog?.threads, !threads.isEmpty {
            Divider()
            Text("Conversations on this host").font(.headline)
            if chat.supports("library") {
                HStack {
                    TextField("Search conversations", text: $filter)
                    Toggle("Archived", isOn: $archived)
                }
            }
            ForEach(threads.filter {
                !chat.supports("library") || (($0.archived == true) == archived &&
                    (filter.isEmpty || $0.title.localizedCaseInsensitiveContains(filter) ||
                     $0.cwd.localizedCaseInsensitiveContains(filter)))
            }) { item in
                HStack {
                    Button {
                        chat.select(item)
                    } label: {
                        VStack(alignment: .leading, spacing: 3) {
                            HStack {
                                if item.pin == true { Image(systemName: "pin.fill").accessibilityLabel("Pinned") }
                                if item.unread == true { Text("Unread").foregroundStyle(.tint) }
                                Text(item.title).lineLimit(1)
                                if let count = item.queueCount, count > 0 { Text("\(count) queued").font(.caption) }
                            }
                            Text("\(item.provider) · \(item.status) · \(item.cwd)")
                                .foregroundStyle(.secondary).font(.caption).lineLimit(1).truncationMode(.middle)
                        }.frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
                    }.buttonStyle(.plain)
                    if chat.supports("library") {
                        Menu("Organize") { ManagedOrganization(chat: chat, thread: item) }.fixedSize()
                    }
                }
            }
        }
    }
}
