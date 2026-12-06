import AppKit
import Foundation

// MARK: - Scripting Bridge Helper

@MainActor
enum ScriptingBridgeHandler {
    static var bridge: AutomationBridge = .shared

    nonisolated static func handlesKey(_ key: String) -> Bool {
        switch key {
        case "scriptingTerminalWindows",
             "scriptingWorkspaces",
             "scriptingPanes",
             "scriptingRemoteHosts",
             "scriptingActivePane",
             "scriptingCurrentWorkspace":
            return true
        default:
            return false
        }
    }

    static func terminalWindows() -> [ThurmScriptingWindow] {
        let panesByKey = Dictionary(
            bridge.listPanes().map { ($0.key, $0) },
            uniquingKeysWith: { first, _ in first }
        )
        return bridge.listWindows().map { win in
            let childPanes = win.paneKeys.compactMap { panesByKey[$0] }.map(ThurmScriptingPane.init)
            let active = panesByKey[win.focusedPane].map(ThurmScriptingPane.init)
            return ThurmScriptingWindow(snapshot: win, panes: childPanes, activePane: active)
        }
    }

    static func workspaces() -> [ThurmScriptingWorkspace] {
        bridge.listWorkspaces().map(ThurmScriptingWorkspace.init)
    }

    static func panes() -> [ThurmScriptingPane] {
        bridge.listPanes().map(ThurmScriptingPane.init)
    }

    static func remoteHosts() -> [ThurmScriptingRemoteHost] {
        bridge.listRemoteHosts().map(ThurmScriptingRemoteHost.init)
    }

    static func activePane() -> ThurmScriptingPane? {
        bridge.activePane().map(ThurmScriptingPane.init)
    }

    static func currentWorkspace() -> ThurmScriptingWorkspace? {
        bridge.currentWorkspace().map(ThurmScriptingWorkspace.init)
    }
}

private func withMainActor<T: Sendable>(_ body: @Sendable @MainActor () -> T) -> T {
    if Thread.isMainThread {
        return MainActor.assumeIsolated { body() }
    }
    return DispatchQueue.main.sync {
        MainActor.assumeIsolated { body() }
    }
}

private func applicationScriptClassDescription() -> NSScriptClassDescription? {
    NSScriptClassDescription(for: NSApplication.self)
}

private func optionalStringArg(_ key: String, in args: [String: Any]?) throws -> String? {
    guard let raw = args?[key], !(raw is NSNull) else { return nil }
    guard let value = raw as? String else {
        throw AutomationError.invalidArguments("Expected string for '\(key)'")
    }
    return value
}

private func optionalBoolArg(_ key: String, in args: [String: Any]?) throws -> Bool? {
    guard let raw = args?[key], !(raw is NSNull) else { return nil }
    if let num = raw as? NSNumber {
        if CFGetTypeID(num) == CFBooleanGetTypeID() {
            return num.boolValue
        }
        if !CFNumberIsFloatType(num), num.intValue == 0 || num.intValue == 1 {
            return num.boolValue
        }
    }
    throw AutomationError.invalidArguments("Expected boolean for '\(key)'")
}

private func scriptErrorNumber(for error: Error) -> Int {
    guard let err = error as? AutomationError else {
        return NSInternalScriptError
    }
    switch err {
    case .invalidPath,
         .invalidDirectory,
         .invalidHost,
         .invalidPaneIdentifier,
         .invalidText,
         .textTooLarge,
         .invalidAction,
         .invalidArguments,
         .batchEmpty:
        return NSArgumentsWrongScriptError
    case .unknownHost,
         .hostNotConnected,
         .paneNotFound,
         .paneNotAlive,
         .workspaceNotFound,
         .actionNotFound:
        return NSReceiversCantHandleCommandScriptError
    case .operationFailed:
        return NSInternalScriptError
    }
}

private func applyScriptError(_ error: Error, to command: NSScriptCommand) {
    command.scriptErrorNumber = scriptErrorNumber(for: error)
    command.scriptErrorString = error.localizedDescription
}

// MARK: - Scripting Object Models

@objc(ThurmScriptingWindow)
final class ThurmScriptingWindow: NSObject, @unchecked Sendable {
    let snapshot: AutomationWindowSnapshot
    @objc let panes: [ThurmScriptingPane]
    @objc let activePane: ThurmScriptingPane?

    init(snapshot: AutomationWindowSnapshot, panes: [ThurmScriptingPane], activePane: ThurmScriptingPane?) {
        self.snapshot = snapshot
        self.panes = panes
        self.activePane = activePane
        super.init()
    }

    @objc var uniqueID: NSNumber { NSNumber(value: snapshot.id) }
    @objc var name: String { snapshot.title }
    @objc var hostName: String { snapshot.host }
    @objc var workspaceName: String { snapshot.workspaceName }
    @objc var tabCount: NSNumber { NSNumber(value: snapshot.tabCount) }

