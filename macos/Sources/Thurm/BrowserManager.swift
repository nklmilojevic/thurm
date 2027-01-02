import AppKit
import Foundation

/// Central registry and coordinator for browser preview surfaces, remote tunnel leases,
/// daemon extension (`browser.*`) request dispatch, and "Pick Element -> Send to Agent".
@MainActor
final class BrowserManager: NSObject, NSPopoverDelegate {
    static let shared = BrowserManager()

    private(set) var controllers: [String: BrowserPaneController] = [:]
    private(set) var specs: [String: BrowserSurfaceSpec] = [:]
    private(set) var placements: [String: BrowserPlacement] = [:]
    private(set) var lastFocusedID: String?
    private(set) var forwardLease = BrowserForwardLease()

    private var nextAutoID: Int = 1
    private var inFlightCancels: [ForwardRequests.Key: () -> Void] = [:]
    private weak var pickConfirmPopover: NSPopover?
    private var pickConfirmController: BrowserPickConfirmPopoverController?

    // Layout integration hooks (wired by M4 SessionManager / TabContentView).
    var canOpenSurface: ((BrowserSurfaceSpec, HostId?) -> Bool)?
    var onOpenSurface: ((BrowserSurfaceSpec, BrowserPlacement) -> Bool)?
    var onRetargetSurface: ((BrowserSurfaceSpec, HostId) -> Void)?
    var onCloseSurface: ((String) -> Void)?
    var onFocusSurface: ((String) -> Void)?
    var onSurfaceUpdated: ((BrowserSurfaceSpec) -> Void)?
    var isSurfaceMinimized: ((String) -> Bool)?
    var setSurfaceMinimized: ((String, Bool) -> Void)?
    var resolvePaneHost: ((UInt64) -> HostId?)?
    var listAvailablePanes: (() -> [(key: PaneKey, title: String, isAgent: Bool)])?
    var onPickSendFailed: (@MainActor (_ message: String, _ targetPane: PaneKey) -> Void)?

    // Injectable transport seams (defaulting to live Core / AgentStreamStore).
    var closeForward: @Sendable (UInt64) -> Void = { forwardID in
        DispatchQueue.global(qos: .userInitiated).async {
            _ = Core.shared.remoteCall(["op": "forward_close", "id": NSNumber(value: forwardID)])
        }
    }

    var sendAgentPrompt: @MainActor (
        _ pane: PaneKey,
        _ text: String,
        _ attachments: [AgentPendingAttachment],
        _ completion: @escaping @MainActor @Sendable (Result<AgentPromptSubmitOutcome, AgentStoreError>) -> Void
    ) -> Void = { pane, text, attachments, completion in
        AgentStreamStore.shared.sendPrompt(pane: pane, text: text, attachments: attachments, completion: completion)
    }

    var writeTempFile: @MainActor (
        _ host: HostId,
        _ name: String,
        _ data: Data,
        _ completion: @escaping @MainActor @Sendable ((path: String?, error: String?)) -> Void
    ) -> Void = { host, name, data, completion in
        Core.shared.writeTempFileAsync(host: host, name: name, data: data, completion: completion)
    }

    var pasteToPane: @MainActor (_ pane: PaneKey, _ text: String) -> Void = { pane, text in
        Core.shared.paste(pane, text: text)
    }

    private override init() {
        super.init()
    }

    // MARK: - Surface Registry & Lifecycle

    func ensureController(for spec: BrowserSurfaceSpec) -> BrowserPaneController {
        if let existing = controllers[spec.id], !existing.isClosed {
            if existing.isViewLoaded && !existing.hasInitiatedLoad && existing.webView.url == nil {
                existing.loadInitialURLIfNeeded()
            }
            return existing
        }
        let ctrl = BrowserPaneController(spec: spec)
        ctrl.autoloadOnViewLoad = true
        wireCallbacks(for: ctrl)
        controllers[spec.id] = ctrl
        specs[spec.id] = spec
        if placements[spec.id] == nil {
            placements[spec.id] = BrowserPlacement()
        }
        return ctrl
    }

    func registerController(_ controller: BrowserPaneController, spec: BrowserSurfaceSpec, placement: BrowserPlacement) {
        wireCallbacks(for: controller)
        controllers[spec.id] = controller
        specs[spec.id] = spec
        placements[spec.id] = placement
        lastFocusedID = spec.id
    }

    private func wireCallbacks(for controller: BrowserPaneController) {
        let surfaceID = controller.surfaceID
        controller.onTitleChanged = { [weak self] title in
            self?.updateSpec(id: surfaceID) { spec in
                spec.title = title
            }
        }
        controller.onURLChanged = { [weak self] url in
            self?.updateSpec(id: surfaceID) { spec in
                spec.url = url
            }
        }
        controller.onAddressBarVisibilityChanged = { [weak self] hidden in
            self?.updateSpec(id: surfaceID) { spec in
                spec.hideAddressBar = hidden
            }
        }
        controller.onFocusRequested = { [weak self] in
            self?.noteFocused(surfaceID)
            self?.onFocusSurface?(surfaceID)
        }
    }

    func noteFocused(_ id: String) {
        guard specs[id] != nil else { return }
        lastFocusedID = id
    }

    func updateSpec(id: String, mutate: (inout BrowserSurfaceSpec) -> Void) {
        guard var spec = specs[id] else { return }
        mutate(&spec)
        specs[id] = spec
        onSurfaceUpdated?(spec)
    }

    /// Reconciles an already-tracked browser surface's visibility from an external layout update
    /// without firing `onSurfaceUpdated` (avoiding echo layout saves). Only mutates when the
    /// registered spec belongs to the same host.
    func reconcileSpecFromLayout(_ spec: BrowserSurfaceSpec) {
        guard var existing = specs[spec.id], existing.effectiveHost == spec.effectiveHost else {
            return
        }
        existing.hideAddressBar = spec.hideAddressBar
        specs[spec.id] = existing
        if let ctrl = controllers[spec.id], !ctrl.isClosed {
            ctrl.setAddressBarHidden(spec.hideAddressBar, notify: false)
        }
    }

    func reconcileHiddenTabsFromLayout(_ tabs: [TabLayout]) {
        for tab in tabs {
            for spec in tab.allBrowsers {
                reconcileSpecFromLayout(spec)
            }
        }
    }

