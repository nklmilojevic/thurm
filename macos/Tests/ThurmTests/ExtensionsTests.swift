import XCTest
@testable import Thurm

@MainActor
final class ExtensionsTests: XCTestCase {
    /// Without the daemon's actions the menu has the config's commands; with them, every
    /// action but the app's own, and the daemon's bindings of the app's actions join
    /// `[keybindings]`.
    func testTheDaemonsActionsBuildTheCommandsMenu() {
        let ext = Extensions()
        let config = [UserCommand(name: "Deploy", key: "cmd+shift+d")]
        let (keys, commands) = ext.menuInput(keybindings: ["cmd+k": "new_tab"], commands: config)
        XCTAssertEqual(keys, ["cmd+k": "new_tab"])
        XCTAssertEqual(commands, config)

        ext.load(actions: [
            .init(name: "Deploy", title: "", category: "Commands", source: "config", hidden: false),
            .init(name: "git.sync", title: "Sync", category: "Git", source: "plugin:git", hidden: false),
            .init(name: "init.key.1", title: "cmd+u", category: "", source: "plugin:init", hidden: true),
            .init(name: "init.key.2", title: "", category: "", source: "plugin:init", hidden: true),
            .init(name: "split_down", title: "Split Down", category: "Shell", source: "Thurm.app", hidden: false),
        ], bindings: [
            .init(key: "cmd+shift+d", action: "Deploy"),
            .init(key: "cmd+u", action: "init.key.1"),
            .init(key: "cmd+shift+j", action: "split_down"),
        ], appActions: ["split_down"])
        let (merged, entries) = ext.menuInput(keybindings: ["cmd+k": "new_tab"], commands: config)
        XCTAssertEqual(merged, ["cmd+k": "new_tab", "cmd+shift+j": "split_down"])
        XCTAssertEqual(entries.map(\.name), ["Deploy", "git.sync", "init.key.1"])
        XCTAssertEqual(entries[0].key, "cmd+shift+d")
        XCTAssertEqual(entries[1].displayTitle, "Sync")
        XCTAssertEqual(entries[1].category, "Git")
        XCTAssertTrue(entries[2].hidden)
    }

    /// A second chord of an action, and a key with arguments, each get a hidden entry that
    /// runs the action (with those arguments); the visible entry keeps the first plain key.
    func testEveryKeyOfAnActionRunsIt() {
        let ext = Extensions()
        ext.load(actions: [
            .init(name: "git.checkout", title: "Checkout", category: "Git", source: "plugin:git", hidden: false),
        ], bindings: [
            .init(key: "cmd+shift+o", action: "git.checkout"),
            .init(key: "cmd+alt+o", action: "git.checkout"),
            .init(key: "cmd+alt+m", action: "git.checkout", args: "{\"branch\":\"main\"}"),
        ], appActions: [])
        let (_, entries) = ext.menuInput(keybindings: [:], commands: [])
        XCTAssertEqual(entries.map(\.key), ["cmd+shift+o", "cmd+alt+o", "cmd+alt+m"])
        XCTAssertEqual(entries.map(\.hidden), [false, true, true])
        XCTAssertEqual(entries.map(\.args), [nil, nil, "{\"branch\":\"main\"}"])
        XCTAssertTrue(entries.allSatisfy { $0.name == "git.checkout" })
    }

    /// A key bound with arguments to an app action (which takes none) is not bound.
    func testAppActionKeysWithArgumentsAreNotBound() {
        let ext = Extensions()
        ext.load(actions: [], bindings: [
            .init(key: "cmd+shift+j", action: "split_down", args: "{\"x\":1}"),
            .init(key: "cmd+shift+k", action: "split_down"),
        ], appActions: ["split_down"])
        let (keys, _) = ext.menuInput(keybindings: [:], commands: [])
        XCTAssertEqual(keys, ["cmd+shift+k": "split_down"])
    }

    /// The daemon's key for an app action replaces the file's for the same chord, however
    /// either spells it.
    func testTheDaemonsKeyWinsOverTheFilesSameChord() {
        let ext = Extensions()
        ext.load(actions: [], bindings: [
            .init(key: "CMD+T", action: "split_down"),
            .init(key: "shift+cmd+k", action: "split_down"),
        ], appActions: ["split_down"])
        let (keys, _) = ext.menuInput(keybindings: ["cmd+t": "new_tab", "cmd+shift+k": "clear",
                                                    "cmd+n": "new_window"], commands: [])
        XCTAssertEqual(keys, ["CMD+T": "split_down", "shift+cmd+k": "split_down",
                              "cmd+n": "new_window"])
    }

