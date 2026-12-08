import AppKit
import Observation
import SwiftUI

/// Per-window selection state for the right-side todo inspector drawer.
@MainActor
@Observable
final class TodoInspectorState {
    /// Currently focused pane in this window (used when `pinnedList == nil`).
    var focusedPane: PaneKey
    /// Explicit list selection (e.g. a shared named list); `nil` auto-follows `focusedPane`.
    var pinnedList: (host: HostId, key: TodoListKey)? {
        didSet {
            let changed = oldValue?.host != pinnedList?.host || oldValue?.key != pinnedList?.key
            if changed {
                onPinnedListChange?(pinnedList)
            }
        }
    }
    var searchText: String = ""
    var isSearchVisible: Bool = false
    @ObservationIgnored var onPinnedListChange: (((host: HostId, key: TodoListKey)?) -> Void)?

    init(focusedPane: PaneKey) {
        self.focusedPane = focusedPane
    }

    var activeHost: HostId {
        pinnedList?.host ?? focusedPane.host
    }

    var activeListKey: TodoListKey {
        pinnedList?.key ?? .pane(focusedPane.id)
    }

    var isFollowingFocusedPane: Bool {
        pinnedList == nil
    }
}

/// Hosts the SwiftUI `TodoInspectorView` inside an `NSViewController` for `NSSplitViewController`.
@MainActor
final class TodoInspectorController: NSViewController {
    let state: TodoInspectorState
    var onClose: (() -> Void)?
    private var hosting: NSHostingController<TodoInspectorView>?

    init(focusedPane: PaneKey) {
        self.state = TodoInspectorState(focusedPane: focusedPane)
        super.init(nibName: nil, bundle: nil)
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func loadView() {
        let root = TodoInspectorView(
            store: TodoStore.shared,
            state: state,
            onClose: { [weak self] in self?.onClose?() }
        )
        let host = NSHostingController(rootView: root)
        host.sizingOptions = []
        addChild(host)
        self.hosting = host
        self.view = host.view
    }

    func updateFocus(_ pane: PaneKey) {
        if state.focusedPane != pane {
            state.focusedPane = pane
        }
    }

    func selectList(host: HostId, key: TodoListKey?) {
        if let key {
            state.pinnedList = (host, key)
        } else {
            state.pinnedList = nil
        }
    }
}

/// Persistent per-inspector inline edit session keyed by `(host, list, itemID)`.
/// Draft keystrokes live in `draftBox` so only the active editing field observes them
/// without invalidating `TodoInspectorView` or re-running fuzzy matching, while preserving
/// an unfinished draft if the row is temporarily collapsed or filtered out.
@MainActor
@Observable
final class TodoEditSession {
    struct Target: Equatable, Sendable {
        let host: HostId
        let list: TodoListKey
        let itemID: UInt64
    }

    @MainActor
    @Observable
    final class DraftBox {
        var text: String = ""
    }

    private(set) var activeTarget: Target? = nil
    let draftBox = DraftBox()

    func isEditing(host: HostId, list: TodoListKey, itemID: UInt64) -> Bool {
        activeTarget == Target(host: host, list: list, itemID: itemID)
    }

    func beginEditing(host: HostId, list: TodoListKey, item: TodoItem) {
        let target = Target(host: host, list: list, itemID: item.id)
        if activeTarget != target {
            draftBox.text = item.text
            activeTarget = target
        }
    }

    func endEditing() {
        activeTarget = nil
        draftBox.text = ""
    }
}

// MARK: - SwiftUI Views

struct TodoInspectorView: View {
    let store: TodoStore
    @Bindable var state: TodoInspectorState
    var showCloseButton: Bool = true
    let onClose: () -> Void

