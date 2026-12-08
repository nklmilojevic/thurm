import AppKit
import Observation
import os
import SwiftUI
import XCTest
@testable import Thurm

@MainActor
final class AuditR2MacOSObservableTests: XCTestCase {
    private func observeOnce(_ read: () -> Void, mutation: () -> Void) -> Bool {
        let fired = OSAllocatedUnfairLock(initialState: false)
        withObservationTracking {
            read()
        } onChange: {
            fired.withLock { $0 = true }
        }
        mutation()
        return fired.withLock { $0 }
    }

    // MARK: - Catalogs & Theme

    func testThemeCatalogAndSettingsThemeBoxFineGrainedObservation() {
        let catalog = ThemeCatalog()
        let theme = Theme.fallback

        XCTAssertTrue(
            observeOnce({ _ = catalog.swatches }) {
                catalog.update(theme: theme)
            },
            "ThemeCatalog.update(theme:) must notify swatches observers"
        )
        XCTAssertNotNil(catalog.swatch(for: theme.name))

        XCTAssertTrue(
            observeOnce({ _ = catalog.swatches }) {
                catalog.invalidate(name: theme.name)
            },
            "ThemeCatalog.invalidate(name:) must notify swatches observers"
        )
        XCTAssertNil(catalog.swatch(for: theme.name))

        let box = SettingsThemeBox(theme: SettingsTheme.from(theme: .fallback))
        let altTheme = Theme(
            name: "audit-r2-light",
            foreground: 0x1E222A,
            background: 0xF5F6F8,
            cursor: 0x4A88E8,
            cursorText: 0xFFFFFF,
            selectionForeground: 0x1E222A,
            selectionBackground: 0x4A88E8,
            palette: Theme.fallback.palette
        )
        XCTAssertTrue(
            observeOnce({ _ = box.theme }) {
                box.theme = SettingsTheme.from(theme: altTheme)
            },
            "SettingsThemeBox.theme assignment must notify observers"
        )
    }

    func testThemeTweakerModelIsolatesDraftFromCustomNameAndErrorMessage() {
        let model = ThemeTweakerModel(
            baseTheme: .fallback,
            suggestedName: "custom-one",
            onPreview: { _ in },
            onSave: { _ in nil }
        )

        XCTAssertFalse(
            observeOnce({ _ = model.baseTheme; _ = model.draft }) {
                model.customName = "renamed-theme"
                model.errorMessage = "Temporary warning"
            },
            "Editing customName/errorMessage must not invalidate draft/baseTheme observers"
        )

        XCTAssertTrue(
            observeOnce({ _ = model.draft }) {
                model.setRGB(0x112233, for: .background)
            },
            "Editing a color slot must notify draft observers"
        )
        XCTAssertEqual(model.draft.background, 0x112233)
    }

    // MARK: - Diagnostics & Policy Settings

    func testDiagnosticsStoreIsolatesSelectedTabFromEventFilters() {
        let collector = DiagnosticsCollector()
        let store = DiagnosticsStore(collector: collector)

        XCTAssertFalse(
            observeOnce({ _ = store.selectedTab }) {
                store.eventSearchText = "Ping"
                store.directionFilter = .request
                store.errorsOnly = true
                store.refresh()
            },
            "Event filter and snapshot updates must not invalidate selectedTab observers"
        )

        XCTAssertTrue(
            observeOnce({ _ = store.selectedTab }) {
                store.selectedTab = .gpu
            }
        )
    }