    func closeSurface(id: String) {
        let ctrl = controllers.removeValue(forKey: id)
        specs.removeValue(forKey: id)
        placements.removeValue(forKey: id)
        ctrl?.teardown()
        if lastFocusedID == id {
            lastFocusedID = specs.keys.sorted().first
        }
        onCloseSurface?(id)
    }

    var inFlightCancelCountForTesting: Int { inFlightCancels.count }
    var hasPickConfirmControllerForTesting: Bool { pickConfirmController != nil }
    var pickConfirmPopoverForTesting: NSPopover? { pickConfirmPopover }

    func resetAllForTesting() {
        closePickConfirmPopover()
        for id in Array(controllers.keys) {
            controllers[id]?.teardown()
        }
        controllers.removeAll()
        specs.removeAll()
        placements.removeAll()
        lastFocusedID = nil
        forwardLease = BrowserForwardLease()
        nextAutoID = 1
        let cancels = Array(inFlightCancels.values)
        inFlightCancels.removeAll()
        for cancel in cancels { cancel() }
    }

    // MARK: - Remote Forward Leases & Reconnection

    func acquireForwardLease(
        surfaceID: String,
        forward: ForwardInfo,
        createdByBrowser: Bool,
        logicalHost: String
    ) {
        let toClose = forwardLease.acquire(
            surfaceID: surfaceID,
            forward: forward,
            createdByBrowser: createdByBrowser,
            logicalHost: logicalHost
        )
        for fid in toClose {
            closeForward(fid)
        }
    }

    func releaseForwardLease(surfaceID: String) {
        if let fid = forwardLease.release(surfaceID: surfaceID) {
            closeForward(fid)
        }
    }

    func forwardsUpdated(_ list: [ForwardInfo]) {
        let broken = forwardLease.reconcile(activeForwards: list)
        for surfaceID in broken {
            controllers[surfaceID]?.noteForwardClosed()
        }
    }

    func remoteReconnected(_ host: HostId) {
        guard host != localHost else { return }
        for (id, spec) in specs where spec.effectiveHost == host {
            controllers[id]?.reconnectTunnelIfNeeded()
        }
    }

    // MARK: - Extension Request Handling (`UiRequest::Browser*`)

    func cancelExtRequest(key: ForwardRequests.Key) {
        if let cancel = inFlightCancels.removeValue(forKey: key) {
            cancel()
        }
    }

    func cancelExtRequests(for host: HostId) {
        let keys = inFlightCancels.keys.filter { $0.host == host }
        let cancels = keys.compactMap { inFlightCancels.removeValue(forKey: $0) }
        for cancel in cancels {
            cancel()
        }
    }

    func cancelAllExtRequests() {
        let cancels = Array(inFlightCancels.values)
        inFlightCancels.removeAll()
        for cancel in cancels {
            cancel()
        }
    }

    func handleExtRequest(
        _ req: [String: Any],
        sourceHost: HostId,
        connection: Int = 0,
        reply: @escaping @MainActor @Sendable (Any?, String?) -> Void
    ) {
        guard let kind = jsonString(req["kind"]) else {
            reply(nil, "missing browser request kind")
            return
        }
        let reqID = jsonUInt64(req["id"]) ?? 0
        let params = (req["params"] as? [String: Any]) ?? req

        switch kind {
        case "browser_open":
            handleOpen(params: params, sourceHost: sourceHost, reply: reply)
        case "browser_navigate":
            handleNavigate(params: params, sourceHost: sourceHost, reply: reply)
        case "browser_reload":
            handleReload(params: params, sourceHost: sourceHost, reply: reply)
        case "browser_close":
            handleClose(params: params, sourceHost: sourceHost, reply: reply)
        case "browser_list":
            handleList(sourceHost: sourceHost, reply: reply)
        case "browser_screenshot":
            handleScreenshot(params: params, sourceHost: sourceHost, reply: reply)
        case "browser_console":
            handleConsole(params: params, sourceHost: sourceHost, reply: reply)
        case "browser_network":
            handleNetwork(params: params, sourceHost: sourceHost, reply: reply)
        case "browser_eval":
            handleEval(params: params, sourceHost: sourceHost, reply: reply)
        case "browser_click":
            handleClick(params: params, sourceHost: sourceHost, key: ForwardRequests.Key(host: sourceHost, connection: connection, id: reqID), reply: reply)
        case "browser_wait":
            handleWait(params: params, sourceHost: sourceHost, key: ForwardRequests.Key(host: sourceHost, connection: connection, id: reqID), reply: reply)
        default:
            reply(nil, "unsupported browser request kind: \(kind)")
        }
    }