    @State private var collapsedGroups: Set<String> = []
    @State private var newItemText: String = ""
    @State private var targetGroupTitle: String? = nil
    @State private var editSession = TodoEditSession()
    @State private var showNewGroupSheet: Bool = false
    @State private var newGroupTitle: String = ""
    @State private var showClearConfirm: Bool = false
    @FocusState private var searchFocused: Bool
    @FocusState private var addFocused: Bool

    private var chrome: ChromePalette {
        _ = store.themeRevision
        return SessionManager.shared.config.chrome
    }

    private var activeList: TodoList? {
        store.list(host: state.activeHost, key: state.activeListKey)
    }

    private var namedLists: [TodoList] {
        store.namedLists(on: state.activeHost)
    }

    private var headerTitle: String {
        if let pinned = state.pinnedList {
            return pinned.key.displayLabel
        }
        let info = SessionManager.shared.panes[state.focusedPane]
        let t = PaneHeader.title(of: state.focusedPane, info: info)
        return t.isEmpty ? "Pane \(state.focusedPane.id)" : t
    }

    var body: some View {
        VStack(spacing: 0) {
            headerBar
            if state.isSearchVisible {
                searchBar
            }
            Divider()
                .overlay { Color(nsColor: chrome.divider) }
            contentArea
            Divider()
                .overlay { Color(nsColor: chrome.divider) }
            footerBar
        }
        .background(Color(nsColor: chrome.surface))
        .foregroundStyle(Color(nsColor: chrome.contentPrimary))
        .frame(minWidth: 250, maxWidth: .infinity, maxHeight: .infinity)
        .onChange(of: store.listsByHost) { _, _ in
            if let pinned = state.pinnedList,
               case .named = pinned.key,
               store.list(host: pinned.host, key: pinned.key) == nil {
                state.pinnedList = nil
            }
        }
        .confirmationDialog(
            "Clear \"\(headerTitle)\"?",
            isPresented: $showClearConfirm,
            titleVisibility: .visible
        ) {
            Button("Clear Checklist", role: .destructive) {
                store.clearList(host: state.activeHost, list: state.activeListKey)
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("This removes every item in this checklist and cannot be undone.")
        }
    }

    private var headerBar: some View {
        HStack(spacing: 8) {
            if let summary = activeList?.summary, summary.total > 0 {
                TodoProgressRing(
                    progress: summary.progress,
                    tint: summary.isAllDone ? Color(nsColor: chrome.success) : Color(nsColor: chrome.info),
                    track: Color(nsColor: chrome.control),
                    size: 16,
                    lineWidth: 2.2
                )
            } else {
                Image(systemName: "checklist")
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.contentSecondary))
            }

            Menu {
                Button {
                    state.pinnedList = nil
                } label: {
                    Label("Follow Focused Pane", systemImage: state.isFollowingFocusedPane ? "checkmark" : "scope")
                }

                if !namedLists.isEmpty {
                    Divider()
                    ForEach(namedLists, id: \.list.storageKey) { named in
                        Button {
                            state.pinnedList = (state.activeHost, named.list)
                        } label: {
                            let isSelected = state.pinnedList?.key == named.list
                            let s = named.summary
                            Label(
                                "\(named.list.displayLabel) (\(s.done)/\(s.total))",
                                systemImage: isSelected ? "checkmark" : "list.bullet"
                            )
                        }
                    }
                }

                Divider()
                Button {
                    showNewGroupSheet.toggle()
                } label: {
                    Label("New Group…", systemImage: "folder.badge.plus")
                }
                if activeList != nil {
                    Button(role: .destructive) {
                        showClearConfirm = true
                    } label: {
                        Label("Clear Checklist", systemImage: "trash")
                    }
                }
            } label: {
                HStack(spacing: 4) {
                    Text(headerTitle)
                        .font(.system(size: 12.5, weight: .semibold))
                        .lineLimit(1)
                        .truncationMode(.tail)
                    Image(systemName: "chevron.down")
                        .font(.system(size: 9, weight: .semibold))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                }
            }
            .menuStyle(.borderlessButton)
            .fixedSize(horizontal: false, vertical: true)

            Spacer(minLength: 4)

            if let summary = activeList?.summary, summary.total > 0 {
                Text("\(summary.done)/\(summary.total)")
                    .font(.system(size: 11, weight: .medium).monospacedDigit())
                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
            }

            Button {
                withAnimation(.easeInOut(duration: 0.15)) {
                    state.isSearchVisible.toggle()
                    if !state.isSearchVisible {
                        state.searchText = ""
                    } else {
                        searchFocused = true
                    }
                }
            } label: {
                Image(systemName: "magnifyingglass")
                    .font(.system(size: 11.5, weight: .medium))
                    .foregroundStyle(Color(nsColor: state.isSearchVisible ? chrome.info : chrome.contentSecondary))
                    .frame(width: 22, height: 22)
            }
            .buttonStyle(.plain)
            .help("Filter items")
            .accessibilityLabel("Filter items")

            if showCloseButton {
                Button(action: onClose) {
                    Image(systemName: "xmark")
                        .font(.system(size: 11, weight: .medium))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                        .frame(width: 22, height: 22)
                }
                .buttonStyle(.plain)
                .help("Hide Todo Inspector")
                .accessibilityLabel("Hide Todo Inspector")
            }
        }
        .padding(.horizontal, 12)
        .padding(.top, 10)
        .padding(.bottom, 8)
    }

