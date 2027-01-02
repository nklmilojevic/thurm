import AppKit
import ImageIO
import Network
import WebKit
import XCTest
@testable import Thurm

@MainActor
final class BrowserWebViewTests: XCTestCase {
    private var windows: [NSWindow] = []
    private var listeners: [NWListener] = []
    private var controllers: [BrowserPaneController] = []
    private var savedPanes: [PaneKey: PaneInfo] = [:]

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
        savedPanes = SessionManager.shared.panes
        BrowserManager.shared.resetAllForTesting()
    }

    override func tearDown() async throws {
        for ctrl in controllers {
            ctrl.teardown()
        }
        controllers.removeAll()
        for window in windows {
            window.close()
        }
        windows.removeAll()
        for listener in listeners {
            listener.cancel()
        }
        listeners.removeAll()
        SessionManager.shared.panes = savedPanes
        BrowserManager.shared.resetAllForTesting()
        try await super.tearDown()
    }

    // MARK: - Helpers

    private func hostInWindow(_ controller: BrowserPaneController, size: NSSize = NSSize(width: 800, height: 600)) {
        _ = controller.view
        let win = NSWindow(
            contentRect: NSRect(origin: .zero, size: size),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        win.isReleasedWhenClosed = false
        win.contentView = controller.view
        controller.view.frame = NSRect(origin: .zero, size: size)
        controller.view.layoutSubtreeIfNeeded()
        windows.append(win)
        controllers.append(controller)
    }

    private func pumpRunLoop(timeout: TimeInterval = 8, until condition: () -> Bool) -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while !condition(), Date() < deadline {
            RunLoop.main.run(until: Date().addingTimeInterval(0.02))
        }
        return condition()
    }

    private func startHTTPServer(
        handler: @escaping @Sendable (String, String) -> (status: String, contentType: String, body: String)
    ) throws -> Int {
        let listener = try NWListener(using: .tcp, on: .any)
        let ready = DispatchSemaphore(value: 0)
        listener.stateUpdateHandler = { state in
            if case .ready = state { ready.signal() }
            if case .failed = state { ready.signal() }
        }
        listener.newConnectionHandler = { conn in
            conn.start(queue: .global(qos: .userInitiated))
            conn.receive(minimumIncompleteLength: 1, maximumLength: 65536) { data, _, _, _ in
                let raw = data.flatMap { String(data: $0, encoding: .utf8) } ?? ""
                let firstLine = raw.split(separator: "\r\n", maxSplits: 1).first ?? ""
                let parts = firstLine.split(separator: " ")
                let method = parts.count >= 1 ? String(parts[0]) : "GET"
                let path = parts.count >= 2 ? String(parts[1]) : "/"
                let res = handler(method, path)
                let bodyData = Data(res.body.utf8)
                let header = "HTTP/1.1 \(res.status)\r\nContent-Type: \(res.contentType); charset=utf-8\r\nContent-Length: \(bodyData.count)\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
                var payload = Data(header.utf8)
                payload.append(bodyData)
                conn.send(content: payload, completion: .contentProcessed { _ in
                    conn.cancel()
                })
            }
        }
        listener.start(queue: .global(qos: .userInitiated))
        _ = ready.wait(timeout: .now() + 5)
        guard let port = listener.port?.rawValue else {
            listener.cancel()
            throw XCTSkip("Could not bind ephemeral NWListener port")
        }
        listeners.append(listener)
        return Int(port)
    }

    private func decodePNGSize(_ data: Data) -> (width: Int, height: Int)? {
        let pngSignature = Data([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])
        guard data.starts(with: pngSignature),
              let src = CGImageSourceCreateWithData(data as CFData, nil),
              let img = CGImageSourceCreateImageAtIndex(src, 0, nil) else {
            return nil
        }
        return (img.width, img.height)
    }

    // MARK: - 1. Navigation, Reload, Console & Fetch/XHR Network Capture

    func testNavigationReloadConsoleAndNetworkCapture() throws {
        let pageLoads = LockedCounter()
        let port = try startHTTPServer { _, path in
            switch path {
            case "/api/ok":
                return ("200 OK", "application/json", #"{"ok":true}"#)
            case "/api/fail":
                return ("500 Internal Server Error", "application/json", #"{"err":"boom"}"#)
            case "/api/xhr":
                return ("201 Created", "application/json", #"{"created":1}"#)
            default:
                let count = pageLoads.increment()
                let html = """
                <!doctype html>
                <html>
                <head><title>App Load \(count)</title></head>
                <body>
                  <h1 id="heading">Hello Load \(count)</h1>
                  <script>
                    console.log('boot log', { load: \(count) });
                    console.warn('sample warning');
                    console.error('sample error');
                    window.__runNet = async () => {
                        await fetch('/api/ok');
                        await fetch('/api/fail', { method: 'POST' });
                        await new Promise((resolve) => {
                            const x = new XMLHttpRequest();
                            x.open('PUT', '/api/xhr');
                            x.onloadend = () => resolve();
                            x.send('payload');
                        });
                        return true;
                    };
                  </script>
                </body>
                </html>
                """
                return ("200 OK", "text/html", html)
            }
        }

        let baseURL = "http://127.0.0.1:\(port)/"
        let ctrl = BrowserPaneController(spec: BrowserSurfaceSpec(id: "web-1", url: baseURL))
        hostInWindow(ctrl)
        var finishes = 0
        ctrl.onStateChanged = { finishes += 1 }
        ctrl.load(logicalURL: baseURL, host: localHost)
        XCTAssertTrue(pumpRunLoop { finishes >= 1 && !ctrl.isLoading && ctrl.webView.title == "App Load 1" })
        XCTAssertEqual(ctrl.logicalURLString, baseURL)

        // Verify console capture filtering & clear
        XCTAssertTrue(pumpRunLoop { ctrl.consoleEntries(level: nil, limit: nil, clear: false).count >= 3 })
        let errorsOnly = ctrl.consoleEntries(level: "error", limit: nil, clear: false)
        XCTAssertTrue(errorsOnly.contains { jsonString($0["message"]) == "sample error" })
        XCTAssertFalse(errorsOnly.contains { jsonString($0["level"]) == "warn" })

        let limitedConsole = ctrl.consoleEntries(level: "all", limit: 2, clear: true)
        XCTAssertEqual(limitedConsole.count, 2)
        XCTAssertTrue(ctrl.consoleEntries(level: nil, limit: nil, clear: false).isEmpty)

        // Trigger fetch + XHR network calls & verify capture
        var netEvalDone = false
        ctrl.evaluateScript("window.__runNet()") { _ in netEvalDone = true }
        XCTAssertTrue(pumpRunLoop { netEvalDone })
        XCTAssertTrue(pumpRunLoop { ctrl.networkEntries(status: nil, failed: false, limit: nil, clear: false).count >= 3 })

        let allNet = ctrl.networkEntries(status: nil, failed: false, limit: nil, clear: false)
        XCTAssertTrue(allNet.contains { jsonString($0["method"]) == "GET" && jsonInt($0["status"]) == 200 && jsonString($0["resource_type"]) == "fetch" })
        XCTAssertTrue(allNet.contains { jsonString($0["method"]) == "POST" && jsonInt($0["status"]) == 500 && jsonString($0["resource_type"]) == "fetch" })
        XCTAssertTrue(allNet.contains { jsonString($0["method"]) == "PUT" && jsonInt($0["status"]) == 201 && jsonString($0["resource_type"]) == "xhr" })

        let failedOnly = ctrl.networkEntries(status: nil, failed: true, limit: nil, clear: false)
        XCTAssertEqual(failedOnly.count, 1)
        XCTAssertEqual(jsonInt(failedOnly.first?["status"]), 500)

        let status5xx = ctrl.networkEntries(status: "5xx", failed: false, limit: nil, clear: true)
        XCTAssertEqual(status5xx.count, 1)
        XCTAssertTrue(ctrl.networkEntries(status: nil, failed: false, limit: nil, clear: false).isEmpty)

        // Reload updates page content
        let prevFinishes = finishes
        ctrl.reload(hard: true)
        XCTAssertTrue(pumpRunLoop { finishes > prevFinishes && !ctrl.isLoading && ctrl.webView.title == "App Load 2" })
    }

    // MARK: - 2. Eval, Click, Wait & Timeout

    func testEvalClickWaitAndTimeout() throws {
        let port = try startHTTPServer { _, path in
            if path == "/next" {
                return ("200 OK", "text/html", "<html><head><title>Next Page</title></head><body><div id='done'>Arrived!</div></body></html>")
            }
            let html = """
            <!doctype html>
            <html>
            <head><title>Interactive App</title></head>
            <body>
              <button id="go-btn">Proceed</button>
              <div id="status">idle</div>
              <script>
                document.getElementById('go-btn').addEventListener('click', () => {
                    document.getElementById('status').textContent = 'clicked';
                    setTimeout(() => {
                        const badge = document.createElement('div');
                        badge.id = 'async-ready';
                        badge.textContent = 'Ready Now';
                        badge.style.width = '120px';
                        badge.style.height = '32px';
                        document.body.appendChild(badge);
                    }, 80);
                });
              </script>
            </body>
            </html>
            """
            return ("200 OK", "text/html", html)
        }

        let ctrl = BrowserPaneController(spec: BrowserSurfaceSpec(id: "web-2", url: "http://127.0.0.1:\(port)/"))
        hostInWindow(ctrl)
        var finished = false
        ctrl.onStateChanged = { finished = true }
        ctrl.load(logicalURL: "http://127.0.0.1:\(port)/", host: localHost)
        XCTAssertTrue(pumpRunLoop { finished && !ctrl.isLoading && ctrl.webView.title == "Interactive App" })

        // Eval: sync, async promise, JSON object, undefined
        func runEval(_ script: String) throws -> [String: Any] {
            var res: Result<[String: Any], BrowserScriptError>?
            ctrl.evaluateScript(script) { res = $0 }
            XCTAssertTrue(pumpRunLoop { res != nil })
            return try XCTUnwrap(res).get()
        }
        let numRes = try runEval("21 * 2")
        XCTAssertEqual(jsonString(numRes["type"]), "number")
        XCTAssertEqual(jsonInt(numRes["value"]), 42)

        let asyncRes = try runEval("return await Promise.resolve({ ok: true, count: 3 })")
        XCTAssertEqual(jsonString(asyncRes["type"]), "json")
        let obj = try XCTUnwrap(asyncRes["value"] as? [String: Any])
        XCTAssertEqual(obj["ok"] as? Bool, true)
        XCTAssertEqual(obj["count"] as? Int, 3)

        let promiseExprRes = try runEval("Promise.resolve({ viaExpr: 7 })")
        XCTAssertEqual(jsonString(promiseExprRes["type"]), "json")
        XCTAssertEqual((promiseExprRes["value"] as? [String: Any])?["viaExpr"] as? Int, 7)

        let undefRes = try runEval("void 0")
        XCTAssertEqual(jsonString(undefRes["type"]), "undefined")

        // Click #go-btn
        var clickRes: Result<[String: Any], BrowserScriptError>?
        _ = ctrl.clickElement(selector: "#go-btn", timeoutMs: 2000) { clickRes = $0 }
        XCTAssertTrue(pumpRunLoop { clickRes != nil })
        let clicked = try XCTUnwrap(clickRes).get()
        XCTAssertEqual(jsonBool(clicked["clicked"]), true)
        XCTAssertEqual(jsonString(clicked["tag"]), "button")

        // Wait for async element #async-ready to appear and be visible + contain text + url match
        var waitRes: Result<[String: Any], BrowserScriptError>?
        _ = ctrl.waitForCondition(
            selector: "#async-ready",
            visible: true,
            text: "Ready Now",
            load: true,
            urlSubstring: "127.0.0.1:\(port)",
            timeoutMs: 3000
        ) { waitRes = $0 }
        XCTAssertTrue(pumpRunLoop { waitRes != nil })
        let waited = try XCTUnwrap(waitRes).get()
        XCTAssertEqual(jsonBool(waited["satisfied"]), true)
        XCTAssertEqual(jsonString(waited["title"]), "Interactive App")

        // Wait timeout returns satisfied: false, timed_out: true
        var timeoutRes: Result<[String: Any], BrowserScriptError>?
        _ = ctrl.waitForCondition(
            selector: "#never-exists",
            visible: false,
            text: nil,
            load: false,
            urlSubstring: nil,
            timeoutMs: 120
        ) { timeoutRes = $0 }
        XCTAssertTrue(pumpRunLoop { timeoutRes != nil })
        let timedOut = try XCTUnwrap(timeoutRes).get()
        XCTAssertEqual(jsonBool(timedOut["satisfied"]), false)
        XCTAssertEqual(jsonBool(timedOut["timed_out"]), true)
    }

    // MARK: - 3. Full, Viewport & Selector-Cropped PNG Screenshot (<= 5 MiB)

    func testViewportSelectorCroppedAndFullPageScreenshots() throws {
        let port = try startHTTPServer { _, _ in
            let html = """
            <!doctype html>
            <html>
            <head>
              <title>Screenshot Test</title>
              <style>
                body { margin: 0; background: #1e293b; font-family: sans-serif; }
                #hero-card {
                  position: absolute; left: 40px; top: 40px; width: 220px; height: 110px;
                  background: #ef4444; color: white; padding: 12px; box-sizing: border-box;
                }
                #tall-spacer { height: 1600px; }
              </style>
            </head>
            <body>
              <div id="hero-card">Hero Card</div>
              <div id="tall-spacer"></div>
            </body>
            </html>
            """
            return ("200 OK", "text/html", html)
        }

        let ctrl = BrowserPaneController(spec: BrowserSurfaceSpec(id: "shot-1", url: "http://127.0.0.1:\(port)/"))
        hostInWindow(ctrl, size: NSSize(width: 800, height: 600))
        var finished = false
        ctrl.onStateChanged = { finished = true }
        ctrl.load(logicalURL: "http://127.0.0.1:\(port)/", host: localHost)
        XCTAssertTrue(pumpRunLoop { finished && !ctrl.isLoading && ctrl.webView.title == "Screenshot Test" })

        func capture(selector: String?, fullPage: Bool) throws -> (data: Data, width: Int, height: Int) {
            var res: Result<[String: Any], BrowserScriptError>?
            ctrl.captureScreenshot(selector: selector, fullPage: fullPage) { res = $0 }
            XCTAssertTrue(pumpRunLoop(timeout: 10) { res != nil })
            let dict = try XCTUnwrap(res).get()
            let b64 = try XCTUnwrap(jsonString(dict["png_base64"]))
            let data = try XCTUnwrap(Data(base64Encoded: b64))
            XCTAssertLessThanOrEqual(data.count, BrowserPaneController.maxScreenshotPNGBytes)
            let w = try XCTUnwrap(jsonInt(dict["width"]))
            let h = try XCTUnwrap(jsonInt(dict["height"]))
            let decoded = try XCTUnwrap(decodePNGSize(data))
            XCTAssertEqual(decoded.width, w)
            XCTAssertEqual(decoded.height, h)
            return (data, w, h)
        }

        let viewport = try capture(selector: nil, fullPage: false)
        XCTAssertGreaterThan(viewport.width, 0)
        XCTAssertGreaterThan(viewport.height, 0)

        let cropped = try capture(selector: "#hero-card", fullPage: false)
        XCTAssertGreaterThan(cropped.width, 0)
        XCTAssertGreaterThan(cropped.height, 0)
        XCTAssertLessThan(cropped.width, viewport.width)
        XCTAssertLessThan(cropped.height, viewport.height)

        let full = try capture(selector: nil, fullPage: true)
        XCTAssertGreaterThan(full.height, viewport.height, "fullPage PDF-rendered PNG should exceed viewport height")
    }

    // MARK: - 4. Pick Element -> Send to Agent (Agent Pane + Shell Pane Fallback)

    func testPickElementCapturesCroppedPNGAndDeliversToAgentAndShellPanes() throws {
        let port = try startHTTPServer { _, _ in
            let html = """
            <!doctype html>
            <html>
            <head>
              <title>Picker Target</title>
              <style>
                body { margin: 0; padding: 24px; background: #0f172a; }
                #buy-btn {
                  width: 180px; height: 48px; background: #2563eb; color: #ffffff;
                  font-size: 16px; border: 0; border-radius: 6px;
                }
              </style>
            </head>
            <body>
              <button id="buy-btn" data-testid="checkout-cta">Buy Now</button>
              <script>console.error('payment warning logged');</script>
            </body>
            </html>
            """
            return ("200 OK", "text/html", html)
        }

        let ctrl = BrowserPaneController(spec: BrowserSurfaceSpec(id: "pick-1", url: "http://127.0.0.1:\(port)/", pane: 77))
        hostInWindow(ctrl, size: NSSize(width: 800, height: 600))

        var capturedPayload: BrowserPickPayload?
        ctrl.onPickedElement = { payload, _, _ in
            capturedPayload = payload
        }

        var finished = false
        ctrl.onStateChanged = { finished = true }
        ctrl.load(logicalURL: "http://127.0.0.1:\(port)/", host: localHost)
        XCTAssertTrue(pumpRunLoop {
            finished && !ctrl.isLoading && ctrl.webView.title == "Picker Target" && !ctrl.consoleEntries(level: "error", limit: nil, clear: false).isEmpty
        })

        // Activate pick mode (installs pickerRuntimeJS into isolated inspectorWorld) and click #buy-btn center in inspectorWorld.
        ctrl.setPickElementMode(true)
        XCTAssertTrue(ctrl.isPickingElement)
        XCTAssertTrue(pumpRunLoop {
            var installed = false
            ctrl.webView.callAsyncJavaScript(
                "return typeof globalThis.__thurmCleanupPicker === 'function';",
                arguments: [:],
                in: nil,
                in: BrowserPaneController.inspectorWorld
            ) { res in
                if case .success(let v) = res, (v as? Bool) == true { installed = true }
            }
            RunLoop.main.run(until: Date().addingTimeInterval(0.03))
            return installed
        })

        ctrl.webView.callAsyncJavaScript(
            """
            const btn = Document.prototype.querySelector.call(document, '#buy-btn');
            const r = Element.prototype.getBoundingClientRect.call(btn);
            document.dispatchEvent(new MouseEvent('click', {
                bubbles: true, cancelable: true,
                clientX: r.left + r.width / 2,
                clientY: r.top + r.height / 2
            }));
            return true;
            """,
            arguments: [:],
            in: nil,
            in: BrowserPaneController.inspectorWorld
        ) { _ in }

        XCTAssertTrue(pumpRunLoop { capturedPayload != nil })
        let picked = try XCTUnwrap(capturedPayload)
        XCTAssertFalse(ctrl.isPickingElement)
        XCTAssertEqual(picked.selector, "#buy-btn")
        XCTAssertEqual(picked.tagName, "button")
        XCTAssertEqual(picked.attributes["data-testid"], "checkout-cta")
        XCTAssertEqual(picked.textPreview, "Buy Now")
        XCTAssertEqual(picked.consoleErrors.last?.message, "payment warning logged")
        let pngData = try XCTUnwrap(picked.pngData)
        XCTAssertLessThanOrEqual(pngData.count, BrowserPaneController.maxScreenshotPNGBytes)
        XCTAssertNotNil(decodePNGSize(pngData))

        // Deliver to structured Agent pane via BrowserManager.sendPickedElement
        let mgr = BrowserManager.shared
        let savedDelivery = (mgr.sendAgentPrompt, mgr.writeTempFile, mgr.pasteToPane)
        defer {
            mgr.sendAgentPrompt = savedDelivery.0
            mgr.writeTempFile = savedDelivery.1
            mgr.pasteToPane = savedDelivery.2
        }

        let agentPane = PaneKey(localHost, 77)
        SessionManager.shared.panes[agentPane] = PaneInfo(json: [
            "id": 77,
            "alive": true,
            "agent": ["name": "Claude", "kind": "claude", "status": "Idle"],
        ])

        var sentPromptText: String?
        var sentAttachments: [AgentPendingAttachment] = []
        var agentSendDone = false
        mgr.sendAgentPrompt = { pane, text, attachments, completion in
            XCTAssertEqual(pane, agentPane)
            sentPromptText = text
            sentAttachments = attachments
            completion(.success(.submitted))
            agentSendDone = true
        }

        var agentPayload = picked
        agentPayload.note = "Increase contrast on CTA"
        mgr.sendPickedElement(agentPayload, to: agentPane)
        XCTAssertTrue(agentSendDone)
        XCTAssertTrue(sentPromptText?.contains("## Browser Element Context") == true)
        XCTAssertTrue(sentPromptText?.contains("#buy-btn") == true)
        XCTAssertTrue(sentPromptText?.contains("Increase contrast on CTA") == true)
        XCTAssertEqual(sentAttachments.count, 1)
        let firstAttachment = try XCTUnwrap(sentAttachments.first)
        XCTAssertEqual(firstAttachment.mimeType, "image/png")
        XCTAssertEqual(firstAttachment.imageData, pngData)

        // Deliver to plain shell pane fallback: writeTempFile + shellEscape + pasteToPane
        let shellPane = PaneKey(localHost, 88)
        SessionManager.shared.panes[shellPane] = PaneInfo(json: ["id": 88, "alive": true])

        var pastedText: String?
        mgr.writeTempFile = { host, name, data, completion in
            XCTAssertEqual(host, localHost)
            XCTAssertTrue(name.hasSuffix(".png"))
            XCTAssertEqual(data, pngData)
            completion((path: "/tmp/thurm shots/element 1.png", error: nil))
        }
        mgr.pasteToPane = { pane, text in
            XCTAssertEqual(pane, shellPane)
            pastedText = text
        }
        mgr.sendPickedElement(agentPayload, to: shellPane)
        XCTAssertTrue(pastedText?.contains("Screenshot: /tmp/thurm\\ shots/element\\ 1.png") == true)
        XCTAssertTrue(pastedText?.contains("#buy-btn") == true)
    }

    // MARK: - 5. Restored/Un-Parked Auto-Load & Live Title KVO

    func testRestoredEnsureControllerAutoLoadsAndTitleKVOTracksSPAChanges() throws {
        let port = try startHTTPServer { _, _ in
            let html = """
            <!doctype html>
            <html>
            <head><title>Restored Initial</title></head>
            <body><div id="app">ready</div></body>
            </html>
            """
            return ("200 OK", "text/html", html)
        }

        let mgr = BrowserManager.shared
        let url = "http://127.0.0.1:\(port)/"
        let spec = BrowserSurfaceSpec(id: "restored-1", url: url)

        // 1. ensureController marks autoloadOnViewLoad; mounting view triggers loadView() -> loadInitialURLIfNeeded().
        let ctrl = mgr.ensureController(for: spec)
        XCTAssertTrue(ctrl.autoloadOnViewLoad)
        XCTAssertFalse(ctrl.hasInitiatedLoad)

        var observedTitles: [String] = []
        var surfaceUpdates: [BrowserSurfaceSpec] = []
        let savedSurfaceUpdated = mgr.onSurfaceUpdated
        defer { mgr.onSurfaceUpdated = savedSurfaceUpdated }
        mgr.onSurfaceUpdated = { surfaceUpdates.append($0) }
        ctrl.onTitleChanged = { observedTitles.append($0) }

        hostInWindow(ctrl)
        XCTAssertTrue(ctrl.hasInitiatedLoad)
        XCTAssertTrue(pumpRunLoop {
            !ctrl.isLoading && ctrl.currentTitle == "Restored Initial"
        })
        XCTAssertTrue(observedTitles.contains("Restored Initial"))

        // 2. SPA document.title mutation triggers KVO -> updates currentTitle, onTitleChanged, and sanitized spec.
        ctrl.evaluateScript("document.title = 'SPA Updated\\u061C Title'") { _ in }
        XCTAssertTrue(pumpRunLoop { ctrl.currentTitle == "SPA Updated Title" })
        XCTAssertEqual(observedTitles.last, "SPA Updated Title")

        // 3. Un-parked existing controller whose view loaded without autoload still auto-loads on ensureController.
        let unparkedSpec = BrowserSurfaceSpec(id: "unparked-1", url: url)
        let preloaded = BrowserPaneController(spec: unparkedSpec)
        _ = preloaded.view // loadView() with autoloadOnViewLoad == false
        XCTAssertFalse(preloaded.hasInitiatedLoad)
        XCTAssertNil(preloaded.webView.url)
        mgr.registerController(preloaded, spec: unparkedSpec, placement: BrowserPlacement())
        controllers.append(preloaded)

        let returned = mgr.ensureController(for: unparkedSpec)
        XCTAssertTrue(returned === preloaded)
        XCTAssertTrue(preloaded.hasInitiatedLoad)
        XCTAssertTrue(pumpRunLoop { !preloaded.isLoading && preloaded.currentTitle == "Restored Initial" })
    }

    // MARK: - 6. Full-Page PDF->PNG Uniform Aspect Ratio, Send-to-Agent Feedback & Wait Cancel

    private func makeSyntheticPDF(size: CGSize) throws -> Data {
        let data = NSMutableData()
        var mediaBox = CGRect(origin: .zero, size: size)
        let consumer = try XCTUnwrap(CGDataConsumer(data: data))
        let ctx = try XCTUnwrap(CGContext(consumer: consumer, mediaBox: &mediaBox, nil))
        ctx.beginPDFPage(nil)
        ctx.setFillColor(NSColor.systemBlue.cgColor)
        ctx.fill(CGRect(origin: .zero, size: size))
        ctx.endPDFPage()
        ctx.closePDF()
        return data as Data
    }

    func testFullPagePDFToBoundedPNGPreservesAspectRatioUnderAxisClamps() throws {
        // 1. Wide page exceeding 4096 width while height < 16384 -> uniform 0.5x scale (4096 x 500)
        let widePDF = try makeSyntheticPDF(size: CGSize(width: 8192, height: 1000))
        let wide = try XCTUnwrap(BrowserPaneController.renderFullPagePDFToBoundedPNG(
            pdfData: widePDF,
            maxBytes: BrowserPaneController.maxScreenshotPNGBytes
        ))
        XCTAssertEqual(wide.width, 4096)
        XCTAssertEqual(wide.height, 500)

        // 2. Tall page exceeding 16384 height while width < 4096 -> uniform 0.5x scale (500 x 16384)
        let tallPDF = try makeSyntheticPDF(size: CGSize(width: 1000, height: 32768))
        let tall = try XCTUnwrap(BrowserPaneController.renderFullPagePDFToBoundedPNG(
            pdfData: tallPDF,
            maxBytes: BrowserPaneController.maxScreenshotPNGBytes
        ))
        XCTAssertEqual(tall.width, 500)
        XCTAssertEqual(tall.height, 16384)
    }

    func testConfirmSendPickedElementUpdatesPairingOnlyOnSuccessAndSurfacesFailure() throws {
        let mgr = BrowserManager.shared
        let savedDelivery = (mgr.sendAgentPrompt, mgr.writeTempFile, mgr.pasteToPane, mgr.onPickSendFailed)
        defer {
            mgr.sendAgentPrompt = savedDelivery.0
            mgr.writeTempFile = savedDelivery.1
            mgr.pasteToPane = savedDelivery.2
            mgr.onPickSendFailed = savedDelivery.3
        }

        let spec = BrowserSurfaceSpec(id: "pick-confirm-1", url: "https://example.com/")
        let ctrl = mgr.ensureController(for: spec)
        controllers.append(ctrl)

        let payload = BrowserPickPayload(
            selector: "#cta",
            tagName: "button",
            attributes: [:],
            textPreview: "Go",
            boundingRect: CGRect(x: 0, y: 0, width: 100, height: 40),
            computedStyles: [:],
            consoleErrors: [],
            pageURL: "https://example.com/",
            logicalURL: "https://example.com/",
            host: localHost,
            pageTitle: "Example",
            pngData: Data([0x89, 0x50, 0x4E, 0x47])
        )

        let failAgent = PaneKey(localHost, 501)
        SessionManager.shared.panes[failAgent] = PaneInfo(json: [
            "id": 501,
            "alive": true,
            "agent": ["name": "Claude", "kind": "claude", "status": "Idle"],
        ])
        let okAgent = PaneKey(localHost, 502)
        SessionManager.shared.panes[okAgent] = PaneInfo(json: [
            "id": 502,
            "alive": true,
            "agent": ["name": "Claude", "kind": "claude", "status": "Idle"],
        ])

        var surfacedFailures: [(String, PaneKey)] = []
        mgr.onPickSendFailed = { msg, pane in
            surfacedFailures.append((msg, pane))
        }

        // Failure case: must NOT update controller.pairedPane or spec.pane, and must surface failure.
        mgr.sendAgentPrompt = { _, _, _, completion in
            completion(.failure(AgentStoreError(message: "daemon unreachable")))
        }
        mgr.confirmSendPickedElement(payload, editedNote: "Fix CTA", to: failAgent, from: ctrl)
        XCTAssertNil(ctrl.pairedPane)
        XCTAssertNil(mgr.specs[spec.id]?.pane)
        XCTAssertEqual(surfacedFailures.count, 1)
        XCTAssertEqual(surfacedFailures.first?.0, "daemon unreachable")
        XCTAssertEqual(surfacedFailures.first?.1, failAgent)

        // Success case: MUST update controller.pairedPane and spec.pane.
        mgr.sendAgentPrompt = { _, _, _, completion in
            completion(.success(.submitted))
        }
        mgr.confirmSendPickedElement(payload, editedNote: "Fix CTA", to: okAgent, from: ctrl)
        XCTAssertEqual(ctrl.pairedPane, okAgent)
        XCTAssertEqual(mgr.specs[spec.id]?.pane, okAgent.id)
        XCTAssertEqual(surfacedFailures.count, 1)
    }

    func testWaitForConditionCancelInvokesFailureCancelledSynchronously() throws {
        let port = try startHTTPServer { _, _ in
            ("200 OK", "text/html", "<html><body><div id='idle'>ok</div></body></html>")
        }
        let ctrl = BrowserPaneController(spec: BrowserSurfaceSpec(id: "wait-cancel", url: "http://127.0.0.1:\(port)/"))
        hostInWindow(ctrl)

        var outcome: Result<[String: Any], BrowserScriptError>?
        let cancel = ctrl.waitForCondition(
            selector: "#never",
            visible: false,
            text: nil,
            load: false,
            urlSubstring: nil,
            timeoutMs: 15_000
        ) { outcome = $0 }
        XCTAssertEqual(ctrl.activeWaitCancelCountForTesting, 1)
        cancel()
        XCTAssertEqual(ctrl.activeWaitCancelCountForTesting, 0)
        guard case .failure(.cancelled) = outcome else {
            return XCTFail("expected .failure(.cancelled), got \(String(describing: outcome))")
        }
    }

    func testAddressBarDisplaysSchemeStrippedSummaryWhenUnfocusedAndFullURLWhenFocused() throws {
        XCTAssertEqual(BrowserPaneController.displayURLSummary(for: "http://127.0.0.1:62175/"), "127.0.0.1:62175")
        XCTAssertEqual(BrowserPaneController.displayURLSummary(for: "http://127.0.0.1:62175/app?q=1"), "127.0.0.1:62175/app?q=1")
        XCTAssertEqual(BrowserPaneController.displayURLSummary(for: "https://example.com/"), "example.com")
        XCTAssertEqual(BrowserPaneController.displayURLSummary(for: "HTTPS://example.com/docs#top"), "example.com/docs#top")
        XCTAssertEqual(BrowserPaneController.displayURLSummary(for: "http://[::1]:8080/"), "[::1]:8080")

        let ctrl = BrowserPaneController(spec: BrowserSurfaceSpec(id: "addr-summary", url: "http://127.0.0.1:62175/"))
        hostInWindow(ctrl, size: NSSize(width: 360, height: 480))

        XCTAssertEqual(ctrl.addressFieldDisplayStringForTesting, "127.0.0.1:62175")
        XCTAssertEqual(ctrl.addressFieldLineBreakModeForTesting, .byTruncatingTail)

        ctrl.focusAddressBar()
        XCTAssertEqual(ctrl.addressFieldDisplayStringForTesting, "http://127.0.0.1:62175/")
        XCTAssertEqual(ctrl.addressFieldLineBreakModeForTesting, .byTruncatingHead)

        // Blurring/resigning back to webView restores the scheme-stripped tail-truncated summary.
        let win = try XCTUnwrap(ctrl.view.window)
        win.makeFirstResponder(ctrl.webView)
        XCTAssertEqual(ctrl.addressFieldDisplayStringForTesting, "127.0.0.1:62175")
        XCTAssertEqual(ctrl.addressFieldLineBreakModeForTesting, .byTruncatingTail)
    }

    func testHideAddressBarCollapsesToolbarExpandsWebViewAndFocusRevealsIt() throws {
        let spec = BrowserSurfaceSpec(
            id: "chromeless-1",
            url: "http://127.0.0.1:47821/view/benchmarks",
            hideAddressBar: true
        )
        let ctrl = BrowserPaneController(spec: spec)
        var visibilityEvents: [Bool] = []
        ctrl.onAddressBarVisibilityChanged = { visibilityEvents.append($0) }
        hostInWindow(ctrl, size: NSSize(width: 800, height: 600))

        XCTAssertTrue(ctrl.isAddressBarHidden)
        XCTAssertTrue(ctrl.isToolbarHiddenForTesting)
        XCTAssertEqual(ctrl.toolbarHeightForTesting, 0, accuracy: 0.5)
        XCTAssertEqual(ctrl.webViewFrameForTesting.height, 600, accuracy: 0.5)
        XCTAssertTrue(visibilityEvents.isEmpty)

        ctrl.setAddressBarHidden(false)
        ctrl.view.layoutSubtreeIfNeeded()
        XCTAssertFalse(ctrl.isAddressBarHidden)
        XCTAssertFalse(ctrl.isToolbarHiddenForTesting)
        XCTAssertEqual(ctrl.toolbarHeightForTesting, BrowserPaneController.toolbarHeight, accuracy: 0.5)
        XCTAssertEqual(
            ctrl.webViewFrameForTesting.height,
            600 - BrowserPaneController.toolbarHeight - 1,
            accuracy: 0.5
        )
        XCTAssertEqual(visibilityEvents, [false])

        ctrl.setAddressBarHidden(true)
        ctrl.view.layoutSubtreeIfNeeded()
        XCTAssertTrue(ctrl.isAddressBarHidden)
        XCTAssertTrue(ctrl.isToolbarHiddenForTesting)
        XCTAssertEqual(ctrl.webViewFrameForTesting.height, 600, accuracy: 0.5)
        XCTAssertEqual(visibilityEvents, [false, true])

        // Opening the console popover while hidden and sending a no-op hide request keeps the popover open.
        let win = try XCTUnwrap(ctrl.view.window)
        win.orderFront(nil)
        defer { win.orderOut(nil) }
        ctrl.toggleConsolePopover()
        XCTAssertTrue(ctrl.isConsolePopoverShownForTesting)
        ctrl.setAddressBarHidden(true)
        XCTAssertTrue(ctrl.isConsolePopoverShownForTesting)
        XCTAssertEqual(visibilityEvents, [false, true])
        ctrl.toggleConsolePopover()
        XCTAssertTrue(pumpRunLoop(timeout: 2) { !ctrl.isConsolePopoverShownForTesting })

        // Explicitly focusing the address bar reveals it and selects the full URL in the active field editor.
        ctrl.focusAddressBar()
        ctrl.view.layoutSubtreeIfNeeded()
        XCTAssertFalse(ctrl.isAddressBarHidden)
        XCTAssertFalse(ctrl.isToolbarHiddenForTesting)
        let expectedURL = "http://127.0.0.1:47821/view/benchmarks"
        XCTAssertEqual(ctrl.addressFieldDisplayStringForTesting, expectedURL)
        XCTAssertTrue(ctrl.isAddressFieldEditorFirstResponderForTesting)
        XCTAssertEqual(
            ctrl.addressFieldSelectedRangeForTesting,
            NSRange(location: 0, length: expectedURL.utf16.count)
        )
        XCTAssertEqual(visibilityEvents, [false, true, false])
    }
}

private final class LockedCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0
    var value: Int {
        lock.lock()
        defer { lock.unlock() }
        return count
    }
    func increment() -> Int {
        lock.lock()
        defer { lock.unlock() }
        count += 1
        return count
    }
}