    override var objectSpecifier: NSScriptObjectSpecifier? {
        guard let appDesc = applicationScriptClassDescription() else { return nil }
        return NSUniqueIDSpecifier(
            containerClassDescription: appDesc,
            containerSpecifier: nil,
            key: "scriptingTerminalWindows",
            uniqueID: uniqueID
        )
    }
}

@objc(ThurmScriptingWorkspace)
final class ThurmScriptingWorkspace: NSObject, @unchecked Sendable {
    let snapshot: AutomationWorkspaceSnapshot

    init(snapshot: AutomationWorkspaceSnapshot) {
        self.snapshot = snapshot
        super.init()
    }

    @objc var uniqueID: NSNumber { NSNumber(value: snapshot.id) }
    @objc var name: String { snapshot.name }
    @objc var hostName: String { snapshot.host }
    @objc var isShown: NSNumber { NSNumber(value: snapshot.isShown) }
    @objc var tabCount: NSNumber { NSNumber(value: snapshot.tabCount) }

    override var objectSpecifier: NSScriptObjectSpecifier? {
        guard let appDesc = applicationScriptClassDescription() else { return nil }
        return NSUniqueIDSpecifier(
            containerClassDescription: appDesc,
            containerSpecifier: nil,
            key: "scriptingWorkspaces",
            uniqueID: uniqueID
        )
    }
}

@objc(ThurmScriptingPane)
final class ThurmScriptingPane: NSObject, @unchecked Sendable {
    let snapshot: AutomationPaneSnapshot

    init(snapshot: AutomationPaneSnapshot) {
        self.snapshot = snapshot
        super.init()
    }

    @objc var uniqueID: String { snapshot.id }
    @objc var name: String { snapshot.title }
    @objc var title: String { snapshot.title }
    @objc var hostName: String { snapshot.host }
    @objc var workingDirectory: String { snapshot.cwd ?? "" }
    @objc var isAlive: NSNumber { NSNumber(value: snapshot.isAlive) }
    @objc var isActive: NSNumber { NSNumber(value: snapshot.active) }

    override var objectSpecifier: NSScriptObjectSpecifier? {
        guard let appDesc = applicationScriptClassDescription() else { return nil }
        return NSUniqueIDSpecifier(
            containerClassDescription: appDesc,
            containerSpecifier: nil,
            key: "scriptingPanes",
            uniqueID: uniqueID
        )
    }
}

@objc(ThurmScriptingRemoteHost)
final class ThurmScriptingRemoteHost: NSObject, @unchecked Sendable {
    let snapshot: AutomationRemoteHostSnapshot

    init(snapshot: AutomationRemoteHostSnapshot) {
        self.snapshot = snapshot
        super.init()
    }

    @objc var name: String { snapshot.name }
    @objc var isConnected: NSNumber { NSNumber(value: snapshot.connected) }
    @objc var phase: String { snapshot.phase }

    override var objectSpecifier: NSScriptObjectSpecifier? {
        guard let appDesc = applicationScriptClassDescription() else { return nil }
        return NSNameSpecifier(
            containerClassDescription: appDesc,
            containerSpecifier: nil,
            key: "scriptingRemoteHosts",
            name: name
        )
    }
}

// MARK: - AppDelegate Scripting KVC Accessors

extension AppDelegate {
    @objc var scriptingTerminalWindows: [ThurmScriptingWindow] {
        ScriptingBridgeHandler.terminalWindows()
    }

    @objc var scriptingWorkspaces: [ThurmScriptingWorkspace] {
        ScriptingBridgeHandler.workspaces()
    }

    @objc var scriptingPanes: [ThurmScriptingPane] {
        ScriptingBridgeHandler.panes()
    }

    @objc var scriptingRemoteHosts: [ThurmScriptingRemoteHost] {
        ScriptingBridgeHandler.remoteHosts()
    }

    @objc var scriptingActivePane: ThurmScriptingPane? {
        ScriptingBridgeHandler.activePane()
    }

    @objc var scriptingCurrentWorkspace: ThurmScriptingWorkspace? {
        ScriptingBridgeHandler.currentWorkspace()
    }
}

// MARK: - Script Commands

@objc(ThurmNewTerminalCommand)
final class ThurmNewTerminalCommand: NSScriptCommand {
    override func performDefaultImplementation() -> Any? {
        let args = evaluatedArguments ?? arguments
        let directory: String?
        let host: String?
        let newWindow: Bool
        do {
            directory = try optionalStringArg("directory", in: args)
            host = try optionalStringArg("host", in: args)
            newWindow = try optionalBoolArg("newWindow", in: args) ?? false
        } catch {
            applyScriptError(error, to: self)
            return nil
        }
        let outcome: Result<ThurmScriptingPane?, Error> = withMainActor {
            do {
                let pane = try ScriptingBridgeHandler.bridge.openTerminal(
                    directory: directory,
                    host: host,
                    newWindow: newWindow,
                    activate: true
                )
                return .success(pane.map(ThurmScriptingPane.init))
            } catch {
                return .failure(error)
            }
        }
        switch outcome {
        case .success(let pane):
            return pane
        case .failure(let error):
            applyScriptError(error, to: self)
            return nil
        }
    }
}