    /// Handles `UiCommand::BrowserOpen / BrowserNavigate / BrowserClose` dispatched via `SessionEventRouter`.
    func handleUiCommand(_ commandName: String, payload: [String: Any], sourceHost: HostId = localHost) {
        switch commandName {
        case "BrowserOpen":
            guard let id = jsonString(payload["id"]),
                  BrowserURLPolicy.isValidBrowserID(id),
                  let rawURL = jsonString(payload["url"]),
                  let validURL = BrowserURLPolicy.validateWebURLString(rawURL) else {
                return
            }
            let requestedHost = jsonString(payload["host"])
            if sourceHost != localHost {
                if let requestedHost, requestedHost != sourceHost {
                    tlog("browser \(id): rejected BrowserOpen from \(sourceHost) targeting host \(requestedHost)")
                    return
                }
                if let existing = specs[id], existing.effectiveHost != sourceHost {
                    tlog("browser \(id): rejected BrowserOpen from \(sourceHost) overwriting host \(existing.effectiveHost)")
                    return
                }
            }
            let host: HostId? = (sourceHost != localHost) ? sourceHost : requestedHost
            let pane = jsonUInt64(payload["pane"])
            let split = jsonString(payload["split"]).flatMap(SplitDirName.init(rawValue:))
            let float = jsonBool(payload["float"]) ?? false
            let minimized = jsonBool(payload["minimized"]) ?? false
            let background = jsonBool(payload["background"]) ?? false
            let hideAddressBar = jsonBool(payload["hide_address_bar"]) ?? specs[id]?.hideAddressBar ?? false
            let frame: [Double]? = {
                if case .fraction(let r) = FloatPlace(json: payload["place"]) {
                    return [Double(r.minX), Double(r.minY), Double(r.width), Double(r.height)]
                }
                return nil
            }()
            let spec = BrowserSurfaceSpec(
                id: id,
                url: validURL,
                title: nil,
                host: host,
                pane: pane,
                hideAddressBar: hideAddressBar
            )
            let placement = BrowserPlacement(
                split: split,
                float: float || frame != nil || minimized,
                frame: frame,
                minimized: minimized,
                tab: false,
                background: background,
                reuse: true
            )
            openOrReuseSurface(spec: spec, placement: placement)

        case "BrowserNavigate":
            guard let id = jsonString(payload["id"]),
                  BrowserURLPolicy.isValidBrowserID(id),
                  let rawURL = jsonString(payload["url"]),
                  let validURL = BrowserURLPolicy.validateWebURLString(rawURL),
                  let spec = specs[id] else {
                return
            }
            if sourceHost != localHost && spec.effectiveHost != sourceHost {
                tlog("browser \(id): rejected BrowserNavigate from \(sourceHost) targeting host \(spec.effectiveHost)")
                return
            }
            let ctrl = ensureController(for: spec)
            ctrl.load(logicalURL: validURL, host: spec.effectiveHost)

        case "BrowserClose":
            guard let id = jsonString(payload["id"]),
                  BrowserURLPolicy.isValidBrowserID(id),
                  let spec = specs[id] else {
                return
            }
            if sourceHost != localHost && spec.effectiveHost != sourceHost {
                tlog("browser \(id): rejected BrowserClose from \(sourceHost) targeting host \(spec.effectiveHost)")
                return
            }
            closeSurface(id: id)

        default:
            break
        }
    }

    // MARK: - Individual Request Handlers

    private func handleOpen(
        params: [String: Any],
        sourceHost: HostId,
        reply: @escaping @MainActor @Sendable (Any?, String?) -> Void
    ) {
        guard let rawURL = jsonString(params["url"]),
              let validURL = BrowserURLPolicy.validateWebURLString(rawURL) else {
            reply(nil, "invalid browser URL: must be http:// or https:// with valid host")
            return
        }

        let explicitID = jsonString(params["id"])
        if let explicitID, !BrowserURLPolicy.isValidBrowserID(explicitID) {
            reply(nil, "invalid browser id")
            return
        }

        let splitRaw = jsonString(params["split"])
        var splitDir: SplitDirName? = nil
        if let splitRaw {
            guard let parsed = SplitDirName(rawValue: splitRaw) else {
                reply(nil, "invalid split direction: \(splitRaw)")
                return
            }
            splitDir = parsed
        }

        let floatFlag = jsonBool(params["float"]) ?? false
        let minimizedFlag = jsonBool(params["minimized"]) ?? false
        let tabFlag = jsonBool(params["tab"]) ?? false
        let backgroundFlag = jsonBool(params["background"]) ?? false
        let reuseFlag = jsonBool(params["reuse"]) ?? false
        let requestedHideAddressBar = jsonBool(params["hide_address_bar"])
        if params["hide_address_bar"] != nil
            && !(params["hide_address_bar"] is NSNull)
            && requestedHideAddressBar == nil {
            reply(nil, "hide_address_bar must be a boolean")
            return
        }

        var frame: [Double]? = nil
        if let rawFrame = params["frame"] as? [Any] {
            guard rawFrame.count == 4 else {
                reply(nil, "frame must have 4 elements [x, y, width, height]")
                return
            }
            let nums = rawFrame.compactMap { jsonDouble($0) }
            guard nums.count == 4,
                  nums.allSatisfy({ $0.isFinite && (0.0...1.0).contains($0) }),
                  nums[2] > 0, nums[3] > 0 else {
                reply(nil, "frame fractions must be finite in 0..=1 with positive width and height")
                return
            }
            frame = nums
        }

        if splitDir != nil && (floatFlag || minimizedFlag || frame != nil || tabFlag) {
            reply(nil, "cannot combine split with float, minimized, frame, or tab")
            return
        }
        if tabFlag && (floatFlag || minimizedFlag || frame != nil) {
            reply(nil, "cannot combine tab with float, minimized, or frame")
            return
        }

        let requestedHost = jsonString(params["host"])
        if sourceHost != localHost {
            if let requestedHost, requestedHost != sourceHost {
                reply(nil, "access denied: remote daemon '\(sourceHost)' cannot specify host '\(requestedHost)'")
                return
            }
        }

        let paneID = jsonUInt64(params["pane"])
        if params["pane"] != nil && !(params["pane"] is NSNull) && paneID == nil {
            reply(nil, "invalid pane id")
            return
        }
        let resolvedHost: HostId?
        if sourceHost != localHost {
            resolvedHost = sourceHost
        } else if let requestedHost {
            resolvedHost = (requestedHost == localHost) ? nil : requestedHost
        } else if let paneID {
            switch inferHostForPane(paneID) {
            case .failure(let err):
                reply(nil, err.message)
                return
            case .success(let inferred):
                resolvedHost = (inferred == localHost) ? nil : inferred
            }
        } else {
            resolvedHost = nil
        }
        let effectiveHost = resolvedHost ?? localHost

        if let explicitID, let existingSpec = specs[explicitID] {
            if sourceHost != localHost && existingSpec.effectiveHost != sourceHost {
                reply(nil, "access denied: browser surface '\(explicitID)' belongs to another host")
                return
            }
            if !reuseFlag {
                reply(nil, "browser surface '\(explicitID)' already exists")
                return
            }
            let existingCtrl = ensureController(for: existingSpec)
            if existingSpec.url != validURL {
                existingCtrl.load(logicalURL: validURL, host: existingSpec.effectiveHost)
            }
            if let requestedHideAddressBar {
                existingCtrl.setAddressBarHidden(requestedHideAddressBar)
            }
            if isSurfaceMinimized?(explicitID) == true {
                setSurfaceMinimized?(explicitID, false)
            }
            if !backgroundFlag {
                noteFocused(explicitID)
                onFocusSurface?(explicitID)
            }
            reply(surfaceInfoJSON(id: explicitID), nil)
            return
        }

        if explicitID == nil && reuseFlag {
            let preferredPaneKey = paneID.map { PaneKey(effectiveHost, $0) }
            if let matchID = findReusableSurfaceID(
                effectiveHost: effectiveHost,
                normalizedURL: validURL,
                preferredPane: preferredPaneKey,
                sourceHost: sourceHost
            ) {
                if let requestedHideAddressBar, let matchSpec = specs[matchID] {
                    ensureController(for: matchSpec).setAddressBarHidden(requestedHideAddressBar)
                }
                if isSurfaceMinimized?(matchID) == true {
                    setSurfaceMinimized?(matchID, false)
                }
                if !backgroundFlag {
                    noteFocused(matchID)
                    onFocusSurface?(matchID)
                }
                reply(surfaceInfoJSON(id: matchID), nil)
                return
            }
        }

        let finalID = explicitID ?? allocateAutoID()
        let spec = BrowserSurfaceSpec(
            id: finalID,
            url: validURL,
            title: nil,
            host: resolvedHost,
            pane: paneID,
            hideAddressBar: requestedHideAddressBar ?? false
        )
        let placement = BrowserPlacement(
            split: splitDir,
            float: floatFlag || minimizedFlag || frame != nil,
            frame: frame,
            minimized: minimizedFlag,
            tab: tabFlag,
            background: backgroundFlag,
            reuse: reuseFlag
        )
        guard openOrReuseSurface(spec: spec, placement: placement) else {
            reply(nil, "browser surface '\(finalID)' is already open on another host")
            return
        }
        reply(surfaceInfoJSON(id: finalID), nil)
    }