    /// The daemon's questions and the answers it takes, as `ui_contract.json` (which the
    /// protocol's own tests check too) has them: the app reads every field and answers in kind.
    func testPluginQuestionsAndAnswersMatchTheDaemon() throws {
        let url = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("crates/thurm-proto/tests/ui_contract.json")
        let contract = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: url)) as? [String: Any])
        let requests = try XCTUnwrap(contract["requests"] as? [[String: Any]]).map { UIQuestion($0)! }
        let replies = try XCTUnwrap(contract["replies"] as? [[String: Any]])

        let (toast, pick, input, confirm, pickOther, openReq) = (
            requests[0], requests[1], requests[2], requests[3], requests[4], requests[5]
        )
        XCTAssertEqual(toast.kind, "toast")
        XCTAssertEqual(toast.text, "saved")
        XCTAssertEqual(toast.pane, 4)
        XCTAssertEqual(pick.kind, "pick")
        XCTAssertEqual(pick.title, "Branch")
        XCTAssertFalse(pick.allowOther)
        XCTAssertEqual(pick.items.map(\.title), ["main", "dev"])
        XCTAssertEqual(pick.items.map(\.detail), ["origin", ""])
        XCTAssertEqual(pick.items.map(\.combinedSearchText), ["main origin", "dev"])
        XCTAssertEqual(input.placeholder, "name")
        XCTAssertEqual(input.value, "x")
        XCTAssertEqual(confirm.body, "It goes.")
        XCTAssertEqual(confirm.ok, "Delete")
        XCTAssertEqual(confirm.cancel, "Cancel")
        XCTAssertTrue(pickOther.allowOther)
        XCTAssertEqual(pickOther.items.map(\.searchText), ["~/notes.md markdown"])
        XCTAssertEqual(pickOther.items.map(\.combinedSearchText), ["notes.md 12% ~/notes.md markdown"])
        XCTAssertEqual(openReq.kind, "open")
        XCTAssertEqual(openReq.target, "https://example.com/guide")
        XCTAssertEqual(openReq.pane, 4)
        XCTAssertTrue(openReq.leaf)

        let sent: [[String: Any]] = [
            pick.reply(pick.picked(1)),
            input.reply("typed"),
            confirm.reply(true),
            input.reply(NSNull()),
            pickOther.reply(pickOther.typed("https://example.com")),
            openReq.reply(["opened": true]),
        ]
        for (mine, theirs) in zip(sent, replies) {
            // Through JSON, as the daemon gets them.
            let encoded = try XCTUnwrap(JSON.decode(JSON.encode(mine)) as? NSDictionary)
            XCTAssertEqual(encoded, theirs as NSDictionary)
        }
    }

    /// A plugin's list to pick from shows with no window open: on the screen, near its top.
    func testAPickWithNoWindowShowsOnTheScreen() {
        let size = NSSize(width: 560, height: 340)
        let screen = NSRect(x: 0, y: 25, width: 1440, height: 875)
        let origin = CommandPalette.origin(size: size, over: nil, screen: screen)
        let frame = NSRect(origin: origin, size: size)
        XCTAssertTrue(screen.contains(frame), "\(frame)")
        XCTAssertEqual(frame.midX, screen.midX)
        let window = NSRect(x: 100, y: 100, width: 800, height: 600)
        let over = NSRect(origin: CommandPalette.origin(size: size, over: window, screen: screen), size: size)
        XCTAssertEqual(over.midX, window.midX)
        XCTAssertEqual(over.maxY, window.maxY - 80)
    }

    /// The main menu's named items are offered once each, but never secure keyboard entry.
    func testSecureKeyboardEntryIsNotOffered() {
        func item(_ title: String, _ name: String) -> NSMenuItem {
            let i = NSMenuItem(title: title, action: nil, keyEquivalent: "")
            i.identifier = NSUserInterfaceItemIdentifier("thurm.action.\(name)")
            return i
        }
        let shell = NSMenu(title: "Shell")
        shell.addItem(item("Split Down", "split_down"))
        shell.addItem(item("Secure Keyboard Entry", "secure_keyboard_entry"))
        shell.addItem(item("Split Down Again", "split_down"))
        shell.addItem(NSMenuItem(title: "No Name", action: nil, keyEquivalent: ""))
        let top = NSMenuItem(title: "Shell", action: nil, keyEquivalent: "")
        top.submenu = shell
        let main = NSMenu(title: "Main")
        main.addItem(top)
        let (names, list) = Extensions.offers(in: main)
        XCTAssertEqual(names, ["split_down"])
        XCTAssertEqual(list.count, 1)
        XCTAssertEqual(list.first?["name"] as? String, "split_down")
        XCTAssertEqual(list.first?["category"] as? String, "Shell")
    }

    /// A question goes over a terminal window, never over the palette (or another panel) that
    /// happens to be key; with no terminal window, over none.
    func testAQuestionGoesOverATerminalWindowNotThePalette() {
        _ = NSApplication.shared
        let palette = NSPanel(contentRect: NSRect(x: 0, y: 0, width: 100, height: 100),
                              styleMask: [.titled], backing: .buffered, defer: true)
        let plain = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 100, height: 100),
                             styleMask: [.titled], backing: .buffered, defer: true)
        XCTAssertNil(Extensions.questionWindow(key: palette, current: nil))
        XCTAssertNil(Extensions.questionWindow(key: palette, current: palette))
        XCTAssertTrue(Extensions.questionWindow(key: palette, current: plain) === plain)
        XCTAssertNil(Extensions.questionWindow(key: nil, current: nil))
    }

    /// An action for a pane goes to its window's responder chain, not the key window's; one
    /// nothing there takes is not sent.
    func testAnActionForAPaneGoesToItsWindow() {
        _ = NSApplication.shared
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 100, height: 100),
                              styleMask: [.titled], backing: .buffered, defer: true)
        let view = PaneActionView(frame: window.contentLayoutRect)
        window.contentView = view
        window.makeFirstResponder(view)
        let item = NSMenuItem(title: "Split", action: #selector(PaneActionView.splitForTest(_:)),
                              keyEquivalent: "")
        let found = Extensions.target(for: #selector(PaneActionView.splitForTest(_:)), item: item, in: window)
        XCTAssertTrue(found?.target === view)
        XCTAssertEqual(found?.ofWindow, true)
        // An item with a target of its own: that one, which is not of the window.
        let owner = PaneActionView(frame: .zero)
        item.target = owner
        let own = Extensions.target(for: #selector(PaneActionView.splitForTest(_:)), item: item, in: window)
        XCTAssertTrue(own?.target === owner)
        XCTAssertEqual(own?.ofWindow, false)
        item.target = nil
        let other = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 100, height: 100),
                             styleMask: [.titled], backing: .buffered, defer: true)
        XCTAssertNil(Extensions.target(for: #selector(PaneActionView.splitForTest(_:)),
                                       item: item, in: other))
        XCTAssertNil(Extensions.target(for: #selector(PaneActionView.splitForTest(_:)),
                                       item: item, in: nil))
    }
    /// A plugin's forward request the daemon gave up on (`ui.cancel`) is not carried out once
    /// the app has seen the cancel: a close is done as soon as it is asked, never queued behind
    /// a cancel, and an open cancelled before it starts never opens.
    func testACancelledForwardRequestIsNotCarriedOut() {
        let ext = Extensions.shared
        let saved = (ext.remoteCall, ext.forwardReplies, ext.forwardRequestDone)
        defer {
            ext.remoteCall = saved.0
            ext.forwardReplies = saved.1
            ext.forwardRequestDone = saved.2
        }
        let calls = Locked<[String]>([])
        ext.remoteCall = { json in
            let op = (JSON.decode(json) as? [String: Any]) ?? [:]
            calls.withLock { $0.append(jsonString(op["op"]) ?? "") }
            return JSON.encode(["error": "not in a test"])
        }
        var replies: [UInt64: [[String: Any]]] = [:]
        var finished: Set<UInt64> = []
        ext.forwardReplies = { r in replies[jsonUInt64(r["id"]) ?? 0, default: []].append(r) }
        ext.forwardRequestDone = { finished.insert($0) }
        func seen() -> [String] {
            calls.withLock { $0 }
        }
        func event(_ name: String, _ payload: [String: Any]) -> [String: Any] {
            ["name": name, "payload": JSON.encode(payload)]
        }
        func waitDone(_ id: UInt64) {
            let deadline = Date().addingTimeInterval(5)
            while !finished.contains(id), Date() < deadline {
                RunLoop.main.run(until: Date().addingTimeInterval(0.02))
            }
            XCTAssertTrue(finished.contains(id), "request \(id) never finished")
        }

        // A close starts as soon as it is asked: a cancel that comes after cannot stop it, and
        // only keeps it from being answered.
        ext.handle(event("ui.request", ["kind": "forward_close", "id": 901, "forward": 7]))
        ext.handle(event("ui.cancel", ["id": 901]))
        waitDone(901)
        XCTAssertEqual(seen(), ["forward_close"])
        XCTAssertNil(replies[901], "a cancelled close was answered")
        // Not cancelled: closed, and answered.
        ext.handle(event("ui.request", ["kind": "forward_close", "id": 904, "forward": 8]))
        waitDone(904)
        XCTAssertEqual(seen(), ["forward_close", "forward_close"])
        XCTAssertEqual(replies[904]?.count, 1)

        // An open cancelled before it starts: not started, not answered.
        ext.handle(event("ui.request", ["kind": "forward_open", "id": 902, "host": "devbox", "port": 5173]))
        ext.handle(event("ui.cancel", ["id": 902]))
        waitDone(902)
        XCTAssertEqual(seen(), ["forward_close", "forward_close"], "an open the daemon gave up on was started")
        XCTAssertNil(replies[902], "a cancelled open was answered")

        // One still waited for: started, and answered (here, with the core's error).
        ext.handle(event("ui.request", ["kind": "forward_open", "id": 903, "host": "devbox", "port": 5173]))
        waitDone(903)
        XCTAssertEqual(seen(), ["forward_close", "forward_close", "forward_open"])
        XCTAssertEqual(replies[903]?.count, 1)
        XCTAssertEqual(jsonString(replies[903]?.first?["error"]), "not in a test")
    }

    /// A cancel that lands after an open passed its check, before the call does anything: the
    /// call still runs, and what it did is undone. A forward it opened is closed again, nothing
    /// is answered and no browser opens; one it only found open stays. A close cannot be
    /// overtaken: it is done on the main thread as it is asked, where cancels are taken too.
    func testACancelBetweenTheCheckAndTheCallIsUndone() {
        // A forward opened for a request still waited for shows a toast, over the app's windows.
        _ = NSApplication.shared
        let ext = Extensions.shared
        let saved = (ext.remoteCall, ext.forwardReplies, ext.forwardRequestDone, ext.browse)
        defer {
            ext.remoteCall = saved.0
            ext.forwardReplies = saved.1
            ext.forwardRequestDone = saved.2
            ext.browse = saved.3
            ext.forwardsNow([])
        }
        // Every open asks for the browser: only one that is answered opens it.
        var browsed: [String] = []
        ext.browse = { browsed.append($0.absoluteString); return true }
        let state = Locked<(calls: [String], cancelOnCall: UInt64?, openResultJSON: String)>(([], nil, "{}"))
        ext.remoteCall = { json in
            let op = (JSON.decode(json) as? [String: Any]) ?? [:]
            let name = jsonString(op["op"]) ?? ""
            let (cancel, resultJSON) = state.withLock { s -> (UInt64?, String) in
                s.calls.append(name == "forward_close" ? "close \(jsonUInt64(op["id"]) ?? 0)" : name)
                return (s.cancelOnCall, s.openResultJSON)
            }
            // The check passed; the daemon's cancel reaches the app now, before the open does
            // anything.
            if name == "forward_open", let cancel {
                DispatchQueue.main.sync {
                    MainActor.assumeIsolated {
                        ext.handle(["name": "ui.cancel", "payload": JSON.encode(["id": cancel])])
                    }
                }
            }
            switch name {
            case "forward_open", "forward_get": return resultJSON
            default: return JSON.encode(["id": 0])
            }
        }
        var replies: [UInt64: [[String: Any]]] = [:]
        var finished: Set<UInt64> = []
        ext.forwardReplies = { r in replies[jsonUInt64(r["id"]) ?? 0, default: []].append(r) }
        ext.forwardRequestDone = { finished.insert($0) }
        /// Asks for an open and waits until the app is done with it: the calls it made, and what
        /// the plugin was answered.
        func open(_ id: UInt64, result: [String: Any], cancel: Bool,
                  calls expected: Int) -> (calls: [String], replies: [[String: Any]]) {
            let resultJSON = JSON.encode(result)
            state.withLock { s in
                s.calls = []
                s.cancelOnCall = cancel ? id : nil
                s.openResultJSON = resultJSON
            }
            ext.handle(["name": "ui.request", "payload": JSON.encode(
                ["kind": "forward_open", "id": id, "host": "undo-test", "port": 5173, "browse": true])])
            let deadline = Date().addingTimeInterval(5)
            while !finished.contains(id), Date() < deadline {
                RunLoop.main.run(until: Date().addingTimeInterval(0.02))
            }
            XCTAssertTrue(finished.contains(id), "request \(id) never finished")
            // A forward it opened is closed off the main thread, after the request is done.
            func count() -> Int {
                state.withLock { $0.calls.count }
            }
            while count() < expected, Date() < deadline {
                RunLoop.main.run(until: Date().addingTimeInterval(0.02))
            }
            RunLoop.main.run(until: Date().addingTimeInterval(0.1))
            return state.withLock { ($0.calls, replies[id] ?? []) }
        }
        let opened: [String: Any] = ["id": 71, "host": "undo-test", "remote_port": 5173, "local_port": 5173,
                                     "url": "http://localhost:5173/", "new": true]
        var found = opened
        found["id"] = 72
        found["new"] = false

        // Cancelled between the check and the call: the forward it opened is closed again, and
        // the plugin, which waits no more, is not answered.
        let cancelled = open(911, result: opened, cancel: true, calls: 2)
        XCTAssertEqual(cancelled.calls, ["forward_open", "close 71"])
        XCTAssertEqual(cancelled.replies.count, 0, "a cancelled open was answered: \(cancelled.replies)")
        // One it only found open is someone else's: it stays. Not answered either.
        let foundOpen = open(912, result: found, cancel: true, calls: 1)
        XCTAssertEqual(foundOpen.calls, ["forward_open"])
        XCTAssertEqual(foundOpen.replies.count, 0, "a cancelled open was answered: \(foundOpen.replies)")
        XCTAssertEqual(browsed, [], "a cancelled open opened the browser")
        // Not cancelled: kept (and looked at again, before anything is shown for it), and answered
        // with it.
        let kept = open(913, result: opened, cancel: false, calls: 2)
        XCTAssertEqual(kept.calls, ["forward_open", "forward_get"])
        XCTAssertEqual(kept.replies.count, 1)
        XCTAssertNil(kept.replies.first?["error"])
        XCTAssertEqual(jsonUInt64((kept.replies.first?["result"] as? [String: Any])?["id"]), 71)
        XCTAssertEqual(browsed, ["http://localhost:5173/"])
    }

    /// A forward closed because the plugin that asked for it went away is closed before any
    /// open of its host starts: an open that came meanwhile, handed that same forward, would
    /// lose it to the close.
    func testAnOpenWaitsForItsHostsAbandonedCloses() {
        // The open still waited for shows a toast, over the app's windows.
        _ = NSApplication.shared
        let ext = Extensions.shared
        let saved = (ext.remoteCall, ext.forwardReplies, ext.forwardRequestDone)
        let closing = DispatchSemaphore(value: 0)
        defer {
            ext.remoteCall = saved.0
            ext.forwardReplies = saved.1
            ext.forwardRequestDone = saved.2
            ext.forwardsNow([])
        }
        let opened: [String: Any] = ["id": 91, "host": "close-test", "remote_port": 5173, "local_port": 5173,
                                     "url": "http://localhost:5173/", "new": true]
        let openedJSON = JSON.encode(opened)
        let state = Locked<(calls: [String], cancelOnCall: UInt64?)>(([], 931))
        ext.remoteCall = { json in
            let op = (JSON.decode(json) as? [String: Any]) ?? [:]
            let name = jsonString(op["op"]) ?? ""
            let cancel = state.withLock { s -> UInt64? in
                s.calls.append(name)
                let c = s.cancelOnCall
                s.cancelOnCall = nil
                return c
            }
            if name == "forward_open", let cancel {
                DispatchQueue.main.sync {
                    MainActor.assumeIsolated {
                        ext.handle(["name": "ui.cancel", "payload": JSON.encode(["id": cancel])])
                    }
                }
            }
            // The close takes a while (its listeners let go).
            if name == "forward_close" { closing.wait() }
            return name == "forward_close" ? JSON.encode(["id": 0]) : openedJSON
        }
        var finished: Set<UInt64> = []
        ext.forwardReplies = { _ in }
        ext.forwardRequestDone = { finished.insert($0) }
        func seen() -> [String] {
            state.withLock { $0.calls }
        }
        func run(until done: () -> Bool) {
            let deadline = Date().addingTimeInterval(5)
            while !done(), Date() < deadline {
                RunLoop.main.run(until: Date().addingTimeInterval(0.02))
            }
        }
        func open(_ id: UInt64) {
            ext.handle(["name": "ui.request", "payload": JSON.encode(
                ["kind": "forward_open", "id": id, "host": "close-test", "port": 5173])])
        }

        // Cancelled once it called: what it opened is being closed.
        open(931)
        run { finished.contains(931) && seen().count == 2 }
        XCTAssertEqual(seen(), ["forward_open", "forward_close"])
        // Another open of that host meanwhile: it waits for the close.
        open(932)
        RunLoop.main.run(until: Date().addingTimeInterval(0.3))
        XCTAssertEqual(seen(), ["forward_open", "forward_close"], "an open went ahead of a close")
        closing.signal()
        run { finished.contains(932) }
        XCTAssertEqual(Array(seen().prefix(3)), ["forward_open", "forward_close", "forward_open"])
    }

    /// An open a plugin asked to browse goes to the browser only while its forward is still open
    /// on the same local port, as the app found it: one that closed meanwhile may have left the
    /// port to another program. The plugin then hears it closed, and nothing is opened.
    func testABrowsedForwardIsOpenedOnlyWhileItIsOpen() {
        _ = NSApplication.shared
        let ext = Extensions.shared
        let saved = (ext.remoteCall, ext.browse, ext.forwardReplies)
        defer {
            ext.remoteCall = saved.0
            ext.browse = saved.1
            ext.forwardReplies = saved.2
            ext.forwardsNow([])
        }
        let opened: [String: Any] = ["id": 81, "host": "browse-test", "remote_port": 5173, "local_port": 5174,
                                     "url": "http://localhost:5174/app", "new": true]
        let openedJSON = JSON.encode(opened)
        let nowJSON = Locked<String>(JSON.encode(["error": "no forward 81"]))
        ext.remoteCall = { json in
            let op = (JSON.decode(json) as? [String: Any]) ?? [:]
            return nowJSON.withLock { current in
                jsonString(op["op"]) == "forward_get" ? current : openedJSON
            }
        }
        var browsed: [String] = []
        var replies: [[String: Any]] = []
        ext.browse = { browsed.append($0.absoluteString); return true }
        ext.forwardReplies = { replies.append($0) }
        func open(_ id: UInt64, while state: Any) {
            let stateJSON = JSON.encode(state)
            nowJSON.withLock { $0 = stateJSON }
            replies = []
            ext.handle(["name": "ui.request", "payload": JSON.encode(
                ["kind": "forward_open", "id": id, "host": "browse-test", "port": 5173, "browse": true])])
            let deadline = Date().addingTimeInterval(5)
            while replies.isEmpty, Date() < deadline {
                RunLoop.main.run(until: Date().addingTimeInterval(0.05))
            }
        }
        // Closed before the app could use it: not browsed, and the plugin hears why.
        open(921, while: ["error": "no forward 81"])
        XCTAssertEqual(browsed, [])
        XCTAssertTrue((jsonString(replies.first?["error"]) ?? "").contains("closed"), "\(replies)")
        // Open again under the same id, on another local port: not the one it answered.
        var moved = opened
        moved["local_port"] = 6000
        open(922, while: moved)
        XCTAssertEqual(browsed, [])
        XCTAssertNotNil(jsonString(replies.first?["error"]))
        // Still open: browsed at the link it asked for, and answered.
        open(923, while: opened)
        XCTAssertEqual(browsed, ["http://localhost:5174/app"])
        XCTAssertNil(replies.first?["error"])
        XCTAssertEqual(jsonUInt64((replies.first?["result"] as? [String: Any])?["id"]), 81)
    }

    /// A close waits for the forward's listeners to let go, up to two seconds: neither a plugin's
    /// close nor the close of a forward a given-up open left holds up the main thread for it.
    func testClosingAForwardDoesNotHoldUpTheMainThread() {
        let ext = Extensions.shared
        let saved = (ext.remoteCall, ext.forwardReplies, ext.forwardRequestDone)
        defer {
            ext.remoteCall = saved.0
            ext.forwardReplies = saved.1
            ext.forwardRequestDone = saved.2
            ext.forwardsNow([])
        }
        let closesEnded = Locked<Int>(0)
        ext.remoteCall = { json in
            let op = (JSON.decode(json) as? [String: Any]) ?? [:]
            switch jsonString(op["op"]) {
            case "forward_close":
                Thread.sleep(forTimeInterval: 0.5)
                closesEnded.withLock { $0 += 1 }
                return JSON.encode(["id": op["id"] ?? 0])
            case "forward_open":
                // Given up on while it opens.
                DispatchQueue.main.sync {
                    MainActor.assumeIsolated {
                        ext.handle(["name": "ui.cancel", "payload": JSON.encode(["id": 932])])
                    }
                }
                return JSON.encode(["id": 91, "host": "slow-close", "remote_port": 5173, "local_port": 5173,
                                    "url": "http://localhost:5173/", "new": true])
            default:
                return JSON.encode(["error": "not in a test"])
            }
        }
        var finished: Set<UInt64> = []
        ext.forwardReplies = { _ in }
        ext.forwardRequestDone = { finished.insert($0) }
        func ended() -> Int {
            closesEnded.withLock { $0 }
        }

        let start = Date()
        ext.handle(["name": "ui.request", "payload": JSON.encode(["kind": "forward_close", "id": 931, "forward": 9])])
        XCTAssertLessThan(Date().timeIntervalSince(start), 0.2, "a plugin's close held up the main thread")

        ext.handle(["name": "ui.request", "payload": JSON.encode(
            ["kind": "forward_open", "id": 932, "host": "slow-close", "port": 5173])])
        let deadline = Date().addingTimeInterval(5)
        while !finished.contains(932), Date() < deadline {
            RunLoop.main.run(until: Date().addingTimeInterval(0.01))
        }
        XCTAssertTrue(finished.contains(932))
        // The given-up open is done with while the close of its forward still runs.
        XCTAssertLessThan(ended(), 2, "the close of a given-up open's forward held up the main thread")
        while ended() < 2, Date() < deadline {
            RunLoop.main.run(until: Date().addingTimeInterval(0.02))
        }
        XCTAssertEqual(ended(), 2)
    }

    /// On connecting, the app tells the daemon its forwards only from a list it read: a failed
    /// read (the core answers an error object) is not taken for "no forwards".
    func testOnlyAForwardListReadIsReported() {
        XCTAssertNil(Extensions.forwardList(["error": "not set up"]))
        XCTAssertNil(Extensions.forwardList(nil))
        XCTAssertEqual(Extensions.forwardList([] as [Any])?.count, 0)
        XCTAssertEqual(Extensions.forwardList([["id": 1]] as [Any])?.count, 1)
    }

    func testUICancelSuppressesRepliesAndDoesNotAbortUnrelatedModal() {
        _ = NSApplication.shared
        let ext = Extensions()
        var replies: [[String: Any]] = []
        var aborted = 0
        var activeModal: NSWindow?
        var alertDone: ((NSApplication.ModalResponse) -> Void)?
        var lastAlertWindow: NSWindow?

        ext.uiReplies = { replies.append($0) }
        ext.isAppActive = { true }
        ext.modalWindow = { activeModal }
        ext.abortModal = { aborted += 1 }
        ext.presentAlert = { alert, _, done in
            lastAlertWindow = alert.window
            alertDone = done
        }

        // 1. Confirm dismissed by ui.cancel when another modal is front:
        //    must NOT call abortModal() and must emit NO ui.reply when completion fires.
        let otherModal = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 100, height: 100),
                                  styleMask: [.titled], backing: .buffered, defer: true)
        activeModal = otherModal
        ext.handle(["name": "ui.request", "payload": JSON.encode([
            "id": 101, "kind": "confirm", "title": "Delete?", "body": "Gone",
        ])])
        XCTAssertNotNil(lastAlertWindow)
        ext.handle(["name": "ui.cancel", "payload": JSON.encode(["id": 101])])
        XCTAssertEqual(aborted, 0, "must not abort an unrelated front modal")
        alertDone?(.alertSecondButtonReturn)
        XCTAssertTrue(replies.isEmpty, "ui.cancel on confirm must suppress ui.reply: \(replies)")

        // 2. Input dismissed by ui.cancel when its own alert IS front:
        //    DOES call abortModal(), and still emits NO ui.reply when completion fires.
        alertDone = nil
        ext.handle(["name": "ui.request", "payload": JSON.encode([
            "id": 102, "kind": "input", "title": "Name?",
        ])])
        activeModal = lastAlertWindow
        ext.handle(["name": "ui.cancel", "payload": JSON.encode(["id": 102])])
        XCTAssertEqual(aborted, 1)
        alertDone?(.abort)
        XCTAssertTrue(replies.isEmpty, "ui.cancel on input must suppress ui.reply: \(replies)")

        // 3. Pick dismissed by ui.cancel: emits NO ui.reply even if CommandPalette later shows something else.
        ext.handle(["name": "ui.request", "payload": JSON.encode([
            "id": 103, "kind": "pick", "title": "Pick",
            "items": [["title": "A", "detail": "", "id": 1]],
        ])])
        ext.handle(["name": "ui.cancel", "payload": JSON.encode(["id": 103])])
        CommandPalette.shared.show(items: [], over: nil)
        CommandPalette.shared.close()
        XCTAssertTrue(replies.isEmpty, "ui.cancel on pick must suppress ui.reply: \(replies)")

        // 4. Normal confirm answer still sends ui.reply.
        alertDone = nil
        ext.handle(["name": "ui.request", "payload": JSON.encode([
            "id": 104, "kind": "confirm", "title": "Continue?",
        ])])
        alertDone?(.alertFirstButtonReturn)
        XCTAssertEqual(replies.count, 1)
        XCTAssertEqual(jsonUInt64(replies[0]["id"]), 104)
        XCTAssertEqual(jsonBool(replies[0]["result"]), true)
    }

    /// Action keywords and descriptions flow into CommandPalette searchText and rank behind title matches.
    func testActionKeywordsAndDescriptionAreIndexedInCommandPalette() {
        let ext = Extensions()
        ext.load(actions: [
            .init(name: "leaf.open", title: "Open Document", description: "Read files", category: "Leaf",
                  source: "plugin:leaf", hidden: false, keywords: ["pdf", "epub", "markdown"]),
            .init(name: "leaf.board", title: "Open Whiteboard", description: "Sketch diagrams", category: "Leaf",
                  source: "plugin:leaf", hidden: false, keywords: ["excalidraw", "canvas"]),
        ], bindings: [], appActions: [])
        let (_, entries) = ext.menuInput(keybindings: [:], commands: [])
        XCTAssertEqual(entries.count, 2)
        XCTAssertEqual(entries[0].keywords, ["pdf", "epub", "markdown"])
        XCTAssertEqual(entries[0].description, "Read files")

        let shell = NSMenu(title: "Shell")
        let commandsHolder = NSMenuItem(title: "Commands", action: nil, keyEquivalent: "")
        commandsHolder.submenu = MainMenu.commandsMenu
        shell.addItem(commandsHolder)
        let shellHolder = NSMenuItem(title: "Shell", action: nil, keyEquivalent: "")
        shellHolder.submenu = shell
        let main = NSMenu(title: "Main")
        main.addItem(NSMenuItem(title: "App", action: nil, keyEquivalent: ""))
        main.addItem(shellHolder)

        MainMenu.applyKeys([:], commands: entries, in: main)
        let target = CommandActionTarget()
        for sub in MainMenu.commandsMenu.items.compactMap(\.submenu) {
            for item in sub.items { item.target = target }
        }
        let items = CommandPalette.menuCommands(main)
        let pdfHits = CommandPalette.filterItems(items, query: "epub")
        XCTAssertEqual(pdfHits.map(\.title), ["Commands: Leaf: Open Document"])
        let boardHits = CommandPalette.filterItems(items, query: "excalidraw")
        XCTAssertEqual(boardHits.map(\.title), ["Commands: Leaf: Open Whiteboard"])
        MainMenu.commandsMenu.removeAllItems()
    }

    /// `CommandPalette.filterItems` with `onSubmitText` accepts arbitrary typed values even with no matching items.
    func testPickAllowOtherAppendsAndSubmitsTypedText() {
        var chosen: [String] = []
        let items = [
            CommandPalette.Item(title: "README.md", detail: "10%", searchText: "README.md 10% docs") {
                chosen.append("picked:README.md")
            },
        ]
        let submit: (String) -> Void = { chosen.append("typed:\($0)") }

        // Empty query adds no fallback row.
        let initial = CommandPalette.filterItems(items, query: "   ", onSubmitText: submit)
        XCTAssertEqual(initial.map(\.title), ["README.md"])

        // Unmatched URL shows the fallback row first and invokes onSubmitText.
        let urlHits = CommandPalette.filterItems(items, query: "https://example.com", onSubmitText: submit)
        XCTAssertEqual(urlHits.map(\.title), ["https://example.com"])
        urlHits[0].action()
        XCTAssertEqual(chosen, ["typed:https://example.com"])

        // Empty item list with allow_other still lets a path be submitted.
        let emptyListHits = CommandPalette.filterItems([], query: "~/notes.md", onSubmitText: submit)
        XCTAssertEqual(emptyListHits.map(\.title), ["~/notes.md"])
        emptyListHits[0].action()
        XCTAssertEqual(chosen, ["typed:https://example.com", "typed:~/notes.md"])

        // Partial match puts matching item ahead of the typed fallback.
        let partial = CommandPalette.filterItems(items, query: "READ", onSubmitText: submit)
        XCTAssertEqual(partial.map(\.title), ["README.md", "READ"])

        // Exact title match does not duplicate the row.
        let exact = CommandPalette.filterItems(items, query: "README.md", onSubmitText: submit)
        XCTAssertEqual(exact.map(\.title), ["README.md"])
    }

    /// Focusing a remote host surfaces that host's plugin actions and bindings first, suppresses
    /// local actions from the same named plugin (so dynamic local actions like `leaf.ask` do not
    /// leak onto a remote host), keeps unrelated local fallback actions (yielding colliding chords
    /// to the remote host), and strips remote `Thurm.app` menu actions.
    func testRemoteHostActionsLeadAndShadowSamePluginWhileKeepingLocalFallbacks() {
        let ext = Extensions()
        ext.load(host: localHost, actions: [
            .init(name: "leaf.open", title: "Open Document", category: "Leaf", source: "plugin:leaf", hidden: false),
            .init(name: "leaf.ask", title: "Ask Agent", category: "Leaf", source: "plugin:leaf", hidden: false),
            .init(name: "notes.new", title: "New Note", category: "Notes", source: "plugin:notes", hidden: false),
            .init(name: "Deploy", title: "Deploy Local", category: "Commands", source: "config", hidden: false),
            .init(name: "split_down", title: "Split Down", category: "Shell", source: "Thurm.app", hidden: false),
        ], bindings: [
            .init(key: "cmd+shift+o", action: "leaf.open"),
            .init(key: "cmd+shift+a", action: "leaf.ask"),
            .init(key: "cmd+shift+n", action: "notes.new"),
            .init(key: "cmd+shift+d", action: "Deploy"),
            .init(key: "cmd+shift+j", action: "split_down"),
        ], appActions: ["split_down"])

        ext.load(host: "devbox", actions: [
            .init(name: "leaf.open", title: "Open Document", category: "Leaf", source: "plugin:leaf", hidden: false,
                  keywords: ["pdf"]),
            .init(name: "leaf.diff", title: "Review Diff", category: "Leaf", source: "plugin:leaf", hidden: false),
            .init(name: "remote_gui_action", title: "Remote Quit", category: "Thurm", source: "Thurm.app", hidden: false),
        ], bindings: [
            .init(key: "cmd+shift+o", action: "leaf.open"),
            .init(key: "cmd+shift+d", action: "leaf.diff"),
            .init(key: "cmd+q", action: "remote_gui_action"),
        ])

        ext.setActiveHost("devbox")
        let (keys, entries) = ext.menuInput(keybindings: ["cmd+k": "new_tab"], commands: [])

        // Local [keybindings] and local app action bindings stay active; remote Thurm.app actions are ignored.
        XCTAssertEqual(keys, ["cmd+k": "new_tab", "cmd+shift+j": "split_down"])
        XCTAssertFalse(entries.contains { $0.name == "remote_gui_action" })

        // Remote leaf actions target devbox with their bindings.
        let remoteOpen = entries.first { $0.name == "leaf.open" }
        XCTAssertEqual(remoteOpen?.host, "devbox")
        XCTAssertEqual(remoteOpen?.key, "cmd+shift+o")
        let remoteDiff = entries.first { $0.name == "leaf.diff" }
        XCTAssertEqual(remoteDiff?.host, "devbox")
        XCTAssertEqual(remoteDiff?.key, "cmd+shift+d")

        // Local plugin:leaf dynamic action (leaf.ask) is suppressed while devbox owns plugin:leaf.
        XCTAssertFalse(entries.contains { $0.name == "leaf.ask" })

        // Unrelated local plugin stays available as a local fallback.
        let localNote = entries.first { $0.name == "notes.new" }
        XCTAssertEqual(localNote?.host, localHost)
        XCTAssertEqual(localNote?.key, "cmd+shift+n")

        // Local Deploy stays available, but loses its colliding cmd+shift+d chord to devbox's leaf.diff.
        let localDeploy = entries.first { $0.name == "Deploy" }
        XCTAssertEqual(localDeploy?.host, localHost)
        XCTAssertEqual(localDeploy?.key, "")

        // MainMenu + CommandPalette annotate remote entries with host metadata and detail.
        let shell = NSMenu(title: "Shell")
        let commandsHolder = NSMenuItem(title: "Commands", action: nil, keyEquivalent: "")
        commandsHolder.submenu = MainMenu.commandsMenu
        shell.addItem(commandsHolder)
        let shellHolder = NSMenuItem(title: "Shell", action: nil, keyEquivalent: "")
        shellHolder.submenu = shell
        let main = NSMenu(title: "Main")
        main.addItem(NSMenuItem(title: "App", action: nil, keyEquivalent: ""))
        main.addItem(shellHolder)

        MainMenu.applyKeys([:], commands: entries, in: main)
        let target = CommandActionTarget()
        func attachTarget(_ menu: NSMenu) {
            for item in menu.items {
                if let sub = item.submenu { attachTarget(sub) } else { item.target = target }
            }
        }
        attachTarget(MainMenu.commandsMenu)
        let paletteItems = CommandPalette.menuCommands(main)
        let leafPalette = paletteItems.first { $0.title == "Commands: Leaf: Open Document" }
        XCTAssertEqual(leafPalette?.detail, "Shell · devbox")
        let notePalette = paletteItems.first { $0.title == "Commands: Notes: New Note" }
        XCTAssertEqual(notePalette?.detail, "Shell")
        MainMenu.commandsMenu.removeAllItems()

        // Disconnecting devbox removes its actions and falls back to local.
        ext.disconnected(host: "devbox")
        XCTAssertFalse(ext.isAvailable(for: "devbox"))
        let (_, fallbackEntries) = ext.menuInput(keybindings: [:], commands: [])
        XCTAssertTrue(fallbackEntries.contains { $0.name == "leaf.ask" })
        XCTAssertTrue(fallbackEntries.allSatisfy { $0.host == nil })
    }

    /// UI prompts from a remote host reply back to that host, ignore `ui.cancel` from a different
    /// host with the same request id, and dismiss cleanly when that remote host disconnects.
    func testRemoteUiRequestRoutesReplyAndCancelPerHost() {
        let ext = Extensions()
        ext.isAppActive = { true }
        var replies: [(HostId, [String: Any])] = []
        ext.uiHostReplies = { host, payload in replies.append((host, payload)) }
        var answer: ((NSApplication.ModalResponse) -> Void)?
        var aborted = 0
        var activeAlertWindow: NSWindow?
        ext.presentAlert = { alert, _, done in
            activeAlertWindow = alert.window
            answer = done
        }
        ext.modalWindow = { activeAlertWindow }
        ext.abortModal = { aborted += 1 }

        let reqJSON = JSON.encode(["kind": "confirm", "id": 7, "title": "Run on devbox?"])
        ext.handle(["name": "ui.request", "payload": reqJSON], host: "devbox")
        XCTAssertNotNil(answer)

        // A ui.cancel for id 7 from localHost must not cancel devbox's prompt.
        ext.handle(["name": "ui.cancel", "payload": JSON.encode(["id": 7])], host: localHost)
        XCTAssertEqual(aborted, 0)

        // Answering sends ui.reply to devbox.
        answer?(.alertFirstButtonReturn)
        XCTAssertEqual(replies.count, 1)
        XCTAssertEqual(replies[0].0, "devbox")
        XCTAssertEqual(jsonUInt64(replies[0].1["id"]), 7)
        XCTAssertEqual(jsonBool(replies[0].1["result"]), true)

        // A second prompt from devbox is dismissed when devbox disconnects, with no stale reply.
        answer = nil
        let req2JSON = JSON.encode(["kind": "confirm", "id": 8, "title": "Still there?"])
        ext.handle(["name": "ui.request", "payload": req2JSON], host: "devbox")
        XCTAssertNotNil(answer)
        ext.disconnected(host: "devbox")
        XCTAssertEqual(aborted, 1)
        answer?(.alertFirstButtonReturn)
        XCTAssertEqual(replies.count, 1)
    }

    func testLeafViewerRoutesFilesAndLinksWhenLeafIsActive() throws {
        let active: (String) -> Bool = { ["leaf.open", "leaf.board", "leaf.diff", "leaf.pr", "leaf.browser"].contains($0) }
        let inactive: (String) -> Bool = { _ in false }

        // Files route by extension: .excalidraw -> leaf.board, .diff/.patch -> leaf.diff, others -> leaf.open.
        let md = try XCTUnwrap(LeafViewer.fileAction(path: "/tmp/README.md", hasAction: active))
        XCTAssertEqual(md.name, "leaf.open")
        XCTAssertEqual((JSON.decode(md.argsJSON) as? [String: String])?["target"], "/tmp/README.md")

        let pdf = try XCTUnwrap(LeafViewer.fileAction(path: "/tmp/spec.PDF", hasAction: active))
        XCTAssertEqual(pdf.name, "leaf.open")

        let board = try XCTUnwrap(LeafViewer.fileAction(path: "/tmp/arch.excalidraw", hasAction: active))
        XCTAssertEqual(board.name, "leaf.board")

        let patch = try XCTUnwrap(LeafViewer.fileAction(path: "/tmp/fix.patch", hasAction: active))
        XCTAssertEqual(patch.name, "leaf.diff")
        XCTAssertNil(LeafViewer.fileAction(path: "/tmp/some-dir/", hasAction: active))

        // Remote file preview requests strip diagnostic :line:col suffixes.
        let remoteReq = FilePreviewRequest(reference: .path("docs/plan.md:42:3"), cwd: "/srv/app", isRemote: true)
        let remoteAct = try XCTUnwrap(LeafViewer.fileAction(for: remoteReq, hasAction: active))
        XCTAssertEqual(remoteAct.name, "leaf.open")
        XCTAssertEqual((JSON.decode(remoteAct.argsJSON) as? [String: String])?["target"], "docs/plan.md")

        // GitHub PR and issue URLs route to leaf.pr; websites prefer leaf.browser (website view)
        // and fall back to leaf.open (reader view) when leaf.browser is unavailable.
        let prURL = try XCTUnwrap(URL(string: "https://github.com/org/repo/pull/123/files"))
        let prAct = try XCTUnwrap(LeafViewer.webLinkAction(url: prURL, hasAction: active))
        XCTAssertEqual(prAct.name, "leaf.pr")

        let issueURL = try XCTUnwrap(URL(string: "https://github.com/org/repo/issues/45"))
        XCTAssertEqual(LeafViewer.webLinkAction(url: issueURL, hasAction: active)?.name, "leaf.pr")

        let repoURL = try XCTUnwrap(URL(string: "https://github.com/org/repo"))
        let webAct = try XCTUnwrap(LeafViewer.webLinkAction(url: repoURL, hasAction: active))
        XCTAssertEqual(webAct.name, "leaf.browser")
        XCTAssertEqual((JSON.decode(webAct.argsJSON) as? [String: String])?["url"], "https://github.com/org/repo")

        let readerOnly: (String) -> Bool = { $0 == "leaf.open" }
        let fallbackAct = try XCTUnwrap(LeafViewer.webLinkAction(url: repoURL, hasAction: readerOnly))
        XCTAssertEqual(fallbackAct.name, "leaf.open")
        XCTAssertEqual((JSON.decode(fallbackAct.argsJSON) as? [String: String])?["target"], "https://github.com/org/repo")

        let browserAct = try XCTUnwrap(LeafViewer.browserAction(url: repoURL, hasAction: active))
        XCTAssertEqual(browserAct.name, "leaf.browser")
        XCTAssertEqual((JSON.decode(browserAct.argsJSON) as? [String: String])?["url"], "https://github.com/org/repo")

        let readerAct = try XCTUnwrap(LeafViewer.readerAction(url: repoURL, hasAction: active))
        XCTAssertEqual(readerAct.name, "leaf.open")
        XCTAssertEqual((JSON.decode(readerAct.argsJSON) as? [String: String])?["target"], "https://github.com/org/repo")

        // Non-HTTP(S) schemes never route to Leaf web viewer; inactive hosts return nil.
        let mailto = try XCTUnwrap(URL(string: "mailto:user@example.com"))
        XCTAssertNil(LeafViewer.webLinkAction(url: mailto, hasAction: active))
        XCTAssertNil(LeafViewer.browserAction(url: mailto, hasAction: active))
        XCTAssertNil(LeafViewer.readerAction(url: mailto, hasAction: active))
        XCTAssertNil(LeafViewer.fileAction(path: "/tmp/README.md", hasAction: inactive))
        XCTAssertNil(LeafViewer.webLinkAction(url: repoURL, hasAction: inactive))
    }

    func testUiOpenRoutesWebForwardRevealAskCopyPathLeafAndErrors() throws {
        let ext = Extensions.shared
        let saved = (
            ext.remoteCall,
            ext.browse,
            ext.revealFile,
            ext.openForwardedURL,
            ext.openCallbackForwardedURL,
            ext.runLeafLinkAction,
            ext.hasHostAction,
            ext.canTransferHost,
            ext.copyRemotePath,
            ext.uiHostReplies,
            ext.isAppActive,
            ext.presentAlert,
            ext.resolveURLHandlerName,
            SessionManager.shared.config.customURLSchemes,
            SessionManager.shared.config.trustedURLSchemes
        )
        defer {
            ext.remoteCall = saved.0
            ext.browse = saved.1
            ext.revealFile = saved.2
            ext.openForwardedURL = saved.3
            ext.openCallbackForwardedURL = saved.4
            ext.runLeafLinkAction = saved.5
            ext.hasHostAction = saved.6
            ext.canTransferHost = saved.7
            ext.copyRemotePath = saved.8
            ext.uiHostReplies = saved.9
            ext.isAppActive = saved.10
            ext.presentAlert = saved.11
            ext.resolveURLHandlerName = saved.12
            SessionManager.shared.config.customURLSchemes = saved.13
            SessionManager.shared.config.trustedURLSchemes = saved.14
            ext.disconnected(host: "devbox")
            ext.disconnected(host: localHost)
        }

        var browsed: [URL] = []
        var revealed: [URL] = []
        var forwarded: [(HostId, String)] = []
        var callbackForwarded: [(HostId, Int, CallbackLoopback, String)] = []
        var callbackResult: (Bool, String?) = (true, nil)
        var leafActions: [(LeafViewer.Action, PaneKey)] = []
        var copiedPaths: [String] = []
        var replies: [(HostId, [String: Any])] = []
        var alertDecision: NSApplication.ModalResponse = .alertFirstButtonReturn
        var lastAlertTitle: String?

        ext.browse = { browsed.append($0); return true }
        ext.revealFile = { revealed.append($0) }
        ext.openForwardedURL = { host, url, _ in forwarded.append((host, url)) }
        ext.openCallbackForwardedURL = { host, port, at, url, _, _, done in
            callbackForwarded.append((host, port, at, url.absoluteString))
            done(callbackResult.0, callbackResult.1)
        }
        ext.runLeafLinkAction = { action, pane in leafActions.append((action, pane)) }
        ext.hasHostAction = { name, _ in
            ["leaf.open", "leaf.browser", "leaf.pr", "leaf.diff", "leaf.board"].contains(name)
        }
        ext.canTransferHost = { _ in false }
        ext.copyRemotePath = { copiedPaths.append($0) }
        ext.uiHostReplies = { host, payload in replies.append((host, payload)) }
        ext.isAppActive = { true }
        ext.presentAlert = { alert, _, done in
            lastAlertTitle = alert.messageText
            done(alertDecision)
        }
        ext.resolveURLHandlerName = { _ in "Visual Studio Code" }
        SessionManager.shared.config.customURLSchemes = .ask
        SessionManager.shared.config.trustedURLSchemes = []

        let nextPolicy = Locked<String>(JSON.encode(["action": "open"]))
        ext.remoteCall = { _ in nextPolicy.withLock { $0 } }

        func setPolicy(_ policy: [String: Any]) {
            let encoded = JSON.encode(policy)
            nextPolicy.withLock { $0 = encoded }
        }

        func sendOpen(id: UInt64, host: HostId, target: String, pane: UInt64? = 7, leaf: Bool = false) {
            var payload: [String: Any] = ["kind": "open", "id": id, "target": target]
            if let pane { payload["pane"] = pane }
            if leaf { payload["leaf"] = true }
            ext.handle(["name": "ui.request", "payload": JSON.encode(payload)], host: host)
        }

        // 1. Remote HTTP(S) URL opens in local browser even when app is in background.
        ext.isAppActive = { false }
        setPolicy(["action": "open"])
        sendOpen(id: 1, host: "devbox", target: "https://example.com/docs", pane: 447)
        XCTAssertEqual(browsed.map(\.absoluteString), ["https://example.com/docs"])
        XCTAssertEqual(replies.last?.0, "devbox")
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, true)
        XCTAssertNil(replies.last?.1["error"])
        ext.isAppActive = { true }

        // 2. HTTP(S) with leaf: true routes GitHub PR to leaf.pr instead of browser.
        browsed.removeAll()
        setPolicy(["action": "open"])
        sendOpen(id: 2, host: "devbox", target: "https://github.com/org/repo/pull/9", pane: 447, leaf: true)
        XCTAssertTrue(browsed.isEmpty)
        XCTAssertEqual(leafActions.last?.0.name, "leaf.pr")
        XCTAssertEqual(leafActions.last?.1, PaneKey("devbox", 447))
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, true)

        // 3. Remote localhost link routes to openForwardedURL with the remote host.
        setPolicy(["action": "forward", "port": 5173])
        sendOpen(id: 3, host: "devbox", target: "http://localhost:5173/app", pane: 447)
        XCTAssertEqual(forwarded.count, 1)
        XCTAssertEqual(forwarded.first?.0, "devbox")
        XCTAssertEqual(forwarded.first?.1, "http://localhost:5173/app")
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, true)

        // 4. Local file reveals in Finder.
        setPolicy(["action": "reveal", "path": "/tmp/example.txt"])
        sendOpen(id: 4, host: localHost, target: "file:///tmp/example.txt", pane: 3)
        XCTAssertEqual(revealed.map(\.path), ["/tmp/example.txt"])
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, true)

        // 5. Custom scheme (.ask): Cancel is safe default (first button); second button opens.
        browsed.removeAll()
        setPolicy(["action": "ask"])
        alertDecision = .alertSecondButtonReturn
        sendOpen(id: 5, host: "devbox", target: "vscode://file/tmp/a.rs", pane: 447)
        XCTAssertEqual(lastAlertTitle, "Open \"vscode://\" link from devbox?")
        XCTAssertEqual(browsed.map(\.absoluteString), ["vscode://file/tmp/a.rs"])
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, true)

        browsed.removeAll()
        alertDecision = .alertFirstButtonReturn
        sendOpen(id: 6, host: "devbox", target: "vscode://file/tmp/b.rs", pane: 447)
        XCTAssertTrue(browsed.isEmpty)
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, false)

        // 6. Remote file (.copyPath): leaf=true opens directly in Leaf; leaf=false prompts.
        leafActions.removeAll()
        setPolicy(["action": "copy_path", "path": "/srv/app/README.md"])
        sendOpen(id: 7, host: "devbox", target: "file:///srv/app/README.md", pane: 447, leaf: true)
        XCTAssertEqual(leafActions.last?.0.name, "leaf.open")
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, true)

        alertDecision = .alertFirstButtonReturn
        sendOpen(id: 8, host: "devbox", target: "file:///srv/app/README.md", pane: 447, leaf: false)
        XCTAssertEqual(lastAlertTitle, "This is a file on devbox")
        XCTAssertEqual(copiedPaths, ["/srv/app/README.md"])
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, true)

        // 7. Policy ignore & fail-closed scheme guard return error and never call browse.
        browsed.removeAll()
        setPolicy(["action": "ignore"])
        sendOpen(id: 9, host: "devbox", target: "not-a-valid-scheme", pane: 447)
        XCTAssertTrue(browsed.isEmpty)
        XCTAssertNotNil(replies.last?.1["error"])

        // Remote mailto even if policy returned .open must fail closed.
        setPolicy(["action": "open"])
        sendOpen(id: 10, host: "devbox", target: "mailto:user@example.com", pane: 447)
        XCTAssertTrue(browsed.isEmpty)
        XCTAssertNotNil(replies.last?.1["error"])

        // 8. Background .ask superseded by another prompt replies opened=false (never NSNull).
        ext.isAppActive = { false }
        setPolicy(["action": "ask"])
        replies.removeAll()
        sendOpen(id: 11, host: "devbox", target: "vscode://file/tmp/c.rs", pane: 447)
        XCTAssertTrue(replies.isEmpty)
        sendOpen(id: 12, host: "devbox", target: "vscode://file/tmp/d.rs", pane: 447)
        XCTAssertEqual(replies.count, 1)
        XCTAssertEqual(replies.first?.1["id"] as? UInt64, 11)
        XCTAssertEqual((replies.first?.1["result"] as? [String: Any])?["opened"] as? Bool, false)

        // 9. Remote OAuth callback URL routes to openCallbackForwardedURL (even in background)
        // with the unmutated external URL and loopback family, propagating success and errors.
        ext.isAppActive = { false }
        browsed.removeAll()
        callbackForwarded.removeAll()
        let oauthURL = "https://claude.ai/oauth/authorize?redirect_uri=http%3A%2F%2Flocalhost%3A54321%2Fcallback"
        setPolicy(["action": "forward_callback", "port": 54321])
        callbackResult = (true, nil)
        sendOpen(id: 13, host: "devbox", target: oauthURL, pane: 447)
        XCTAssertEqual(callbackForwarded.count, 1)
        XCTAssertEqual(callbackForwarded.first?.0, "devbox")
        XCTAssertEqual(callbackForwarded.first?.1, 54321)
        XCTAssertEqual(callbackForwarded.first?.2, .any)
        XCTAssertEqual(callbackForwarded.first?.3, oauthURL)
        XCTAssertTrue(browsed.isEmpty)
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, true)
        XCTAssertNil(replies.last?.1["error"])

        // Port busy error propagates to ui.open reply and does not open browser.
        callbackResult = (false, "localhost:54321 is already in use")
        sendOpen(id: 14, host: "devbox", target: oauthURL, pane: 447)
        XCTAssertEqual(replies.last?.1["error"] as? String, "localhost:54321 is already in use")

        // Non-web URL with forward_callback policy fails closed and never forwards.
        callbackForwarded.removeAll()
        sendOpen(id: 15, host: "devbox", target: "vscode://auth?redirect_uri=http://localhost:54321", pane: 447)
        XCTAssertTrue(callbackForwarded.isEmpty)
        XCTAssertNotNil(replies.last?.1["error"])
        XCTAssertEqual(replies.last?.1["id"] as? UInt64, 15)

        // IPv6 callback loopback family (`at: "V6"`) is threaded to openCallbackForwardedURL.
        callbackForwarded.removeAll()
        callbackResult = (true, nil)
        let oauthV6URL = "https://claude.ai/oauth/authorize?redirect_uri=http%3A%2F%2F%5B%3A%3A1%5D%3A54321%2Fcallback"
        setPolicy(["action": "forward_callback", "port": 54321, "at": "V6"])
        sendOpen(id: 16, host: "devbox", target: oauthV6URL, pane: 447)
        XCTAssertEqual(callbackForwarded.count, 1)
        XCTAssertEqual(callbackForwarded.first?.2, .v6)
        XCTAssertEqual(callbackForwarded.first?.3, oauthV6URL)
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, true)

        // Explicit Leaf open (`leaf: true`) with Leaf available dispatches to Leaf instead of external browser.
        callbackForwarded.removeAll()
        leafActions.removeAll()
        sendOpen(id: 17, host: "devbox", target: oauthURL, pane: 447, leaf: true)
        XCTAssertTrue(callbackForwarded.isEmpty)
        XCTAssertEqual(leafActions.last?.0.name, "leaf.browser")
        XCTAssertEqual(replies.last?.1["id"] as? UInt64, 17)
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, true)

        // When Leaf is unavailable, `leaf: true` falls back to openCallbackForwardedURL.
        let savedHasHostAction = ext.hasHostAction
        ext.hasHostAction = { _, _ in false }
        callbackForwarded.removeAll()
        leafActions.removeAll()
        sendOpen(id: 18, host: "devbox", target: oauthURL, pane: 447, leaf: true)
        ext.hasHostAction = savedHasHostAction
        XCTAssertEqual(callbackForwarded.count, 1)
        XCTAssertTrue(leafActions.isEmpty)
        XCTAssertEqual(replies.last?.1["id"] as? UInt64, 18)
        XCTAssertEqual((replies.last?.1["result"] as? [String: Any])?["opened"] as? Bool, true)

        ext.isAppActive = { true }
    }

    /// `ui_contract.json` browser requests (`browser_open`, `browser_wait`) and replies match the
    /// daemon contract, dispatch directly via `Extensions.handle` even when backgrounded, and honor
    /// `ui.cancel` without emitting stale replies.
    func testBrowserUiContractMatchesDaemon() throws {
        let url = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("crates/thurm-proto/tests/ui_contract.json")
        let contract = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: url)) as? [String: Any])
        let requests = try XCTUnwrap(contract["requests"] as? [[String: Any]])
        let replies = try XCTUnwrap(contract["replies"] as? [[String: Any]])
        XCTAssertGreaterThanOrEqual(requests.count, 8)
        XCTAssertGreaterThanOrEqual(replies.count, 8)

        let openContract = requests[6]
        let waitContract = requests[7]
        let openReplyContract = replies[6]
        let waitReplyContract = replies[7]

        XCTAssertEqual(jsonString(openContract["kind"]), "browser_open")
        XCTAssertEqual(jsonUInt64(openContract["id"]), 7)
        XCTAssertEqual(jsonString(waitContract["kind"]), "browser_wait")
        XCTAssertEqual(jsonUInt64(waitContract["id"]), 8)

        let mgr = BrowserManager.shared
        let savedHooks = (mgr.onOpenSurface, mgr.onCloseSurface, mgr.onFocusSurface, mgr.resolvePaneHost)
        let ext = Extensions.shared
        let savedExt = (ext.uiHostReplies, ext.isAppActive)
        defer {
            mgr.onOpenSurface = savedHooks.0
            mgr.onCloseSurface = savedHooks.1
            mgr.onFocusSurface = savedHooks.2
            mgr.resolvePaneHost = savedHooks.3
            mgr.resetAllForTesting()
            ext.uiHostReplies = savedExt.0
            ext.isAppActive = savedExt.1
        }
        mgr.resetAllForTesting()
        mgr.onOpenSurface = { _, _ in true }
        mgr.resolvePaneHost = { _ in localHost }

        var sentReplies: [(HostId, [String: Any])] = []
        ext.uiHostReplies = { host, payload in sentReplies.append((host, payload)) }
        // Browser requests bypass modal background queuing (`isAppActive == false`).
        ext.isAppActive = { false }

        ext.handle(["name": "ui.request", "payload": JSON.encode(openContract)], host: localHost)
        XCTAssertEqual(sentReplies.count, 1)
        XCTAssertEqual(sentReplies[0].0, localHost)
        XCTAssertEqual(jsonUInt64(sentReplies[0].1["id"]), jsonUInt64(openReplyContract["id"]))
        XCTAssertNil(sentReplies[0].1["error"])

        let openResult = try XCTUnwrap(sentReplies[0].1["result"] as? [String: Any])
        let expectedOpenResult = try XCTUnwrap(openReplyContract["result"] as? [String: Any])
        XCTAssertEqual(jsonString(openResult["id"]), jsonString(expectedOpenResult["id"]))
        XCTAssertEqual(jsonString(openResult["url"]), jsonString(expectedOpenResult["url"]))
        XCTAssertEqual(jsonString(openResult["logical_url"]), jsonString(expectedOpenResult["logical_url"]))
        XCTAssertEqual(jsonString(openResult["mode"]), jsonString(expectedOpenResult["mode"]))
        XCTAssertEqual(jsonBool(openResult["minimized"]), jsonBool(expectedOpenResult["minimized"]))

        // Verify expected wait reply contract schema & round-trip.
        let expectedWaitResult = try XCTUnwrap(waitReplyContract["result"] as? [String: Any])
        XCTAssertEqual(jsonUInt64(waitReplyContract["id"]), 8)
        XCTAssertEqual(jsonBool(expectedWaitResult["satisfied"]), true)
        XCTAssertEqual(jsonString(expectedWaitResult["url"]), "http://localhost:5173/app")
        XCTAssertEqual(jsonString(expectedWaitResult["title"]), "Dev App")

        // Sending `browser_wait` (15s timeout) and cancelling via `ui.cancel` aborts the wait immediately
        // and suppresses any stale `ui.reply`.
        sentReplies.removeAll()
        ext.handle(["name": "ui.request", "payload": JSON.encode(waitContract)], host: localHost)
        XCTAssertEqual(mgr.inFlightCancelCountForTesting, 1)
        let waitCtrl = try XCTUnwrap(mgr.controllers["preview-1"])
        XCTAssertEqual(waitCtrl.activeWaitCancelCountForTesting, 1)

        ext.handle(["name": "ui.cancel", "payload": JSON.encode(["id": 8])], host: localHost)
        XCTAssertEqual(mgr.inFlightCancelCountForTesting, 0)
        XCTAssertEqual(waitCtrl.activeWaitCancelCountForTesting, 0)

        RunLoop.main.run(until: Date().addingTimeInterval(0.15))
        XCTAssertTrue(sentReplies.isEmpty, "ui.cancel must suppress ui.reply without emitting stale replies: \(sentReplies)")
        XCTAssertEqual(mgr.inFlightCancelCountForTesting, 0)
        XCTAssertEqual(waitCtrl.activeWaitCancelCountForTesting, 0)
    }

    func testUiCancelScopesBrowserWaitToOriginatingHost() throws {
        let mgr = BrowserManager.shared
        let ext = Extensions.shared
        let router = TerminalURLRouter.shared
        let savedHooks = (mgr.onOpenSurface, mgr.onCloseSurface, mgr.onFocusSurface, mgr.resolvePaneHost)
        let savedExt = (ext.uiHostReplies, ext.isAppActive, ext.remoteCall)
        let savedOpenURL = router.openURL
        let savedPresenter = SessionManager.presentForwardNotice
        defer {
            mgr.onOpenSurface = savedHooks.0
            mgr.onCloseSurface = savedHooks.1
            mgr.onFocusSurface = savedHooks.2
            mgr.resolvePaneHost = savedHooks.3
            mgr.resetAllForTesting()
            ext.uiHostReplies = savedExt.0
            ext.isAppActive = savedExt.1
            ext.remoteCall = savedExt.2
            router.openURL = savedOpenURL
            SessionManager.presentForwardNotice = savedPresenter
            ext.disconnected(host: "box-a")
            ext.disconnected(host: "box-b")
        }

        mgr.resetAllForTesting()
        mgr.onOpenSurface = { _, _ in true }
        mgr.resolvePaneHost = { _ in "box-a" }
        ext.isAppActive = { true }

        // Ensure both hosts start at the same fresh connection generation.
        ext.disconnected(host: "box-a")
        ext.disconnected(host: "box-b")

        var sentReplies: [(HostId, [String: Any])] = []
        let waitReplied = expectation(description: "box-a browser_wait replies after box-b cancel")
        ext.uiHostReplies = { host, payload in
            sentReplies.append((host, payload))
            if host == "box-a", jsonUInt64(payload["id"]) == 8 {
                waitReplied.fulfill()
            }
        }
        SessionManager.presentForwardNotice = { _, _, _ in }

        // Open a browser surface owned by `box-a` and start a `browser_wait` with request id 8.
        ext.handle([
            "name": "ui.request",
            "payload": JSON.encode([
                "id": UInt64(7),
                "kind": "browser_open",
                "params": ["id": "scope-test", "url": "https://example.com/"],
            ]),
        ], host: "box-a")
        sentReplies.removeAll()

        ext.handle([
            "name": "ui.request",
            "payload": JSON.encode([
                "id": UInt64(8),
                "kind": "browser_wait",
                "params": ["id": "scope-test", "selector": "#never-matches", "timeout_ms": 250],
            ]),
        ], host: "box-a")
        XCTAssertEqual(mgr.inFlightCancelCountForTesting, 1)
        let waitCtrl = try XCTUnwrap(mgr.controllers["scope-test"])
        XCTAssertEqual(waitCtrl.activeWaitCancelCountForTesting, 1)

        // Start a deferred OAuth callback `ui.request` (`open`) on `box-b` with the SAME
        // numeric request id (8) and connection generation, then cancel it on `box-b`.
        let openEntered = expectation(description: "box-b forward_open entered")
        let releaseOpen = DispatchSemaphore(value: 0)
        var openedURLs: [URL] = []
        router.openURL = { url in
            openedURLs.append(url)
            return true
        }
        ext.remoteCall = { raw in
            let obj = (JSON.decode(raw) as? [String: Any]) ?? [:]
            switch jsonString(obj["op"]) {
            case "link":
                return JSON.encode(["action": "forward_callback", "port": 54321])
            case "forward_open":
                openEntered.fulfill()
                releaseOpen.wait()
                return JSON.encode([
                    "id": 91, "host": "box-b", "remote_port": 54321, "local_port": 54321,
                    "url": "http://localhost:54321/", "new": true,
                ])
            case "forward_close":
                return JSON.encode(["id": 91])
            default:
                return nil
            }
        }

        ext.handle([
            "name": "ui.request",
            "payload": JSON.encode([
                "id": UInt64(8),
                "kind": "open",
                "target": "https://claude.ai/oauth/authorize?redirect_uri=http%3A%2F%2Flocalhost%3A54321%2Fcb",
                "pane": UInt64(1),
            ]),
        ], host: "box-b")
        wait(for: [openEntered], timeout: 5)

        ext.handle(["name": "ui.cancel", "payload": JSON.encode(["id": UInt64(8)])], host: "box-b")
        releaseOpen.signal()

        // `box-b`'s cancellation must NOT cancel `box-a`'s pending `browser_wait` with id 8.
        XCTAssertEqual(mgr.inFlightCancelCountForTesting, 1, "box-b ui.cancel must not cancel box-a's browser_wait")
        XCTAssertEqual(waitCtrl.activeWaitCancelCountForTesting, 1)

        // `box-a`'s browser_wait remains live and delivers its ui.reply on completion/timeout.
        wait(for: [waitReplied], timeout: 5)
        XCTAssertTrue(openedURLs.isEmpty, "cancelled box-b OAuth open must not launch browser")
        XCTAssertTrue(
            sentReplies.contains(where: { $0.0 == "box-a" && jsonUInt64($0.1["id"]) == 8 }),
            "expected box-a reply for id 8, got \(sentReplies)"
        )
        XCTAssertFalse(
            sentReplies.contains(where: { $0.0 == "box-b" }),
            "cancelled box-b OAuth request must not emit a reply: \(sentReplies)"
        )
    }
}

private final class PaneActionView: NSView {
    override var acceptsFirstResponder: Bool { true }
    @objc func splitForTest(_ sender: Any?) {}
}

private final class CommandActionTarget: NSObject {
    @objc func runUserCommand(_ sender: NSMenuItem) {}
}

final class Locked<Value: Sendable>: @unchecked Sendable {
    // Synchronizes test state read/written across MainActor test assertions and `Extensions.remoteCall` worker threads.
    private let lock = NSLock()
    private var value: Value

    init(_ value: Value) {
        self.value = value
    }

    func withLock<R>(_ body: (inout Value) -> R) -> R {
        lock.lock()
        defer { lock.unlock() }
        return body(&value)
    }
}