    func testPolicyViewModelsIsolateUnrelatedProperties() {
        let vm = PolicySettingsViewModel(
            loadPolicyAsync: { _ in },
            savePolicyAsync: { _, _ in }
        )
        XCTAssertFalse(
            observeOnce({ _ = vm.isSaving; _ = vm.editableRuleEntries }) {
                vm.auditMaxEntriesText = "500"
                vm.saveError = "Validation error"
            },
            "Editing auditMaxEntriesText or saveError must not invalidate isSaving/editableRuleEntries observers"
        )
        XCTAssertTrue(
            observeOnce({ _ = vm.auditMaxEntriesText }) {
                vm.auditMaxEntriesText = "750"
            }
        )

        let feed = PolicyAuditFeedStore(
            isConnected: { false },
            supportsAgentPolicy: { false },
            fetchAuditRPC: { _, _, _ in },
            clearAuditRPC: { _ in }
        )
        XCTAssertFalse(
            observeOnce({ _ = feed.entries; _ = feed.isLoading }) {
                feed.searchText = "cargo"
                feed.decisionFilter = .deny
            },
            "Updating audit filter controls must not invalidate entries/isLoading observers"
        )
        XCTAssertTrue(
            observeOnce({ _ = feed.entries }) {
                feed.recordLiveEvent([
                    "id": 101,
                    "timestamp_ms": 1_700_000_000_000,
                    "pane": 7,
                    "agent": "claude",
                    "decision": "allow",
                    "escalated": false,
                ])
            }
        )
        XCTAssertEqual(feed.entries.count, 1)
    }

    // MARK: - Compare Arena, Handoff, Shortcut Recorder, SSH Probe, Overlay

    func testCompareArenaModelIsolatesFilterFromSelectionAndTracksDiffApply() {
        let model = CompareArenaModel(group: "grp-obs")

        XCTAssertFalse(
            observeOnce({ _ = model.selectedFilePath; _ = model.isMerging }) {
                model.fileFilter = "Sources/"
                model.targetBranch = "main"
                model.cleanupWinnerAfterMerge = false
            },
            "Filter and merge option edits must not invalidate selectedFilePath/isMerging observers"
        )

        let task = TaskRecord(
            id: "task-1",
            host: localHost,
            repo: "/tmp/repo",
            repoId: "r1",
            slug: "candidate-a",
            branch: "task/a",
            worktree: "/tmp/wt-a",
            base: "deadbeef",
            wip: false,
            backend: .apfsCow,
            preset: "claude",
            prompt: "Audit observable",
            pane: 1,
            compareGroup: "grp-obs",
            handoffId: nil,
            created: 1,
            status: .active,
            pendingCleanup: false
        )
        let diff = TaskDiffResult(
            task: task,
            diff: WireGitDiff(
                root: "/tmp/wt-a",
                branch: "task/a",
                files: [WireGitDiffFile(path: "Sources/App.swift", status: .modified, added: 3, removed: 1, patch: "@@ -1 +1 @@\n+x\n")]
            ),
            commits: [],
            dirty: false,
            ahead: 1
        )
        let unifiedFilesFired = OSAllocatedUnfairLock(initialState: false)
        let diffRevisionFired = OSAllocatedUnfairLock(initialState: false)
        withObservationTracking {
            _ = model.unifiedFiles
        } onChange: {
            unifiedFilesFired.withLock { $0 = true }
        }
        withObservationTracking {
            _ = model.diffRevision
        } onChange: {
            diffRevisionFired.withLock { $0 = true }
        }
        model.applyDiffForTesting(diff)
        XCTAssertTrue(unifiedFilesFired.withLock { $0 }, "applyDiffForTesting must notify unifiedFiles observers")
        XCTAssertTrue(diffRevisionFired.withLock { $0 }, "applyDiffForTesting must notify diffRevision observers")
        XCTAssertEqual(model.selectedFilePath, "Sources/App.swift")
    }