    @discardableResult
    private func openOrReuseSurface(spec: BrowserSurfaceSpec, placement: BrowserPlacement) -> Bool {
        let previousHost = specs[spec.id]?.effectiveHost
        if canOpenSurface?(spec, previousHost) == false {
            return false
        }
        let ctrl = ensureController(for: spec)
        let hadLoadedBefore = ctrl.hasInitiatedLoad
        ctrl.setAddressBarHidden(spec.hideAddressBar, notify: false)
        specs[spec.id] = spec
        placements[spec.id] = placement
        if let previousHost, previousHost != spec.effectiveHost {
            onRetargetSurface?(spec, previousHost)
        }
        _ = onOpenSurface?(spec, placement)
        if !placement.background {
            lastFocusedID = spec.id
        }
        if !ctrl.hasInitiatedLoad || (hadLoadedBefore && (ctrl.logicalURLString != spec.url || ctrl.host != spec.effectiveHost)) {
            ctrl.load(logicalURL: spec.url, host: spec.effectiveHost)
        }
        return true
    }

    @discardableResult
    func openPreview(
        url rawURL: String,
        host: HostId,
        pane: UInt64?,
        placement: BrowserPlacement,
        hideAddressBar: Bool = false
    ) -> BrowserSurfaceSpec? {
        guard let validURL = BrowserURLPolicy.validateWebURLString(rawURL) else { return nil }
        let spec = BrowserSurfaceSpec(
            id: allocateAutoID(),
            url: validURL,
            title: nil,
            host: host == localHost ? nil : host,
            pane: pane,
            hideAddressBar: hideAddressBar
        )
        guard openOrReuseSurface(spec: spec, placement: placement) else { return nil }
        return spec
    }

    private func handleNavigate(
        params: [String: Any],
        sourceHost: HostId,
        reply: @escaping @MainActor @Sendable (Any?, String?) -> Void
    ) {
        guard let rawURL = jsonString(params["url"]),
              let validURL = BrowserURLPolicy.validateWebURLString(rawURL) else {
            reply(nil, "invalid browser URL: must be http:// or https:// with valid host")
            return
        }
        switch resolveTarget(params: params, sourceHost: sourceHost) {
        case .failure(let err):
            reply(nil, err.message)
        case .success(let (id, ctrl, spec)):
            ctrl.load(logicalURL: validURL, host: spec.effectiveHost)
            reply(surfaceInfoJSON(id: id), nil)
        }
    }

    private func handleReload(
        params: [String: Any],
        sourceHost: HostId,
        reply: @escaping @MainActor @Sendable (Any?, String?) -> Void
    ) {
        let hard = jsonBool(params["hard"]) ?? false
        switch resolveTarget(params: params, sourceHost: sourceHost) {
        case .failure(let err):
            reply(nil, err.message)
        case .success(let (id, ctrl, _)):
            ctrl.reload(hard: hard)
            reply(surfaceInfoJSON(id: id), nil)
        }
    }

    private func handleClose(
        params: [String: Any],
        sourceHost: HostId,
        reply: @escaping @MainActor @Sendable (Any?, String?) -> Void
    ) {
        switch resolveTarget(params: params, sourceHost: sourceHost) {
        case .failure(let err):
            reply(nil, err.message)
        case .success(let (id, _, _)):
            let info = surfaceInfoJSON(id: id)
            closeSurface(id: id)
            reply(info, nil)
        }
    }

    private func handleList(
        sourceHost: HostId,
        reply: @escaping @MainActor @Sendable (Any?, String?) -> Void
    ) {
        let ids = specs.keys.sorted().filter { id in
            guard let spec = specs[id] else { return false }
            return sourceHost == localHost || spec.effectiveHost == sourceHost
        }
        let list = ids.map { surfaceInfoJSON(id: $0) }
        reply(list, nil)
    }

    private func handleScreenshot(
        params: [String: Any],
        sourceHost: HostId,
        reply: @escaping @MainActor @Sendable (Any?, String?) -> Void
    ) {
        let selector = jsonString(params["selector"])
        if let selector, (selector.isEmpty || selector.utf8.count > 4096 || BrowserURLPolicy.hasUnsafeScalars(selector)) {
            reply(nil, "invalid CSS selector")
            return
        }
        let fullPage = jsonBool(params["full_page"]) ?? false
        switch resolveTarget(params: params, sourceHost: sourceHost) {
        case .failure(let err):
            reply(nil, err.message)
        case .success(let (_, ctrl, _)):
            ctrl.captureScreenshot(selector: selector, fullPage: fullPage) { result in
                switch result {
                case .success(let payload): reply(payload, nil)
                case .failure(let err): reply(nil, err.localizedDescription)
                }
            }
        }
    }