    private var searchBar: some View {
        HStack(spacing: 6) {
            Image(systemName: "magnifyingglass")
                .font(.system(size: 11))
                .foregroundStyle(Color(nsColor: chrome.contentTertiary))
            TextField("Filter tasks…", text: $state.searchText)
                .textFieldStyle(.plain)
                .font(.system(size: 12))
                .focused($searchFocused)
                .onExitCommand {
                    state.searchText = ""
                    state.isSearchVisible = false
                }
            if !state.searchText.isEmpty {
                Button {
                    state.searchText = ""
                } label: {
                    Image(systemName: "xmark.circle.fill")
                        .font(.system(size: 11))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Clear filter")
            }
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 5)
        .background(
            RoundedRectangle(cornerRadius: 6, style: .continuous)
                .fill(Color(nsColor: chrome.control))
        )
        .padding(.horizontal, 10)
        .padding(.bottom, 8)
    }

    struct FilteredGroup: Identifiable, Equatable {
        let id: String
        let group: TodoGroup
        let matches: [UInt64: Set<Int>]
    }

    static func stableGroupKey(title: String, occurrence: Int) -> String {
        "\(occurrence):\(title)"
    }

    static func filteredGroups(in list: TodoList, query rawQuery: String) -> [FilteredGroup] {
        let query = rawQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        var titleCounts: [String: Int] = [:]
        titleCounts.reserveCapacity(list.groups.count)
        var out: [FilteredGroup] = []
        out.reserveCapacity(list.groups.count)

        for g in list.groups {
            let occurrence = titleCounts[g.title, default: 0]
            titleCounts[g.title] = occurrence + 1
            let stableKey = stableGroupKey(title: g.title, occurrence: occurrence)

            if query.isEmpty {
                out.append(FilteredGroup(id: stableKey, group: g, matches: [:]))
                continue
            }

            var matchedItems: [TodoItem] = []
            var matchMap: [UInt64: Set<Int>] = [:]
            for item in g.items {
                if let indices = TodoFuzzyMatch.matchIndices(query: query, in: item.text) {
                    matchedItems.append(item)
                    matchMap[item.id] = indices
                }
            }
            if !matchedItems.isEmpty {
                out.append(FilteredGroup(
                    id: stableKey,
                    group: TodoGroup(title: g.title, progress: g.progress, items: matchedItems),
                    matches: matchMap
                ))
            }
        }
        return out
    }

    @ViewBuilder
    private var contentArea: some View {
        if let list = activeList, !list.isEmpty {
            let filtered = Self.filteredGroups(in: list, query: state.searchText)
            if filtered.isEmpty {
                VStack(spacing: 8) {
                    Spacer()
                    Image(systemName: "magnifyingglass")
                        .font(.system(size: 20))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    Text("No matching items")
                        .font(.system(size: 12.5, weight: .medium))
                        .foregroundStyle(Color(nsColor: chrome.contentSecondary))
                    Spacer()
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 14) {
                        ForEach(filtered) { entry in
                            groupSection(entry: entry)
                        }
                    }
                    .padding(.horizontal, 12)
                    .padding(.vertical, 12)
                }
            }
        } else {
            emptyState
        }
    }