    func testHandOffSheetModelIsolatesFieldsAndEnforcesMutualExclusion() {
        let model = HandOffSheetModel(
            sourcePane: .local(10),
            repoPath: "/tmp/repo",
            availablePresets: [],
            trustLoader: { _ in .empty }
        )

        XCTAssertFalse(
            observeOnce({ _ = model.isSubmitting; _ = model.targetPreset }) {
                model.instruction = "Verify edge cases"
                model.placement = .newTab
            }
        )

        model.trustCommands = true
        XCTAssertTrue(model.trustCommands)
        XCTAssertFalse(model.skipSetup)

        XCTAssertTrue(
            observeOnce({ _ = model.trustCommands }) {
                model.skipSetup = true
            },
            "Enabling skipSetup must clear trustCommands and notify observers"
        )
        XCTAssertFalse(model.trustCommands)
        XCTAssertTrue(model.skipSetup)
    }

    func testRecorderSshProbeOverlayAndScrollSyncModels() {
        let recorder = RecorderMonitorCoordinator()
        XCTAssertTrue(
            observeOnce({ _ = recorder.session.isRecording }) {
                recorder.session.start(initialSpec: "cmd+k")
            }
        )
        XCTAssertTrue(recorder.session.isRecording)
        recorder.cancel {}
        XCTAssertFalse(recorder.session.isRecording)

        let sshModel = SshAgentStatusModel()
        XCTAssertTrue(
            observeOnce({ _ = sshModel.availability }) {
                sshModel.refresh(agentRaw: "invalid-provider", customSocket: "")
            }
        )
        sshModel.cancel()
        XCTAssertFalse(sshModel.isChecking)

        let chrome = ChromeColors(
            background: 0x101318,
            foreground: 0xE6EDF5,
            cursor: 0x4A88E8,
            palette: Theme.fallback.palette,
            isDark: true,
            p3: false
        )
        let overlayModel = PermissionDockOverlayView.Model(pane: .local(42), info: nil, chrome: chrome)
        XCTAssertFalse(
            observeOnce({ _ = overlayModel.chrome }) {
                overlayModel.maxWidth = 420
            },
            "Changing maxWidth must not invalidate chrome observers"
        )
        XCTAssertTrue(
            observeOnce({ _ = overlayModel.maxWidth }) {
                overlayModel.maxWidth = 480
            }
        )

        let scrollSync = DiffScrollSyncCoordinator()
        let scrollView = DiffScrollView(frame: NSRect(x: 0, y: 0, width: 320, height: 120))
        scrollView.documentView?.frame = NSRect(x: 0, y: 0, width: 320, height: 600)
        scrollSync.register(scrollView)
        scrollView.contentView.setBoundsOrigin(NSPoint(x: 0, y: 84))
        scrollSync.scrollViewDidScroll(scrollView)
        XCTAssertEqual(scrollSync.verticalOffset, 84, accuracy: 0.5)
        XCTAssertFalse(
            observeOnce({ _ = scrollSync.verticalOffset }) {
                scrollSync.resetVerticalOffset()
            },
            "DiffScrollSyncCoordinator.verticalOffset must not emit Observation invalidations on reset"
        )
        XCTAssertEqual(scrollSync.verticalOffset, 0, accuracy: 0.5)
    }

    // MARK: - Git Diff, Todo, Inspector, Inbox, Plugin Widgets

    func testGitDiffInspectorStateIsolatesTrackedAndIgnoredProperties() {
        let state = GitDiffInspectorState(focusedPane: .local(501))

        XCTAssertFalse(
            observeOnce({
                _ = state.scope
                _ = state.diff
                _ = state.loading
                _ = state.scrollOffset(for: "Sources/File.swift")
                _ = state.isActive
            }) {
                state.statusNotice = "Sent to agent"
                state.expandedFiles.insert("Sources/File.swift")
                state.setScrollOffset(CGPoint(x: 0, y: 120), for: "Sources/File.swift")
                state.isActive = false
            },
            "Mutating statusNotice, expandedFiles, or @ObservationIgnored state must not invalidate tracked or ignored reads"
        )

        XCTAssertTrue(
            observeOnce({ _ = state.scope }) {
                state.scope = .staged
            }
        )
    }