    private func handleConsole(
        params: [String: Any],
        sourceHost: HostId,
        reply: @escaping @MainActor @Sendable (Any?, String?) -> Void
    ) {
        let level = jsonString(params["level"])
        if let level, !["all", "log", "info", "warn", "error", "debug"].contains(level) {
            reply(nil, "invalid console level: \(level)")
            return
        }
        let limit = jsonInt(params["limit"]).map { max(1, min($0, 500)) }
        let clear = jsonBool(params["clear"]) ?? false

        switch resolveTarget(params: params, sourceHost: sourceHost) {
        case .failure(let err):
            reply(nil, err.message)
        case .success(let (_, ctrl, _)):
            let entries = ctrl.consoleEntries(level: level, limit: limit, clear: clear)
            reply(["entries": entries], nil)
        }
    }

    private func handleNetwork(
        params: [String: Any],
        sourceHost: HostId,
        reply: @escaping @MainActor @Sendable (Any?, String?) -> Void
    ) {
        let status = jsonString(params["status"])
        if let status, (status.isEmpty || status.utf8.count > 32 || BrowserURLPolicy.hasUnsafeScalars(status)) {
            reply(nil, "invalid network status filter")
            return
        }
        let failed = jsonBool(params["failed"]) ?? false
        let limit = jsonInt(params["limit"]).map { max(1, min($0, 500)) }
        let clear = jsonBool(params["clear"]) ?? false

        switch resolveTarget(params: params, sourceHost: sourceHost) {
        case .failure(let err):
            reply(nil, err.message)
        case .success(let (_, ctrl, _)):
            let entries = ctrl.networkEntries(status: status, failed: failed, limit: limit, clear: clear)
            reply(["entries": entries], nil)
        }
    }

    private func handleEval(
        params: [String: Any],
        sourceHost: HostId,
        reply: @escaping @MainActor @Sendable (Any?, String?) -> Void
    ) {
        guard let script = jsonString(params["script"]),
              !script.isEmpty,
              script.utf8.count <= 65_536 else {
            reply(nil, "browser eval script must be 1..=65536 bytes")
            return
        }
        switch resolveTarget(params: params, sourceHost: sourceHost) {
        case .failure(let err):
            reply(nil, err.message)
        case .success(let (_, ctrl, _)):
            ctrl.evaluateScript(script) { result in
                switch result {
                case .success(let payload): reply(payload, nil)
                case .failure(let err): reply(nil, err.localizedDescription)
                }
            }
        }
    }

    private func handleClick(
        params: [String: Any],
        sourceHost: HostId,
        key: ForwardRequests.Key,
        reply: @escaping @MainActor @Sendable (Any?, String?) -> Void
    ) {
        guard let selector = jsonString(params["selector"]),
              !selector.isEmpty,
              selector.utf8.count <= 4096,
              !BrowserURLPolicy.hasUnsafeScalars(selector) else {
            reply(nil, "invalid CSS selector")
            return
        }
        let timeoutMs = jsonInt(params["timeout_ms"]).map { max(0, min($0, 120_000)) } ?? 10_000
        switch resolveTarget(params: params, sourceHost: sourceHost) {
        case .failure(let err):
            reply(nil, err.message)
        case .success(let (_, ctrl, _)):
            runClick(on: ctrl, selector: selector, timeoutMs: timeoutMs, key: key, reply: reply)
        }
    }

    func runClick(
        on ctrl: BrowserPaneController,
        selector: String,
        timeoutMs: Int,
        key: ForwardRequests.Key,
        reply: @escaping @MainActor @Sendable (Any?, String?) -> Void
    ) {
        var cancelledByHost = false
        var completed = false
        let cancel = ctrl.clickElement(selector: selector, timeoutMs: timeoutMs) { [weak self] result in
            completed = true
            self?.inFlightCancels.removeValue(forKey: key)
            guard !cancelledByHost else { return }
            switch result {
            case .success(let payload): reply(payload, nil)
            case .failure(let err): reply(nil, err.localizedDescription)
            }
        }
        if !completed {
            inFlightCancels[key] = {
                cancelledByHost = true
                cancel()
            }
        }
    }

    private func handleWait(
        params: [String: Any],
        sourceHost: HostId,
        key: ForwardRequests.Key,
        reply: @escaping @MainActor @Sendable (Any?, String?) -> Void
    ) {
        let selector = jsonString(params["selector"])
        if let selector, (selector.isEmpty || selector.utf8.count > 4096 || BrowserURLPolicy.hasUnsafeScalars(selector)) {
            reply(nil, "invalid CSS selector")
            return
        }
        let visible = jsonBool(params["visible"]) ?? false
        let text = jsonString(params["text"])
        if let text, (text.isEmpty || text.utf8.count > 4096) {
            reply(nil, "wait text must be 1..=4096 bytes")
            return
        }
        let load = jsonBool(params["load"]) ?? false
        let urlSubstr = jsonString(params["url"])
        if let urlSubstr, (urlSubstr.isEmpty || urlSubstr.utf8.count > 4096 || BrowserURLPolicy.hasUnsafeScalars(urlSubstr)) {
            reply(nil, "invalid wait url filter")
            return
        }
        guard selector != nil || text != nil || load || urlSubstr != nil else {
            reply(nil, "browser.wait requires at least one of selector, text, load, or url")
            return
        }
        let timeoutMs = jsonInt(params["timeout_ms"]).map { max(1, min($0, 120_000)) } ?? 30_000

        switch resolveTarget(params: params, sourceHost: sourceHost) {
        case .failure(let err):
            reply(nil, err.message)
        case .success(let (_, ctrl, _)):
            runWait(
                on: ctrl,
                selector: selector,
                visible: visible,
                text: text,
                load: load,
                urlSubstr: urlSubstr,
                timeoutMs: timeoutMs,
                key: key,
                reply: reply
            )
        }
    }