    @ViewBuilder
    private func groupSection(entry: FilteredGroup) -> some View {
        let group = entry.group
        let matches = entry.matches
        let collapseKey = entry.id
        let isCollapsed = collapsedGroups.contains(collapseKey) && state.searchText.isEmpty
        let progress = group.progressFraction
        let allDone = !group.items.isEmpty && group.items.allSatisfy { $0.status == .done }

        VStack(alignment: .leading, spacing: 6) {
            if !group.title.isEmpty {
                Button {
                    withAnimation(.easeInOut(duration: 0.16)) {
                        if isCollapsed {
                            collapsedGroups.remove(collapseKey)
                        } else {
                            collapsedGroups.insert(collapseKey)
                        }
                    }
                } label: {
                    HStack(spacing: 8) {
                        TodoProgressRing(
                            progress: progress,
                            tint: allDone ? Color(nsColor: chrome.success) : Color(nsColor: chrome.info),
                            track: Color(nsColor: chrome.control),
                            size: 16,
                            lineWidth: 2.2
                        )
                        Text(group.title)
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(Color(nsColor: chrome.contentPrimary))
                            .lineLimit(1)
                        Spacer(minLength: 4)
                        Text("\(group.items.filter { $0.status == .done }.count)/\(group.items.count)")
                            .font(.system(size: 10.5, weight: .medium).monospacedDigit())
                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                        Image(systemName: isCollapsed ? "chevron.right" : "chevron.down")
                            .font(.system(size: 9, weight: .semibold))
                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)

                Rectangle()
                    .fill(Color(nsColor: chrome.divider))
                    .frame(height: 1)
                    .padding(.bottom, 2)
            }

            if !isCollapsed {
                VStack(alignment: .leading, spacing: 3) {
                    ForEach(group.items) { item in
                        let isEditing = editSession.isEditing(
                            host: state.activeHost,
                            list: state.activeListKey,
                            itemID: item.id
                        )
                        TodoItemRow(
                            item: item,
                            matchedIndices: matches[item.id] ?? [],
                            isEditing: isEditing,
                            editDraftBox: editSession.draftBox,
                            chrome: chrome,
                            onToggle: {
                                store.toggleItem(host: state.activeHost, list: state.activeListKey, id: item.id)
                            },
                            onSetActive: {
                                store.setStatus(host: state.activeHost, list: state.activeListKey, ids: [item.id], status: .active)
                            },
                            onDelete: {
                                if isEditing {
                                    editSession.endEditing()
                                }
                                store.removeItem(host: state.activeHost, list: state.activeListKey, id: item.id)
                            },
                            onBeginEdit: {
                                editSession.beginEditing(host: state.activeHost, list: state.activeListKey, item: item)
                            },
                            onCommitEdit: { updatedText in
                                store.editItem(host: state.activeHost, list: state.activeListKey, id: item.id, text: updatedText)
                                editSession.endEditing()
                            },
                            onCancelEdit: {
                                editSession.endEditing()
                            }
                        )
                    }
                }
            }
        }
    }

    private var emptyState: some View {
        VStack(spacing: 10) {
            Spacer()
            Image(systemName: "checklist")
                .font(.system(size: 26, weight: .light))
                .foregroundStyle(Color(nsColor: chrome.contentTertiary))
            Text("No tasks yet")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(Color(nsColor: chrome.contentSecondary))
            Text("Add tasks below, or let an agent write its plan with `thurm todo set`.")
                .font(.system(size: 11.5))
                .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                .multilineTextAlignment(.center)
                .padding(.horizontal, 18)

            if !namedLists.isEmpty && state.isFollowingFocusedPane {
                VStack(spacing: 5) {
                    Text("Shared lists on this host")
                        .font(.system(size: 10.5, weight: .medium))
                        .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                        .padding(.top, 6)
                    ForEach(namedLists, id: \.list.storageKey) { named in
                        let s = named.summary
                        Button {
                            state.pinnedList = (state.activeHost, named.list)
                        } label: {
                            HStack(spacing: 6) {
                                TodoProgressRing(
                                    progress: s.progress,
                                    tint: s.isAllDone ? Color(nsColor: chrome.success) : Color(nsColor: chrome.info),
                                    track: Color(nsColor: chrome.control),
                                    size: 12,
                                    lineWidth: 1.8
                                )
                                Text(named.list.displayLabel)
                                    .font(.system(size: 11.5, weight: .medium))
                                Text("\(s.done)/\(s.total)")
                                    .font(.system(size: 10.5).monospacedDigit())
                                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                            }
                            .padding(.horizontal, 9)
                            .padding(.vertical, 4)
                            .background(
                                Capsule().fill(Color(nsColor: chrome.control))
                            )
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
            Spacer()
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private var footerBar: some View {
        VStack(spacing: 6) {
            if showNewGroupSheet {
                HStack(spacing: 6) {
                    TextField("Group title…", text: $newGroupTitle)
                        .textFieldStyle(.plain)
                        .font(.system(size: 12))
                        .onSubmit(submitNewGroup)
                    Button("Add", action: submitNewGroup)
                        .buttonStyle(.borderedProminent)
                        .controlSize(.mini)
                    Button {
                        showNewGroupSheet = false
                        newGroupTitle = ""
                    } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: 10))
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 5)
                .background(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .fill(Color(nsColor: chrome.control))
                )
            }

            HStack(spacing: 6) {
                Image(systemName: "plus")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                TextField("Add task…", text: $newItemText)
                    .textFieldStyle(.plain)
                    .font(.system(size: 12))
                    .focused($addFocused)
                    .onSubmit(submitNewItem)

                if let list = activeList, list.summary.active > 0 {
                    Button {
                        store.nextItem(host: state.activeHost, list: state.activeListKey)
                    } label: {
                        Text("Next")
                            .font(.system(size: 11, weight: .medium))
                            .padding(.horizontal, 7)
                            .padding(.vertical, 3)
                            .background(
                                RoundedRectangle(cornerRadius: 5, style: .continuous)
                                    .fill(Color(nsColor: chrome.info).opacity(0.16))
                            )
                            .foregroundStyle(Color(nsColor: chrome.info))
                    }
                    .buttonStyle(.plain)
                    .help("Finish active item and start next")
                }
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 6)
            .background(
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .fill(Color(nsColor: chrome.control))
            )
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 8)
    }

    private func submitNewItem() {
        let text = newItemText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        store.addItem(host: state.activeHost, list: state.activeListKey, group: targetGroupTitle, text: text)
        newItemText = ""
    }

    private func submitNewGroup() {
        let title = newGroupTitle.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !title.isEmpty else { return }
        store.addGroup(host: state.activeHost, list: state.activeListKey, title: title)
        newGroupTitle = ""
        showNewGroupSheet = false
    }
}

/// Extracted row view owning local hover state so pointer hover never invalidates
/// `TodoInspectorView` or re-runs fuzzy matching across the checklist. Active inline edit
/// drafts live in `TodoEditSession.DraftBox`, observed only while `isEditing` is true.
@MainActor
struct TodoItemRow: View {
    let item: TodoItem
    let matchedIndices: Set<Int>
    let isEditing: Bool
    let editDraftBox: TodoEditSession.DraftBox
    let chrome: ChromePalette
    let onToggle: () -> Void
    let onSetActive: () -> Void
    let onDelete: () -> Void
    let onBeginEdit: () -> Void
    let onCommitEdit: (String) -> Void
    let onCancelEdit: () -> Void

    @State private var isHovered: Bool = false

    var body: some View {
        let isActive = item.status == .active
        let isDone = item.status == .done

        HStack(alignment: .top, spacing: 8) {
            Button(action: onToggle) {
                ZStack {
                    RoundedRectangle(cornerRadius: 4.5, style: .continuous)
                        .strokeBorder(
                            isDone
                                ? Color(nsColor: chrome.info)
                                : (isActive ? Color(nsColor: chrome.info) : Color(nsColor: chrome.contentTertiary).opacity(0.6)),
                            lineWidth: 1.4
                        )
                        .background(
                            RoundedRectangle(cornerRadius: 4.5, style: .continuous)
                                .fill(isDone ? Color(nsColor: chrome.info) : Color.clear)
                        )
                        .frame(width: 15, height: 15)
                    if isDone {
                        Image(systemName: "checkmark")
                            .font(.system(size: 9, weight: .bold))
                            .foregroundStyle(.white)
                    } else if isActive {
                        Circle()
                            .fill(Color(nsColor: chrome.info))
                            .frame(width: 5.5, height: 5.5)
                    }
                }
                .padding(.top, 1.5)
            }
            .buttonStyle(.plain)
            .accessibilityLabel(isDone ? "Mark task pending" : "Mark task done")

            if isEditing {
                TodoItemInlineEditor(
                    draftBox: editDraftBox,
                    onCommit: onCommitEdit,
                    onCancel: onCancelEdit
                )
            } else {
                Text(Self.highlightedAttributedText(
                    item.text,
                    matched: matchedIndices,
                    done: isDone,
                    active: isActive,
                    chrome: chrome
                ))
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
                .onTapGesture(count: 2) {
                    onBeginEdit()
                }
            }

            if isActive {
                TodoWorkingDots(color: Color(nsColor: chrome.info))
                    .padding(.top, 5)
            }

            if isHovered && !isEditing {
                HStack(spacing: 3) {
                    if !isActive && !isDone {
                        Button(action: onSetActive) {
                            Image(systemName: "play.fill")
                                .font(.system(size: 9))
                                .foregroundStyle(Color(nsColor: chrome.info))
                                .frame(width: 18, height: 18)
                        }
                        .buttonStyle(.plain)
                        .help("Start task")
                        .accessibilityLabel("Start task")
                    }
                    Button(action: onDelete) {
                        Image(systemName: "xmark")
                            .font(.system(size: 9, weight: .medium))
                            .foregroundStyle(Color(nsColor: chrome.contentTertiary))
                            .frame(width: 18, height: 18)
                    }
                    .buttonStyle(.plain)
                    .help("Remove task")
                    .accessibilityLabel("Remove task")
                }
            }
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .background(
            RoundedRectangle(cornerRadius: 7, style: .continuous)
                .fill(
                    isActive
                        ? Color(nsColor: chrome.info).opacity(chrome.isDark ? 0.18 : 0.12)
                        : (isHovered ? Color(nsColor: chrome.controlHover) : Color.clear)
                )
        )
        .onHover { hovering in
            if isHovered != hovering {
                isHovered = hovering
            }
        }
        .contextMenu {
            if !isActive {
                Button("Mark Active", action: onSetActive)
            }
            Button(isDone ? "Mark Pending" : "Mark Done", action: onToggle)
            Button("Edit", action: onBeginEdit)
            Divider()
            Button("Delete", role: .destructive, action: onDelete)
        }
    }

    static func highlightedAttributedText(
        _ text: String,
        matched: Set<Int>,
        done: Bool,
        active: Bool,
        chrome: ChromePalette
    ) -> AttributedString {
        let baseColor: Color = done
            ? Color(nsColor: chrome.contentTertiary)
            : (active ? Color(nsColor: chrome.contentPrimary) : Color(nsColor: chrome.contentPrimary).opacity(0.92))
        let baseFont: Font = .system(size: 12.5, weight: active ? .medium : .regular)
        let strikethrough: Text.LineStyle? = done
            ? Text.LineStyle(pattern: .solid, color: Color(nsColor: chrome.contentTertiary))
            : nil

        guard !matched.isEmpty else {
            var attributed = AttributedString(text)
            attributed[AttributeScopes.SwiftUIAttributes.FontAttribute.self] = baseFont
            attributed[AttributeScopes.SwiftUIAttributes.ForegroundColorAttribute.self] = baseColor
            if let strikethrough {
                attributed[AttributeScopes.SwiftUIAttributes.StrikethroughStyleAttribute.self] = strikethrough
            }
            return attributed
        }

        let accent = Color(nsColor: chrome.info)
        let matchFont: Font = .system(size: 12.5, weight: .bold)
        let chars = Array(text)
        var result = AttributedString()
        var runStart = 0
        var runIsMatch = matched.contains(0)
        for i in 1...chars.count {
            let isMatch = i < chars.count ? matched.contains(i) : !runIsMatch
            if i == chars.count || isMatch != runIsMatch {
                var part = AttributedString(String(chars[runStart..<i]))
                part[AttributeScopes.SwiftUIAttributes.FontAttribute.self] = runIsMatch ? matchFont : baseFont
                part[AttributeScopes.SwiftUIAttributes.ForegroundColorAttribute.self] = runIsMatch ? accent : baseColor
                if let strikethrough {
                    part[AttributeScopes.SwiftUIAttributes.StrikethroughStyleAttribute.self] = strikethrough
                }
                result.append(part)
                runStart = i
                runIsMatch = isMatch
            }
        }
        return result
    }
}

@MainActor
private struct TodoItemInlineEditor: View {
    @Bindable var draftBox: TodoEditSession.DraftBox
    let onCommit: (String) -> Void
    let onCancel: () -> Void

    var body: some View {
        TextField("Task text", text: $draftBox.text)
            .textFieldStyle(.plain)
            .font(.system(size: 12.5))
            .onSubmit {
                onCommit(draftBox.text)
            }
            .onExitCommand(perform: onCancel)
    }
}

/// Things-3 style circular progress ring.
struct TodoProgressRing: View {
    let progress: Double
    let tint: Color
    let track: Color
    let size: CGFloat
    let lineWidth: CGFloat

    var body: some View {
        ZStack {
            Circle()
                .stroke(track, lineWidth: lineWidth)
            Circle()
                .trim(from: 0, to: CGFloat(min(1, max(0, progress))))
                .stroke(tint, style: StrokeStyle(lineWidth: lineWidth, lineCap: .round))
                .rotationEffect(.degrees(-90))
                .animation(.easeOut(duration: 0.22), value: progress)
        }
        .frame(width: size, height: size)
    }
}

/// Subtle animated 3-dot pulse for the active task (matching rexpad's working indicator).
struct TodoWorkingDots: View {
    let color: Color
    @State private var phase: Int = 0
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        HStack(spacing: 2.5) {
            ForEach(0..<3, id: \.self) { idx in
                Circle()
                    .fill(color.opacity(reduceMotion ? 0.75 : (phase == idx ? 1.0 : 0.3)))
                    .frame(width: 3.5, height: 3.5)
            }
        }
        .task(id: reduceMotion) {
            guard !reduceMotion else { return }
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(380))
                phase = (phase + 1) % 3
            }
        }
    }
}