    func testGitDiffInspectorReconnectingSamePaneRefreshesHostedViewFromDisconnectedToReady() {
        let pane = PaneKey.local(502)
        var connected = false
        var scopes = false
        let state = GitDiffInspectorState(focusedPane: pane)
        state.isConnected = { _ in connected }
        state.supportsGitDiff = { _ in true }
        state.supportsGitDiffScopes = { _ in scopes }
        state.fetchDiff = { _, _, completion in
            let file = GitDiffFile(
                path: "Sources/Reconnected.swift",
                status: .modified,
                added: 2,
                removed: 1,
                patch: "@@ -1 +1,2 @@\n-old\n+new\n+line\n"
            )
            completion(.success(GitDiff(root: "/tmp/repo", branch: "main", files: [file])))
        }
        XCTAssertEqual(state.hostAvailability, .disconnected)

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 380, height: 520),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        let host = NSHostingView(rootView: GitDiffInspectorView(state: state))
        host.frame = NSRect(x: 0, y: 0, width: 380, height: 520)
        window.contentView = host
        host.layoutSubtreeIfNeeded()
        XCTAssertNil(state.diff)

        // Reconnect the local daemon without any manual reload call or view remount:
        // posting Core.localDaemonConnectionDidChangeNotification must refresh hostAvailability,
        // scopesSupported, and trigger the diff reload automatically.
        connected = true
        scopes = true
        let availabilityChanged = OSAllocatedUnfairLock(initialState: false)
        let scopesChanged = OSAllocatedUnfairLock(initialState: false)
        withObservationTracking {
            _ = state.hostAvailability
        } onChange: {
            availabilityChanged.withLock { $0 = true }
        }
        withObservationTracking {
            _ = state.canUseScopes
        } onChange: {
            scopesChanged.withLock { $0 = true }
        }

        NotificationCenter.default.post(name: Core.localDaemonConnectionDidChangeNotification, object: nil)
        RunLoop.main.run(until: Date().addingTimeInterval(0.05))
        host.layoutSubtreeIfNeeded()

        XCTAssertTrue(availabilityChanged.withLock { $0 }, "Connection notification must notify hostAvailability observers")
        XCTAssertTrue(scopesChanged.withLock { $0 }, "Connection notification must notify canUseScopes observers")
        XCTAssertEqual(state.hostAvailability, .ready)
        XCTAssertEqual(state.diff?.files.map(\.path), ["Sources/Reconnected.swift"])

        // Unrelated remote host chatter when local host availability has not changed must not invalidate observers.
        let spuriousChange = OSAllocatedUnfairLock(initialState: false)
        withObservationTracking {
            _ = state.hostAvailability
            _ = state.canUseScopes
        } onChange: {
            spuriousChange.withLock { $0 = true }
        }
        RemoteHosts.shared.objectWillChange.send()
        RunLoop.main.run(until: Date().addingTimeInterval(0.02))
        XCTAssertFalse(spuriousChange.withLock { $0 }, "Unchanged host availability must not invalidate observers")

        // Remote host reconnect via RemoteHosts.shared.objectWillChange must also refresh without manual reload.
        let remotePane = PaneKey("audit-r2-remote", 503)
        var remoteConnected = false
        let remoteState = GitDiffInspectorState(focusedPane: remotePane)
        remoteState.isConnected = { _ in remoteConnected }
        remoteState.supportsGitDiff = { _ in true }
        remoteState.supportsGitDiffScopes = { _ in true }
        remoteState.fetchDiff = { _, _, completion in
            let file = GitDiffFile(
                path: "Sources/RemoteReconnected.swift",
                status: .modified,
                added: 1,
                removed: 0,
                patch: "@@ -1 +1 @@\n+remote\n"
            )
            completion(.success(GitDiff(root: "/srv/repo", branch: "main", files: [file])))
        }
        let remoteHostView = NSHostingView(rootView: GitDiffInspectorView(state: remoteState))
        remoteHostView.frame = NSRect(x: 0, y: 0, width: 380, height: 520)
        window.contentView = remoteHostView
        remoteHostView.layoutSubtreeIfNeeded()
        XCTAssertEqual(remoteState.hostAvailability, .disconnected)