    func runWait(
        on ctrl: BrowserPaneController,
        selector: String?,
        visible: Bool,
        text: String?,
        load: Bool,
        urlSubstr: String?,
        timeoutMs: Int,
        key: ForwardRequests.Key,
        reply: @escaping @MainActor @Sendable (Any?, String?) -> Void
    ) {
        var cancelledByHost = false
        var completed = false
        let cancel = ctrl.waitForCondition(
            selector: selector,
            visible: visible,
            text: text,
            load: load,
            urlSubstring: urlSubstr,
            timeoutMs: timeoutMs
        ) { [weak self] result in
            completed = true
            self?.inFlightCancels.removeValue(forKey: key)
            guard !cancelledByHost else { return }
            switch result {
            case .success(let payload): reply(payload, nil)
            case .failure(let err): reply(nil, err.localizedDescription)
            }
        }
        if !completed {
            inFlightCancels[key] = {
                cancelledByHost = true
                cancel()
            }
        }
    }

    // MARK: - Deterministic Target Resolution & Host Scoping

    private struct TargetError: Error {
        let message: String
    }

    private func resolveTarget(
        params: [String: Any],
        sourceHost: HostId
    ) -> Result<(id: String, controller: BrowserPaneController, spec: BrowserSurfaceSpec), TargetError> {
        if let explicitID = jsonString(params["id"]) {
            guard BrowserURLPolicy.isValidBrowserID(explicitID) else {
                return .failure(TargetError(message: "invalid browser id"))
            }
            guard let spec = specs[explicitID] else {
                return .failure(TargetError(message: "no browser surface '\(explicitID)'"))
            }
            if sourceHost != localHost && spec.effectiveHost != sourceHost {
                return .failure(TargetError(message: "access denied: browser surface '\(explicitID)' belongs to another host"))
            }
            return .success((explicitID, ensureController(for: spec), spec))
        }

        let eligibleIDs = specs.keys.sorted().filter { id in
            guard let spec = specs[id] else { return false }
            return sourceHost == localHost || spec.effectiveHost == sourceHost
        }

        if params["pane"] != nil && !(params["pane"] is NSNull) && jsonUInt64(params["pane"]) == nil {
            return .failure(TargetError(message: "invalid pane id"))
        }
        if let paneID = jsonUInt64(params["pane"]) {
            let matching = eligibleIDs.filter { id in
                guard let spec = specs[id] else { return false }
                if sourceHost != localHost {
                    return spec.effectiveHost == sourceHost && spec.pane == paneID
                }
                return spec.pane == paneID
            }
            if let focused = lastFocusedID, matching.contains(focused), let spec = specs[focused] {
                return .success((focused, ensureController(for: spec), spec))
            }
            if let first = matching.first, let spec = specs[first] {
                return .success((first, ensureController(for: spec), spec))
            }
            return .failure(TargetError(message: "no browser surface paired with pane \(paneID)"))
        }

        if let focused = lastFocusedID, eligibleIDs.contains(focused), let spec = specs[focused] {
            return .success((focused, ensureController(for: spec), spec))
        }

        if eligibleIDs.count == 1, let sole = eligibleIDs.first, let spec = specs[sole] {
            return .success((sole, ensureController(for: spec), spec))
        }

        return .failure(TargetError(message: "no browser surface targeted; pass --id or --pane"))
    }

    private func findReusableSurfaceID(
        effectiveHost: HostId,
        normalizedURL: String,
        preferredPane: PaneKey?,
        sourceHost: HostId
    ) -> String? {
        let candidates = specs.keys.sorted().filter { id in
            guard let spec = specs[id] else { return false }
            if sourceHost != localHost && spec.effectiveHost != sourceHost { return false }
            return spec.effectiveHost == effectiveHost && spec.url == normalizedURL
        }
        guard !candidates.isEmpty else { return nil }
        if let preferredPane,
           let pairedMatch = candidates.first(where: { specs[$0]?.pairedPaneKey == preferredPane }) {
            return pairedMatch
        }
        if let focused = lastFocusedID, candidates.contains(focused) {
            return focused
        }
        return candidates.first
    }

    private func allocateAutoID() -> String {
        while true {
            let candidate = "browser-\(nextAutoID)"
            nextAutoID += 1
            if specs[candidate] == nil {
                return candidate
            }
        }
    }

    private func inferHostForPane(_ paneID: UInt64) -> Result<HostId, TargetError> {
        if let resolved = resolvePaneHost?(paneID) {
            return .success(resolved)
        }
        let matchingHosts = Set(SessionManager.shared.panes.keys.filter { $0.id == paneID }.map(\.host))
        if matchingHosts.count > 1 {
            return .failure(TargetError(message: "pane \(paneID) is ambiguous across hosts; pass --host"))
        }
        if matchingHosts.count == 1, let only = matchingHosts.first {
            return .success(only)
        }
        return .success(localHost)
    }

    func surfaceInfoJSON(id: String) -> [String: Any] {
        guard let spec = specs[id] else { return [:] }
        let ctrl = controllers[id]
        let placement = placements[id] ?? BrowserPlacement()
        let minimized = isSurfaceMinimized?(id) ?? placement.minimized
        let hideAddressBar = ctrl?.isAddressBarHidden ?? spec.hideAddressBar
        let logicalURL = ctrl?.logicalURLString ?? spec.url
        let title = (ctrl?.currentTitle).flatMap { $0.isEmpty ? nil : $0 } ?? spec.title ?? ""
        let loadedURL = ctrl?.webView?.url?.absoluteString ?? logicalURL

        var out: [String: Any] = [
            "id": spec.id,
            "url": loadedURL,
            "logical_url": logicalURL,
            "title": title,
            "host": spec.effectiveHost,
            "mode": placement.modeLabel,
            "minimized": minimized,
            "hide_address_bar": hideAddressBar,
        ]
        if let pane = spec.pane {
            out["pane"] = NSNumber(value: pane)
        }
        if let lease = forwardLease.lease(for: id) {
            out["forward"] = [
                "id": NSNumber(value: lease.forwardId),
                "host": lease.host,
                "remote_port": lease.remotePort,
                "local_port": lease.localPort,
            ]
        }
        return out
    }

    // MARK: - Pick Element -> Send to Agent