@objc(ThurmSplitPaneCommand)
final class ThurmSplitPaneCommand: NSScriptCommand {
    static func parseSplitDirection(_ raw: Any?) -> SplitDirName? {
        if let str = raw as? String {
            return SplitDirName(rawValue: str.lowercased())
        }
        if let num = raw as? NSNumber {
            let code = num.uint32Value
            // 'SRGT' = 0x53524754, 'SDWN' = 0x5344574E
            if code == 0x5352_4754 { return .right }
            if code == 0x5344_574E { return .down }
        }
        return nil
    }

    override func performDefaultImplementation() -> Any? {
        let args = evaluatedArguments ?? arguments
        let direction: SplitDirName
        if let rawDirection = args?["direction"], !(rawDirection is NSNull) {
            guard let parsed = Self.parseSplitDirection(rawDirection) else {
                scriptErrorNumber = NSArgumentsWrongScriptError
                scriptErrorString = "Invalid split direction; expected right or down"
                return nil
            }
            direction = parsed
        } else {
            direction = .right
        }
        let directory: String?
        let paneID: String?
        do {
            directory = try optionalStringArg("directory", in: args)
            paneID = try optionalStringArg("paneID", in: args)
        } catch {
            applyScriptError(error, to: self)
            return nil
        }

        let outcome: Result<ThurmScriptingPane?, Error> = withMainActor {
            do {
                let pane = try ScriptingBridgeHandler.bridge.splitPane(
                    direction: direction,
                    directory: directory,
                    targetPane: paneID,
                    activate: true
                )
                return .success(pane.map(ThurmScriptingPane.init))
            } catch {
                return .failure(error)
            }
        }
        switch outcome {
        case .success(let pane):
            return pane
        case .failure(let error):
            applyScriptError(error, to: self)
            return nil
        }
    }
}

@objc(ThurmFocusPaneCommand)
final class ThurmFocusPaneCommand: NSScriptCommand {
    override func performDefaultImplementation() -> Any? {
        guard let paneID = directParameter as? String else {
            scriptErrorNumber = NSArgumentsWrongScriptError
            scriptErrorString = "Expected pane identifier"
            return nil
        }
        let error: Error? = withMainActor {
            do {
                try ScriptingBridgeHandler.bridge.focusPane(identifiedBy: paneID, activate: true)
                return nil
            } catch {
                return error
            }
        }
        if let error {
            applyScriptError(error, to: self)
        }
        return nil
    }
}

@objc(ThurmSendTextCommand)
final class ThurmSendTextCommand: NSScriptCommand {
    override func performDefaultImplementation() -> Any? {
        guard let text = directParameter as? String else {
            scriptErrorNumber = NSArgumentsWrongScriptError
            scriptErrorString = "Expected text string"
            return nil
        }
        let args = evaluatedArguments ?? arguments
        let paneID: String?
        do {
            paneID = try optionalStringArg("paneID", in: args)
        } catch {
            applyScriptError(error, to: self)
            return nil
        }
        let error: Error? = withMainActor {
            do {
                try ScriptingBridgeHandler.bridge.sendText(text, toPane: paneID)
                return nil
            } catch {
                return error
            }
        }
        if let error {
            applyScriptError(error, to: self)
        }
        return nil
    }
}

@objc(ThurmSwitchWorkspaceCommand)
final class ThurmSwitchWorkspaceCommand: NSScriptCommand {
    override func performDefaultImplementation() -> Any? {
        guard let name = directParameter as? String else {
            scriptErrorNumber = NSArgumentsWrongScriptError
            scriptErrorString = "Expected workspace name"
            return nil
        }
        let error: Error? = withMainActor {
            do {
                try ScriptingBridgeHandler.bridge.switchWorkspace(named: name, activate: true)
                return nil
            } catch {
                return error
            }
        }
        if let error {
            applyScriptError(error, to: self)
        }
        return nil
    }
}

@objc(ThurmPerformActionCommand)
final class ThurmPerformActionCommand: NSScriptCommand {
    override func performDefaultImplementation() -> Any? {
        guard let name = directParameter as? String else {
            scriptErrorNumber = NSArgumentsWrongScriptError
            scriptErrorString = "Expected action name"
            return nil
        }
        let args = evaluatedArguments ?? arguments
        let host: String?
        do {
            host = try optionalStringArg("host", in: args)
        } catch {
            applyScriptError(error, to: self)
            return nil
        }
        let error: Error? = withMainActor {
            do {
                try ScriptingBridgeHandler.bridge.performAction(named: name, onHost: host)
                return nil
            } catch {
                return error
            }
        }
        if let error {
            applyScriptError(error, to: self)
        }
        return nil
    }
}