        remoteConnected = true
        RemoteHosts.shared.objectWillChange.send()
        RunLoop.main.run(until: Date().addingTimeInterval(0.05))
        remoteHostView.layoutSubtreeIfNeeded()
        XCTAssertEqual(remoteState.hostAvailability, .ready)
        XCTAssertEqual(remoteState.diff?.files.map(\.path), ["Sources/RemoteReconnected.swift"])
        window.contentView = nil
    }

    func testTodoInspectorStateAndTodoStoreFineGrainedObservation() {
        let pane = PaneKey.local(9601)
        let state = TodoInspectorState(focusedPane: pane)

        XCTAssertFalse(
            observeOnce({ _ = state.focusedPane }) {
                state.isSearchVisible = true
                state.searchText = "audit"
            },
            "Search edits must not invalidate focusedPane observers"
        )

        let store = TodoStore.shared
        let testHost = HostId("audit-r2-obs-host")
        defer { store.clearHost(testHost) }

        let list = TodoList(
            list: .pane(9601),
            groups: [TodoGroup(title: "Plan", progress: nil, items: [TodoItem(id: 1, text: "Check", status: .pending)])],
            nextID: 2,
            rev: 1,
            updatedAtMs: 100
        )
        XCTAssertFalse(
            observeOnce({ _ = store.themeRevision }) {
                store.applyUpdatedList(list, host: testHost)
            },
            "Updating todo lists must not invalidate themeRevision observers"
        )
        XCTAssertTrue(
            observeOnce({ _ = store.themeRevision }) {
                store.bumpTheme()
            },
            "TodoStore.bumpTheme() must notify themeRevision observers"
        )
    }

    func testTodoStoreThemeNotificationRefreshesInspectorControllerAndDetachesOnTeardown() {
        let pane = PaneKey.local(9602)
        let savedConfig = SessionManager.shared.config
        defer { SessionManager.shared.config = savedConfig }

        let controller = InspectorController(focusedPane: pane, mode: .tasks)
        let initialIsDark = controller.state.chrome.isDark

        let flippedConfig = AppConfig()
        flippedConfig.theme = Theme(
            name: initialIsDark ? "audit-r2-light" : "audit-r2-dark",
            foreground: initialIsDark ? 0x1E222A : 0xE6EDF5,
            background: initialIsDark ? 0xF5F6F8 : 0x101318,
            cursor: 0x4A88E8,
            cursorText: initialIsDark ? 0xFFFFFF : 0x0E1116,
            selectionForeground: initialIsDark ? 0x1E222A : 0xE6EDF5,
            selectionBackground: 0x4A88E8,
            palette: savedConfig.theme.palette
        )
        SessionManager.shared.config = flippedConfig

        XCTAssertTrue(
            observeOnce({ _ = controller.state.chrome }) {
                TodoStore.shared.bumpTheme()
            },
            "TodoStore.bumpTheme() must synchronously refresh InspectorController.state.chrome"
        )
        XCTAssertEqual(controller.state.chrome.isDark, !initialIsDark)

        // Mode observation is isolated from git summary updates.
        XCTAssertFalse(
            observeOnce({ _ = controller.state.mode }) {
                controller.state.focusedGitSummary = GitInfo(root: "/tmp/r", branch: "main", added: 2, removed: 1)
            }
        )

        // After teardown, TodoStore theme bumps no longer refresh chrome.
        controller.teardown()
        SessionManager.shared.config = savedConfig
        XCTAssertFalse(
            observeOnce({ _ = controller.state.chrome }) {
                TodoStore.shared.bumpTheme()
            },
            "InspectorController must detach its TodoStore theme observer on teardown"
        )
    }

    func testAgentAttentionInboxAndPluginWidgetStoreFineGrainedObservation() {
        let inbox = AgentAttentionInboxModel(
            isConnected: { _ in false },
            paneInfoProvider: { _ in nil },
            captureTail: { _, _, completion in completion(nil) }
        )
        XCTAssertFalse(
            observeOnce({ _ = inbox.selectedPane; _ = inbox.primaryItems }) {
                inbox.statusMessage = "Approved"
                inbox.validationError = "Reason required"
                inbox.denyReasonDraft = "Use safer command"
            },
            "Status, error, and draft updates must not invalidate selectedPane/primaryItems observers"
        )
        XCTAssertTrue(
            observeOnce({ _ = inbox.selectedPane }) {
                inbox.selectedPane = .local(77)
            }
        )

        let widgets = PluginWidgetStore()
        let host = HostId("audit-r2-widgets")
        let badge = PluginBadgeInfo(
            plugin: "git",
            id: "branch",
            pane: 1,
            text: "main",
            icon: nil,
            tone: .neutral,
            tooltip: nil,
            target: .header,
            order: 0,
            updatedSeq: 1
        )
        // First badge-only snapshot for a brand-new host must NOT invalidate panelsByHost observers.
        XCTAssertFalse(
            observeOnce({ _ = widgets.panelsByHost }) {
                widgets.applySnapshot(PluginWidgetsSnapshot(badges: [badge], panels: [], seq: 1), for: host, notify: false)
            },
            "Initial badge-only snapshot for a new host must not invalidate panelsByHost observers"
        )
        XCTAssertNil(widgets.panelsByHost[host])

        // First panel-only snapshot for another new host must NOT invalidate badgesByHost observers.
        let panelHost = HostId("audit-r2-widgets-panels")
        let panel = PluginPanelInfo(
            plugin: "ci",
            id: "status",
            pane: 1,
            title: "CI",
            icon: nil,
            order: 0,
            nodes: [.text(text: "ok", tone: .success, style: .body, multiline: false)],
            updatedSeq: 1
        )
        XCTAssertFalse(
            observeOnce({ _ = widgets.badgesByHost }) {
                widgets.applySnapshot(PluginWidgetsSnapshot(badges: [], panels: [panel], seq: 1), for: panelHost, notify: false)
            },
            "Initial panel-only snapshot for a new host must not invalidate badgesByHost observers"
        )
        XCTAssertNil(widgets.badgesByHost[panelHost])

        // Subsequent badge-only updates also must NOT invalidate panelsByHost observers.
        let updatedBadge = PluginBadgeInfo(
            plugin: "git",
            id: "branch",
            pane: 1,
            text: "feat",
            icon: nil,
            tone: .accent,
            tooltip: nil,
            target: .header,
            order: 0,
            updatedSeq: 2
        )
        XCTAssertFalse(
            observeOnce({ _ = widgets.panelsByHost }) {
                widgets.applySnapshot(PluginWidgetsSnapshot(badges: [updatedBadge], panels: [], seq: 2), for: host, notify: false)
            },
            "Badge-only snapshot updates must not invalidate panelsByHost observers"
        )
        XCTAssertTrue(
            observeOnce({ _ = widgets.badgesByHost }) {
                widgets.applySnapshot(PluginWidgetsSnapshot(badges: [badge], panels: [], seq: 3), for: host, notify: false)
            }
        )
        // Clearing badges to empty removes the sparse dictionary entry.
        XCTAssertTrue(
            observeOnce({ _ = widgets.badgesByHost }) {
                widgets.applySnapshot(PluginWidgetsSnapshot(badges: [], panels: [], seq: 4), for: host, notify: false)
            }
        )
        XCTAssertNil(widgets.badgesByHost[host])
    }
}