    func availablePairingCandidates(preferredHost: HostId) -> [(key: PaneKey, title: String, isAgent: Bool)] {
        if let listAvailablePanes {
            return listAvailablePanes()
        }
        let panes = SessionManager.shared.panes.values.filter(\.alive)
        let sorted = panes.sorted { a, b in
            let aAgent = a.agent != nil
            let bAgent = b.agent != nil
            if aAgent != bAgent { return aAgent }
            let aSameHost = a.host == preferredHost
            let bSameHost = b.host == preferredHost
            if aSameHost != bSameHost { return aSameHost }
            if a.host != b.host { return a.host < b.host }
            return a.id < b.id
        }
        return sorted.map { info in
            (key: info.key, title: info.displayTitle, isAgent: info.agent != nil)
        }
    }

    func defaultTargetPane(for controller: BrowserPaneController) -> PaneKey? {
        if let paired = controller.pairedPane, SessionManager.shared.panes[paired]?.alive == true {
            return paired
        }
        let candidates = availablePairingCandidates(preferredHost: controller.host)
        if let agent = candidates.first(where: { $0.isAgent }) {
            return agent.key
        }
        return candidates.first?.key
    }

    private func closePickConfirmPopover() {
        let popover = pickConfirmPopover
        pickConfirmPopover = nil
        pickConfirmController = nil
        popover?.delegate = nil
        popover?.close()
    }

    func presentSendToAgentConfirmation(
        payload: BrowserPickPayload,
        from controller: BrowserPaneController,
        anchorRect: NSRect
    ) {
        closePickConfirmPopover()
        let candidates = availablePairingCandidates(preferredHost: controller.host)
        let initialPane = defaultTargetPane(for: controller)

        let vc = BrowserPickConfirmPopoverController(
            payload: payload,
            candidates: candidates,
            initialTarget: initialPane,
            onSend: { [weak self, weak controller] editedNote, selectedPane in
                guard let self else { return }
                self.confirmSendPickedElement(
                    payload,
                    editedNote: editedNote,
                    to: selectedPane,
                    from: controller
                )
                self.closePickConfirmPopover()
            },
            onCancel: { [weak self] in
                self?.closePickConfirmPopover()
            }
        )

        let popover = NSPopover()
        popover.behavior = .transient
        popover.delegate = self
        popover.contentViewController = vc
        popover.contentSize = NSSize(width: 360, height: 290)
        pickConfirmController = vc
        pickConfirmPopover = popover
        popover.show(relativeTo: anchorRect, of: controller.webView, preferredEdge: .maxY)
    }

    func popoverDidClose(_ notification: Notification) {
        guard let closed = notification.object as? NSPopover else { return }
        if pickConfirmPopover == nil || pickConfirmPopover === closed {
            pickConfirmController = nil
            pickConfirmPopover = nil
        }
    }

    func confirmSendPickedElement(
        _ payload: BrowserPickPayload,
        editedNote: String,
        to selectedPane: PaneKey?,
        from controller: BrowserPaneController?
    ) {
        var updated = payload
        updated.note = editedNote
        guard let selectedPane else { return }
        sendPickedElement(updated, to: selectedPane) { [weak self, weak controller] result in
            switch result {
            case .success:
                controller?.pairedPane = selectedPane
                if let sid = controller?.surfaceID {
                    self?.updateSpec(id: sid) { $0.pane = selectedPane.id }
                }
            case .failure(let err):
                tlog("browser pick send failed: \(err.localizedDescription)")
                self?.surfacePickSendError(err.localizedDescription, targetPane: selectedPane)
            }
        }
    }

    private func surfacePickSendError(_ message: String, targetPane: PaneKey) {
        if let onPickSendFailed {
            onPickSendFailed(message, targetPane)
            return
        }
        let text = "Failed to send element to \(targetPane.description): \(message)"
        if let view = SessionManager.shared.view(for: targetPane)
            ?? SessionManager.shared.currentController?.content.focusedView {
            view.showToast(text, duration: 5)
            return
        }
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = "Could not send browser element"
        alert.informativeText = text
        alert.addButton(withTitle: "OK")
        if let window = SessionManager.shared.currentController?.window ?? NSApp.keyWindow {
            alert.beginSheetModal(for: window)
        } else {
            alert.runModal()
        }
    }

    /// Sends the picked element context + cropped screenshot PNG into `targetPane`:
    /// - Agent panes: uses `AgentChatAttachmentBuilder.loadMemoryAttachment` + `AgentStreamStore.shared.sendPrompt`
    ///   (which handles local `0600` temp files and remote `writeTempFileAsync` + `AgentPrompt`).
    /// - Plain shell panes: writes PNG via `writeTempFile` (`Core.shared.writeTempFileAsync`), escapes the path
    ///   via `TerminalTextInputLogic.shellEscape`, and pastes via `pasteToPane` (`Core.shared.paste`).
    func sendPickedElement(
        _ payload: BrowserPickPayload,
        to targetPane: PaneKey,
        completion: (@MainActor @Sendable (Result<Void, Error>) -> Void)? = nil
    ) {
        let formattedText = BrowserAgentFormatter.formatPrompt(payload: payload)
        let paneInfo = SessionManager.shared.panes[targetPane]
        let isStructuredAgent = paneInfo?.agent != nil && paneInfo?.alive == true

        if isStructuredAgent {
            var attachments: [AgentPendingAttachment] = []
            if let pngData = payload.pngData {
                let filename = "thurm-element-\(Int(Date().timeIntervalSince1970)).png"
                if case .success(let attachment) = AgentChatAttachmentBuilder.loadMemoryAttachment(data: pngData, filename: filename) {
                    attachments.append(attachment)
                }
            }
            sendAgentPrompt(targetPane, formattedText, attachments) { result in
                switch result {
                case .success:
                    completion?(.success(()))
                case .failure(let err):
                    completion?(.failure(err))
                }
            }
            return
        }

        // Plain shell / non-agent pane fallback
        guard let pngData = payload.pngData, !pngData.isEmpty else {
            pasteToPane(targetPane, formattedText)
            completion?(.success(()))
            return
        }

        let filename = "thurm-element-\(Int(Date().timeIntervalSince1970)).png"
        writeTempFile(targetPane.host, filename, pngData) { [weak self] written in
            guard let self else {
                completion?(.failure(AgentStoreError(message: "Cancelled")))
                return
            }
            if let err = written.error {
                completion?(.failure(AgentStoreError(message: err)))
                return
            }
            guard let remotePath = written.path,
                  let escapedPath = TerminalTextInputLogic.shellEscape(remotePath) else {
                completion?(.failure(AgentStoreError(message: "Temp file returned unsafe path")))
                return
            }
            let message = "\(formattedText)\n\nScreenshot: \(escapedPath)"
            self.pasteToPane(targetPane, message)
            completion?(.success(()))
        }
    }
}

// MARK: - Pick Element Confirmation Popover

@MainActor
private final class BrowserPickConfirmPopoverController: NSViewController, NSTextFieldDelegate {
    private let payload: BrowserPickPayload
    private let candidates: [(key: PaneKey, title: String, isAgent: Bool)]
    private let onSend: (String, PaneKey?) -> Void
    private let onCancel: () -> Void

    private let selectorLabel = NSTextField(labelWithString: "")
    private let previewImageView = NSImageView()
    private let panePopup = NSPopUpButton()
    private let noteField = NSTextField()
    private let sendButton = NSButton(title: "Send to Agent", target: nil, action: nil)
    private let cancelButton = NSButton(title: "Cancel", target: nil, action: nil)

    init(
        payload: BrowserPickPayload,
        candidates: [(key: PaneKey, title: String, isAgent: Bool)],
        initialTarget: PaneKey?,
        onSend: @escaping (String, PaneKey?) -> Void,
        onCancel: @escaping () -> Void
    ) {
        self.payload = payload
        self.candidates = candidates
        self.onSend = onSend
        self.onCancel = onCancel
        super.init(nibName: nil, bundle: nil)

        if candidates.isEmpty {
            panePopup.addItem(withTitle: "No open panes")
            panePopup.isEnabled = false
        } else {
            for (index, c) in candidates.enumerated() {
                let prefix = c.isAgent ? "Agent" : "Pane"
                panePopup.addItem(withTitle: "\(prefix) \(c.key.description) — \(c.title)")
                if c.key == initialTarget {
                    panePopup.selectItem(at: index)
                }
            }
        }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) is not supported")
    }

    override func loadView() {
        let root = NSView(frame: NSRect(x: 0, y: 0, width: 360, height: 290))
        self.view = root

        selectorLabel.stringValue = "<\(payload.tagName)> \(payload.selector)"
        selectorLabel.font = .monospacedSystemFont(ofSize: 11, weight: .semibold)
        selectorLabel.lineBreakMode = .byTruncatingMiddle
        selectorLabel.translatesAutoresizingMaskIntoConstraints = false

        previewImageView.imageScaling = .scaleProportionallyUpOrDown
        previewImageView.wantsLayer = true
        previewImageView.layer?.cornerRadius = 6
        previewImageView.layer?.borderWidth = 0.5
        previewImageView.layer?.borderColor = NSColor.separatorColor.cgColor
        if let data = payload.pngData {
            previewImageView.image = NSImage(data: data)
        }
        previewImageView.translatesAutoresizingMaskIntoConstraints = false

        panePopup.translatesAutoresizingMaskIntoConstraints = false

        noteField.placeholderString = "Optional instruction for agent…"
        noteField.delegate = self
        noteField.translatesAutoresizingMaskIntoConstraints = false

        sendButton.bezelStyle = .rounded
        sendButton.keyEquivalent = "\r"
        sendButton.target = self
        sendButton.action = #selector(sendAction)
        sendButton.isEnabled = !candidates.isEmpty
        sendButton.translatesAutoresizingMaskIntoConstraints = false

        cancelButton.bezelStyle = .rounded
        cancelButton.keyEquivalent = "\u{1B}"
        cancelButton.target = self
        cancelButton.action = #selector(cancelAction)
        cancelButton.translatesAutoresizingMaskIntoConstraints = false

        root.addSubview(selectorLabel)
        root.addSubview(previewImageView)
        root.addSubview(panePopup)
        root.addSubview(noteField)
        root.addSubview(cancelButton)
        root.addSubview(sendButton)

        NSLayoutConstraint.activate([
            selectorLabel.topAnchor.constraint(equalTo: root.topAnchor, constant: 12),
            selectorLabel.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: 12),
            selectorLabel.trailingAnchor.constraint(equalTo: root.trailingAnchor, constant: -12),

            previewImageView.topAnchor.constraint(equalTo: selectorLabel.bottomAnchor, constant: 8),
            previewImageView.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: 12),
            previewImageView.trailingAnchor.constraint(equalTo: root.trailingAnchor, constant: -12),
            previewImageView.heightAnchor.constraint(equalToConstant: 120),

            panePopup.topAnchor.constraint(equalTo: previewImageView.bottomAnchor, constant: 10),
            panePopup.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: 12),
            panePopup.trailingAnchor.constraint(equalTo: root.trailingAnchor, constant: -12),

            noteField.topAnchor.constraint(equalTo: panePopup.bottomAnchor, constant: 8),
            noteField.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: 12),
            noteField.trailingAnchor.constraint(equalTo: root.trailingAnchor, constant: -12),

            sendButton.topAnchor.constraint(equalTo: noteField.bottomAnchor, constant: 12),
            sendButton.trailingAnchor.constraint(equalTo: root.trailingAnchor, constant: -12),
            sendButton.bottomAnchor.constraint(equalTo: root.bottomAnchor, constant: -12),

            cancelButton.centerYAnchor.constraint(equalTo: sendButton.centerYAnchor),
            cancelButton.trailingAnchor.constraint(equalTo: sendButton.leadingAnchor, constant: -8),
        ])
    }

    override func viewDidAppear() {
        super.viewDidAppear()
        view.window?.makeFirstResponder(noteField)
    }

    func control(_ control: NSControl, textView: NSTextView, doCommandBy commandSelector: Selector) -> Bool {
        if commandSelector == #selector(NSResponder.insertNewline(_:)) {
            sendAction()
            return true
        }
        if commandSelector == #selector(NSResponder.cancelOperation(_:)) {
            cancelAction()
            return true
        }
        return false
    }

    @objc private func sendAction() {
        let idx = panePopup.indexOfSelectedItem
        let target = (idx >= 0 && idx < candidates.count) ? candidates[idx].key : nil
        onSend(noteField.stringValue, target)
    }

    @objc private func cancelAction() {
        onCancel()
    }
}
