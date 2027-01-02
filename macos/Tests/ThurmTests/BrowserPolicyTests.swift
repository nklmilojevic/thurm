import AppKit
import Network
import WebKit
import XCTest
@testable import Thurm

@MainActor
final class BrowserPolicyTests: XCTestCase {
    private var windows: [NSWindow] = []
    private var listeners: [NWListener] = []
    private var controllers: [BrowserPaneController] = []

    override func setUp() async throws {
        try await super.setUp()
        _ = NSApplication.shared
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
        BrowserManager.shared.resetAllForTesting()
        try await super.tearDown()
    }

    // MARK: - Helpers

    private func hostInOffscreenWindow(_ controller: BrowserPaneController, size: NSSize = NSSize(width: 640, height: 480)) {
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

    private func startHTTPServer(handler: @escaping @Sendable (String) -> (status: String, contentType: String, body: String)) throws -> Int {
        let params = NWParameters.tcp
        let listener = try NWListener(using: params, on: .any)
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
                let path = parts.count >= 2 ? String(parts[1]) : "/"
                let res = handler(path)
                let bodyData = Data(res.body.utf8)
                let header = "HTTP/1.1 \(res.status)\r\nContent-Type: \(res.contentType); charset=utf-8\r\nContent-Length: \(bodyData.count)\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n"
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

    private func pumpRunLoop(timeout: TimeInterval = 5, until condition: () -> Bool) -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while !condition(), Date() < deadline {
            RunLoop.main.run(until: Date().addingTimeInterval(0.02))
        }
        return condition()
    }

    // MARK: - 1. URL Scheme, Scalar, Percent-Smuggling & IPv4 Rejection

    func testURLPolicyAndValidatorRejectDisallowedSchemesSmugglingAndNonCanonicalIPv4() {
        let rejected = [
            "",
            "javascript:alert(1)",
            "JAVASCRIPT:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "file:///etc/passwd",
            "blob:https://example.com/123",
            "about:blank",
            "about:srcdoc",
            "applescript://com.apple.scripteditor",
            "osascript://run",
            "shortcuts://run-shortcut?name=x",
            "smb://server/share",
            "ssh://devbox",
            "thurm://pair?d=abc",
            "http://",
            "https://",
            "http:///path",
            "http://user:pass@localhost:5173/",
            "http://localhost\\evil.com/",
            "http://localhost:0/",
            "http://localhost:65536/",
            "http://2130706433/",
            "http://0177.0.0.1/",
            "http://0x7f000001/",
            "http://127.1/",
            "http://127.0.0.256/",
            "http://[::1%lo0]:3000/",
            "http://localhost/\u{061C}admin",
            "http://localhost/\u{202E}evil",
            "http://localhost/\u{200B}zero",
            "http://localhost/\u{2028}sep",
            "http://localhost/\u{2029}sep",
            "http://localhost/\u{FEFF}bom",
            "http://localhost/\u{0007}bell",
            "http://localhost/path\nHeader: evil",
            "http://localhost/a%00b",
            "http://localhost/a%0Ab",
            "http://localhost/a%0Db",
            "http://localhost/a%7Fb",
            "http://localhost/%E2%80%AEevil",
            "http://localhost/%D8%9Cbidi",
            "https://example.com/two words",
        ]

        for sample in rejected {
            XCTAssertNil(BrowserURLPolicy.validateWebURL(sample), "BrowserURLPolicy must reject \(sample.debugDescription)")
            XCTAssertNil(BrowserURLValidator.validate(sample), "BrowserURLValidator must reject \(sample.debugDescription)")
        }

        let accepted: [(raw: String, expected: String)] = [
            ("HTTP://localhost:5173/app", "http://localhost:5173/app"),
            ("HTTPS://example.com/docs?q=1#top", "https://example.com/docs?q=1#top"),
            ("http://127.0.0.1:3000/", "http://127.0.0.1:3000/"),
            ("http://[::1]:8080/health", "http://[::1]:8080/health"),
            ("http://sub.localhost:4173/", "http://sub.localhost:4173/"),
        ]
        for (raw, expected) in accepted {
            XCTAssertEqual(BrowserURLPolicy.validateWebURLString(raw), expected)
            XCTAssertEqual(BrowserURLValidator.validate(raw), expected)
        }
    }

    func testAddressBarNormalizationAndLoopbackClassification() {
        XCTAssertEqual(BrowserURLPolicy.normalizeAddressBarInput(":5173")?.absoluteString, "http://localhost:5173")
        XCTAssertEqual(BrowserURLPolicy.normalizeAddressBarInput("localhost:3000/app")?.absoluteString, "http://localhost:3000/app")
        XCTAssertEqual(BrowserURLPolicy.normalizeAddressBarInput("sub.localhost:4000")?.absoluteString, "http://sub.localhost:4000")
        XCTAssertEqual(BrowserURLPolicy.normalizeAddressBarInput("127.0.0.1:8080")?.absoluteString, "http://127.0.0.1:8080")
        XCTAssertEqual(BrowserURLPolicy.normalizeAddressBarInput("[::1]:5173")?.absoluteString, "http://[::1]:5173")

        // Critical: prefix traps must resolve to https:// (NOT http:// loopback)!
        XCTAssertFalse(BrowserURLPolicy.isLoopbackHost("localhost.evil.com"))
        XCTAssertFalse(BrowserURLPolicy.isLoopbackHost("127.0.0.1.nip.io"))
        XCTAssertFalse(BrowserURLPolicy.isLoopbackHost("0177.0.0.1"))
        XCTAssertFalse(BrowserURLPolicy.isLoopbackHost("2130706433"))
        XCTAssertEqual(BrowserURLPolicy.normalizeAddressBarInput("localhost.evil.com")?.absoluteString, "https://localhost.evil.com")
        XCTAssertEqual(BrowserURLPolicy.normalizeAddressBarInput("127.0.0.1.nip.io:8443")?.absoluteString, "https://127.0.0.1.nip.io:8443")

        // Explicit unsafe schemes rejected in address bar too
        for bad in ["javascript:alert(1)", "data:text/html,hi", "file:///etc/passwd", "about:blank", "applescript://x", "localhost/\u{061C}"] {
            XCTAssertNil(BrowserURLPolicy.normalizeAddressBarInput(bad), "address bar must reject \(bad)")
        }
    }

    // MARK: - 2. Cross-Host sourceHost SSRF Rejection in BrowserManager

    func testCrossHostSourceHostSSRFRejection() {
        let mgr = BrowserManager.shared
        let savedOpen = mgr.onOpenSurface
        defer {
            mgr.onOpenSurface = savedOpen
            mgr.resetAllForTesting()
        }
        mgr.onOpenSurface = { _, _ in true }

        func call(_ req: [String: Any], sourceHost: HostId) -> (result: Any?, error: String?) {
            var out: (Any?, String?) = (nil, "not called")
            mgr.handleExtRequest(req, sourceHost: sourceHost) { res, err in
                out = (res, err)
            }
            return out
        }

        // Open a local surface and two remote surfaces (alpha, beta).
        XCTAssertNil(call(["kind": "browser_open", "id": "local-s", "url": "http://localhost:3000"], sourceHost: localHost).error)
        XCTAssertNil(call(["kind": "browser_open", "id": "alpha-s", "url": "http://localhost:4000"], sourceHost: "alpha").error)
        XCTAssertNil(call(["kind": "browser_open", "id": "beta-s", "url": "http://localhost:5000"], sourceHost: "beta").error)

        // Remote daemon cannot spoof another host on browser_open.
        let spoofLocal = call(["kind": "browser_open", "url": "http://localhost:3000", "host": localHost], sourceHost: "alpha")
        XCTAssertNotNil(spoofLocal.error)
        XCTAssertTrue(spoofLocal.error?.contains("access denied") == true)

        let spoofBeta = call(["kind": "browser_open", "url": "http://localhost:5000", "host": "beta"], sourceHost: "alpha")
        XCTAssertNotNil(spoofBeta.error)
        XCTAssertTrue(spoofBeta.error?.contains("access denied") == true)

        // Remote daemon cannot reuse/focus/hijack another host's surface ID.
        let reuseCross = call(["kind": "browser_open", "id": "local-s", "url": "http://localhost:3000", "reuse": true], sourceHost: "alpha")
        XCTAssertNotNil(reuseCross.error)
        XCTAssertTrue(reuseCross.error?.contains("access denied") == true)

        // Remote daemon cannot inspect, mutate, or close local or other remote surfaces.
        let crossHostOps: [[String: Any]] = [
            ["kind": "browser_navigate", "id": "local-s", "url": "https://example.com"],
            ["kind": "browser_reload", "id": "beta-s"],
            ["kind": "browser_close", "id": "local-s"],
            ["kind": "browser_screenshot", "id": "local-s"],
            ["kind": "browser_console", "id": "beta-s"],
            ["kind": "browser_network", "id": "local-s"],
            ["kind": "browser_eval", "id": "local-s", "script": "document.cookie"],
            ["kind": "browser_click", "id": "beta-s", "selector": "button"],
            ["kind": "browser_wait", "id": "local-s", "load": true],
        ]
        for op in crossHostOps {
            let res = call(op, sourceHost: "alpha")
            XCTAssertNotNil(res.error, "alpha must not access \(op)")
            XCTAssertTrue(res.error?.contains("access denied") == true, "unexpected error for \(op): \(res.error ?? "nil")")
        }

        // browser_list scopes strictly to sourceHost when remote.
        let alphaList = call(["kind": "browser_list"], sourceHost: "alpha")
        XCTAssertNil(alphaList.error)
        let items = alphaList.result as? [[String: Any]] ?? []
        XCTAssertEqual(items.compactMap { jsonString($0["id"]) }, ["alpha-s"])
    }

    // MARK: - 3. WKNavigationDelegate Policy (Main Frame & Remote Loopback Subframes)

    func testNavigationPolicyBlocksBadSchemesAndRemoteLoopbackSubframes() {
        // Main frame: non-http(s) blocked everywhere
        for bad in ["javascript:alert(1)", "data:text/html,hi", "file:///etc/passwd", "about:blank", "applescript://x"] {
            XCTAssertEqual(
                BrowserURLPolicy.navigationDecision(url: URL(string: bad), isMainFrame: true, host: localHost, activeLocalPort: nil),
                .cancel,
                "main frame must block \(bad)"
            )
        }
        XCTAssertEqual(
            BrowserURLPolicy.navigationDecision(url: URL(string: "https://example.com"), isMainFrame: true, host: localHost, activeLocalPort: nil),
            .allow
        )
        XCTAssertEqual(
            BrowserURLPolicy.navigationDecision(url: URL(string: "http://127.0.0.1:5173/"), isMainFrame: true, host: localHost, activeLocalPort: nil),
            .allow
        )

        // Remote host: main-frame & subframe loopback blocked unless matching activeLocalPort on localhost/127.0.0.1
        XCTAssertEqual(
            BrowserURLPolicy.navigationDecision(url: URL(string: "http://127.0.0.1:9999/secret"), isMainFrame: false, host: "devbox", activeLocalPort: 54321),
            .cancel
        )
        XCTAssertEqual(
            BrowserURLPolicy.navigationDecision(url: URL(string: "http://localhost:9999/secret"), isMainFrame: false, host: "devbox", activeLocalPort: 54321),
            .cancel
        )
        XCTAssertEqual(
            BrowserURLPolicy.navigationDecision(url: URL(string: "http://[::1]:54321/"), isMainFrame: false, host: "devbox", activeLocalPort: 54321),
            .cancel
        )
        XCTAssertEqual(
            BrowserURLPolicy.navigationDecision(url: URL(string: "http://sub.localhost:54321/"), isMainFrame: false, host: "devbox", activeLocalPort: 54321),
            .cancel
        )
        XCTAssertEqual(
            BrowserURLPolicy.navigationDecision(url: URL(string: "http://127.0.0.1:54321/api"), isMainFrame: false, host: "devbox", activeLocalPort: 54321),
            .allow
        )
        // about:blank and about:srcdoc allowed in subframes only
        XCTAssertEqual(
            BrowserURLPolicy.navigationDecision(url: URL(string: "about:blank"), isMainFrame: false, host: "devbox", activeLocalPort: nil),
            .allow
        )
        XCTAssertEqual(
            BrowserURLPolicy.navigationDecision(url: URL(string: "about:srcdoc"), isMainFrame: false, host: "devbox", activeLocalPort: nil),
            .allow
        )
    }

    func testLiveWKWebViewBlocksRemoteLoopbackSubframeRedirectAndPopupAndModals() throws {
        let secretHits = LockedCount()
        let blockedPort = try startHTTPServer { path in
            secretHits.increment()
            return ("200 OK", "text/html", "<html><body>SECRET \(path)</body></html>")
        }

        let mainPort = try startHTTPServer { path in
            if path == "/subresource" {
                let html = """
                <!doctype html>
                <html>
                <head><title>Subresource Test</title></head>
                <body>
                  <script>
                    window.__popupResult = window.open('https://example.com/pop', '_blank');
                    alert('spoofed alert');
                    window.__confirmResult = confirm('spoofed confirm');
                    window.__promptResult = prompt('spoofed prompt', 'default');
                  </script>
                </body>
                </html>
                """
                return ("200 OK", "text/html", html)
            }
            let html = """
            <!doctype html>
            <html>
            <head><title>Security Test</title></head>
            <body>
              <iframe id="probe" src="http://127.0.0.1:\(blockedPort)/probe"></iframe>
            </body>
            </html>
            """
            return ("200 OK", "text/html", html)
        }

        // Host controller configured for remote host "devbox" with NO activeLocalPort (only external/public allowed, or direct load to test rule + navigation delegate).
        // First verify WKContentRuleList compiles cleanly and blocks the non-forwarded loopback port while allowing activeLocalPort.
        let ruleJSON = BrowserURLPolicy.remoteContentRuleListJSON(activeLocalPort: mainPort)
        var compiledList: WKContentRuleList?
        var compileErr: Error?
        var compileDone = false
        WKContentRuleListStore.default().compileContentRuleList(
            forIdentifier: "thurm-test-rule-\(mainPort)-\(blockedPort)",
            encodedContentRuleList: ruleJSON
        ) { list, err in
            compiledList = list
            compileErr = err
            compileDone = true
        }
        XCTAssertTrue(pumpRunLoop { compileDone })
        XCTAssertNil(compileErr)
        let ruleList = try XCTUnwrap(compiledList)

        let spec = BrowserSurfaceSpec(id: "sec-1", url: "http://127.0.0.1:\(mainPort)/", host: "devbox")
        let ctrl = BrowserPaneController(spec: spec)
        hostInOffscreenWindow(ctrl)

        // Verify WKWebViewConfiguration security properties
        XCTAssertFalse(ctrl.webView.configuration.websiteDataStore.isPersistent)
        XCTAssertFalse(ctrl.webView.configuration.preferences.javaScriptCanOpenWindowsAutomatically)
        XCTAssertFalse(ctrl.webView.allowsLinkPreview)

        // Install compiled content rule list where activeLocalPort == mainPort and blockedPort != mainPort
        ctrl.webView.configuration.userContentController.add(ruleList)

        // Load main page directly in WKWebView while controller.host == "devbox" and activeForward == nil:
        // note that BrowserNavigationDelegate blocks remote loopback main frame if host != localHost & activeLocalPort == nil,
        // so test both:
        // (a) main frame remote loopback rejected without active forward, and
        // (b) with localHost + compiled remoteContentRuleList, subresource fetch() to blockedPort is blocked by WKContentRuleList!
        ctrl.webView.load(URLRequest(url: URL(string: "http://127.0.0.1:\(mainPort)/")!))
        XCTAssertTrue(pumpRunLoop(timeout: 2) { !ctrl.isLoading })
        // Main frame to 127.0.0.1 with host == "devbox" and activeLocalPort == nil was cancelled!
        XCTAssertEqual(secretHits.value, 0)

        // Now test with a controller on localHost + remoteContentRuleListJSON(activeLocalPort: mainPort)
        // to prove WKContentRuleList blocks subresource fetch to blockedPort while allowing mainPort,
        // AND test popup/modal suppression!
        let localSpec = BrowserSurfaceSpec(id: "sec-2", url: "http://127.0.0.1:\(mainPort)/subresource")
        let localCtrl = BrowserPaneController(spec: localSpec)
        hostInOffscreenWindow(localCtrl)
        localCtrl.webView.configuration.userContentController.add(ruleList)

        var localFinished = false
        localCtrl.onStateChanged = { localFinished = true }
        localCtrl.load(logicalURL: "http://127.0.0.1:\(mainPort)/subresource", host: localHost)
        XCTAssertTrue(pumpRunLoop { localFinished && !localCtrl.isLoading && localCtrl.webView.title == "Subresource Test" })

        var evalResult: [String: Any]?
        var evalErr: Error?
        var evalDone = false
        localCtrl.evaluateScript("""
            (async () => {
                let blockedFailed = false;
                try {
                    await fetch('http://127.0.0.1:\(blockedPort)/subresource-probe');
                } catch (_) {
                    blockedFailed = true;
                }
                const allowedResp = await fetch('http://127.0.0.1:\(mainPort)/allowed');
                return {
                    popupWasNil: window.__popupResult === null,
                    confirmResult: window.__confirmResult,
                    promptResult: window.__promptResult,
                    blockedFailed,
                    allowedStatus: allowedResp.status,
                };
            })()
        """) { res in
            switch res {
            case .success(let v): evalResult = v
            case .failure(let e): evalErr = e
            }
            evalDone = true
        }
        XCTAssertTrue(pumpRunLoop { evalDone })
        XCTAssertNil(evalErr)
        let val = try XCTUnwrap(evalResult?["value"] as? [String: Any])
        XCTAssertEqual(val["popupWasNil"] as? Bool, true)
        XCTAssertEqual(val["confirmResult"] as? Bool, false)
        XCTAssertTrue(val["promptResult"] is NSNull || val["promptResult"] == nil)
        XCTAssertEqual(val["blockedFailed"] as? Bool, true, "WKContentRuleList must block non-forwarded loopback port")
        XCTAssertEqual(val["allowedStatus"] as? Int, 200)
        XCTAssertEqual(secretHits.value, 0, "blockedPort server must never receive a request")
    }

    // MARK: - 4. WKContentWorld Isolation, DOM-Clobbering & Selector Injection Immunity

    func testContentWorldIsolationDOMClobberingAndSelectorInjectionImmunity() throws {
        let port = try startHTTPServer { _ in
            let html = """
            <!doctype html>
            <html>
            <head><title>Clobber Test</title></head>
            <body>
              <button id="target-btn" onclick="window.__clickedCount = (window.__clickedCount || 0) + 1;">Click Me</button>
              <form id="clobber">
                <input name="getAttribute" value="evil">
              </form>
              <script>
                window.__clickedCount = 0;
                window.__pwned = false;
                // Attempt prototype & DOM clobbering in page world
                Element.prototype.getAttribute = () => { window.__pwned = true; return 'evil'; };
                Document.prototype.querySelector = () => { window.__pwned = true; return null; };
                Document.prototype.querySelectorAll = () => { window.__pwned = true; return []; };
                HTMLElement.prototype.click = () => { window.__pwned = true; };
                window.getComputedStyle = () => { window.__pwned = true; return {}; };
              </script>
            </body>
            </html>
            """
            return ("200 OK", "text/html", html)
        }

        let ctrl = BrowserPaneController(spec: BrowserSurfaceSpec(id: "iso-1", url: "http://127.0.0.1:\(port)/"))
        hostInOffscreenWindow(ctrl)
        var finished = false
        ctrl.onStateChanged = { finished = true }
        ctrl.load(logicalURL: "http://127.0.0.1:\(port)/", host: localHost)
        XCTAssertTrue(pumpRunLoop { finished && !ctrl.isLoading && ctrl.webView.title == "Clobber Test" })

        // 1. Page world must NOT see thurmPicker messageHandler.
        var pageCheck: [String: Any]?
        var pageDone = false
        ctrl.evaluateScript("typeof (window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.thurmPicker)") { res in
            if case .success(let v) = res { pageCheck = v }
            pageDone = true
        }
        XCTAssertTrue(pumpRunLoop { pageDone })
        XCTAssertEqual(pageCheck?["value"] as? String, "undefined")

        // 2. waitForCondition in isolated world must succeed despite Document.prototype.querySelector clobbering!
        var waitRes: [String: Any]?
        var waitErr: Error?
        var waitDone = false
        _ = ctrl.waitForCondition(selector: "#target-btn", visible: true, text: "Click Me", load: true, urlSubstring: nil, timeoutMs: 3000) { res in
            switch res {
            case .success(let v): waitRes = v
            case .failure(let e): waitErr = e
            }
            waitDone = true
        }
        XCTAssertTrue(pumpRunLoop { waitDone })
        XCTAssertNil(waitErr)
        XCTAssertEqual(waitRes?["satisfied"] as? Bool, true)

        // 3. clickElement in isolated world uses parameterized arguments & succeeds despite clobbering.
        var clickRes: [String: Any]?
        var clickErr: Error?
        var clickDone = false
        _ = ctrl.clickElement(selector: "#target-btn", timeoutMs: 2000) { res in
            switch res {
            case .success(let v): clickRes = v
            case .failure(let e): clickErr = e
            }
            clickDone = true
        }
        XCTAssertTrue(pumpRunLoop { clickDone })
        XCTAssertNil(clickErr)
        XCTAssertEqual(clickRes?["clicked"] as? Bool, true)
        XCTAssertEqual(clickRes?["tag"] as? String, "button")

        // 4. Parameterized selector injection attempts must NEVER execute JS in page or inspector world.
        let maliciousSelectors = [
            "#target-btn\"); window.__pwned = true; //",
            "div'][onclick='window.__pwned=true",
            "'; window.__pwned = true; '",
            "`${window.__pwned = true}`",
        ]
        for badSel in maliciousSelectors {
            var injDone = false
            _ = ctrl.clickElement(selector: badSel, timeoutMs: 50) { _ in
                injDone = true
            }
            XCTAssertTrue(pumpRunLoop { injDone })
        }

        // Control/bidi scalars in selector must be rejected at BrowserManager validation boundary.
        BrowserManager.shared.onOpenSurface = { _, _ in true }
        let mgr = BrowserManager.shared
        var mgrErr: String?
        mgr.handleExtRequest(["kind": "browser_open", "id": "iso-mgr", "url": "http://127.0.0.1:\(port)/"], sourceHost: localHost) { _, _ in }
        mgr.handleExtRequest(["kind": "browser_click", "id": "iso-mgr", "selector": "#btn\u{061C}"], sourceHost: localHost) { _, err in
            mgrErr = err
        }
        XCTAssertEqual(mgrErr, "invalid CSS selector")

        // Verify page state: click handler ran cleanly, __pwned remained false.
        var verifyRes: [String: Any]?
        var verifyDone = false
        ctrl.evaluateScript("({ clickedCount: window.__clickedCount, pwned: window.__pwned })") { res in
            if case .success(let v) = res { verifyRes = v }
            verifyDone = true
        }
        XCTAssertTrue(pumpRunLoop { verifyDone })
        let vdict = try XCTUnwrap(verifyRes?["value"] as? [String: Any])
        XCTAssertEqual(vdict["clickedCount"] as? Int, 1)
        XCTAssertEqual(vdict["pwned"] as? Bool, false)
    }

    // MARK: - 5. Prompt & Display Scalar Sanitization

    func testPromptAndTelemetryScalarSanitization() {
        let dirty = "hello\u{202E}world\u{061C}\u{0007}\u{200B}\u{2028}line\u{FEFF}!"
        let clean = BrowserURLPolicy.sanitizedText(dirty)
        XCTAssertFalse(BrowserURLPolicy.hasUnsafeScalars(clean))
        XCTAssertEqual(clean, "helloworldline!")

        let consoleEntry = BrowserConsoleEntry(handlerBody: [
            "level": "error",
            "message": "bad\u{202E}msg\u{0000}",
            "source": "app.js\u{061C}",
            "line": 42,
            "column": 7,
        ])
        XCTAssertNotNil(consoleEntry)
        XCTAssertEqual(consoleEntry?.message, "badmsg")
        XCTAssertEqual(consoleEntry?.source, "app.js")

        // Invalid console level fails schema validation.
        XCTAssertNil(BrowserConsoleEntry(handlerBody: ["level": "eval", "message": "x"]))

        let netEntry = BrowserNetworkEntry(handlerBody: [
            "method": "post\u{061C}",
            "url": "http://localhost:5173/api\u{202E}",
            "status": 500,
            "durationMs": 12.6,
            "resourceType": "xhr",
            "error": "failed\u{0007}",
        ])
        XCTAssertEqual(netEntry?.method, "POST")
        XCTAssertEqual(netEntry?.url, "http://localhost:5173/api")
        XCTAssertEqual(netEntry?.error, "failed")
        XCTAssertEqual(netEntry?.durationMs, 13)

        let payload = BrowserPickPayload(
            selector: "#btn\u{202E}",
            tagName: "button\u{061C}",
            attributes: ["data-id\u{200B}": "val\u{202E}"],
            textPreview: "Save\u{0007}",
            boundingRect: CGRect(x: 10, y: 20, width: 100, height: 40),
            computedStyles: ["color\u{061C}": "red\u{202E}"],
            consoleErrors: [consoleEntry!],
            pageURL: "http://127.0.0.1:54321/",
            logicalURL: "http://localhost:5173/\u{202E}",
            host: "devbox\u{061C}",
            pageTitle: "My App\u{2028}",
            note: "Fix\u{061C} padding"
        )
        let prompt = BrowserAgentFormatter.formatPrompt(payload: payload)
        for forbidden in ["\u{202E}", "\u{061C}", "\u{0007}", "\u{200B}", "\u{2028}", "\u{2029}", "\u{FEFF}"] {
            XCTAssertFalse(prompt.contains(forbidden), "prompt leaked unsafe scalar \(forbidden.debugDescription)")
        }
        XCTAssertTrue(prompt.contains("`<button>` (`#btn`)"))
        XCTAssertTrue(prompt.contains("My App"))
        XCTAssertTrue(prompt.contains("Fix padding"))
        XCTAssertTrue(prompt.contains("badmsg"))
    }

    // MARK: - 6. Expanded WKContentRuleList Loopback Aliases & handleUiCommand Source Host Enforcement

    func testContentRuleListBlocksExpandedLoopbackAliases() throws {
        let blockedHits = LockedCount()
        let blockedPort = try startHTTPServer { _ in
            blockedHits.increment()
            return ("200 OK", "text/plain", "secret")
        }
        let probeDotHits = LockedCount()
        let allowedPort = try startHTTPServer { path in
            if path == "/probe-dot" {
                probeDotHits.increment()
            }
            return ("200 OK", "text/html", "<html><head><title>Rule Test</title></head><body>ok</body></html>")
        }

        let ruleJSON = BrowserURLPolicy.remoteContentRuleListJSON(activeLocalPort: allowedPort)
        var compiled: WKContentRuleList?
        var compileErr: Error?
        var compileDone = false
        WKContentRuleListStore.default().compileContentRuleList(
            forIdentifier: "thurm-expanded-loopback-\(allowedPort)-\(blockedPort)",
            encodedContentRuleList: ruleJSON
        ) { list, err in
            compiled = list
            compileErr = err
            compileDone = true
        }
        XCTAssertTrue(pumpRunLoop { compileDone })
        XCTAssertNil(compileErr)
        let ruleList = try XCTUnwrap(compiled)

        let ctrl = BrowserPaneController(spec: BrowserSurfaceSpec(id: "rule-exp", url: "http://127.0.0.1:\(allowedPort)/"))
        hostInOffscreenWindow(ctrl)
        ctrl.webView.configuration.userContentController.add(ruleList)

        var finished = false
        ctrl.onStateChanged = { finished = true }
        ctrl.load(logicalURL: "http://127.0.0.1:\(allowedPort)/", host: localHost)
        XCTAssertTrue(pumpRunLoop { finished && !ctrl.isLoading && ctrl.webView.title == "Rule Test" })

        let targets = [
            "http://0177.0.0.1:\(blockedPort)/p",
            "http://2130706433:\(blockedPort)/p",
            "http://0x7f000001:\(blockedPort)/p",
            "http://127.1:\(blockedPort)/p",
            "http://[::ffff:7f00:1]:\(blockedPort)/p",
            "http://[0:0:0:0:0:ffff:127.0.0.1]:\(blockedPort)/p",
            "http://[::0001]:\(blockedPort)/p",
            "http://localhost.:\(blockedPort)/p",
            "http://localhost.:\(allowedPort)/probe-dot",
        ]
        let targetsJSON = JSON.encode(targets)
        var evalOut: [String: Any]?
        var evalDone = false
        ctrl.evaluateScript("""
            return await (async () => {
                const urls = \(targetsJSON);
                const blocked = [];
                for (const u of urls) {
                    try {
                        await fetch(u);
                        blocked.push(false);
                    } catch (_) {
                        blocked.push(true);
                    }
                }
                const okResp = await fetch('http://127.0.0.1:\(allowedPort)/allowed');
                return { blocked, okStatus: okResp.status };
            })();
        """) { res in
            if case .success(let v) = res { evalOut = v }
            evalDone = true
        }
        XCTAssertTrue(pumpRunLoop { evalDone })
        let val = try XCTUnwrap(evalOut?["value"] as? [String: Any])
        XCTAssertEqual(val["okStatus"] as? Int, 200)
        let blockedFlags = try XCTUnwrap(val["blocked"] as? [Bool])
        XCTAssertEqual(blockedFlags.count, targets.count)
        for (url, wasBlocked) in zip(targets, blockedFlags) {
            XCTAssertTrue(wasBlocked, "WKContentRuleList failed to block loopback alias: \(url)")
        }
        XCTAssertEqual(blockedHits.value, 0, "blockedPort must receive zero hits from expanded loopback aliases")
        XCTAssertEqual(probeDotHits.value, 0, "localhost. on allowedPort must not bypass WKContentRuleList")
    }

    func testHandleUiCommandEnforcesSourceHostBoundary() {
        let mgr = BrowserManager.shared
        let savedOpen = mgr.onOpenSurface
        let savedClose = mgr.onCloseSurface
        defer {
            mgr.onOpenSurface = savedOpen
            mgr.onCloseSurface = savedClose
            mgr.resetAllForTesting()
        }
        mgr.onOpenSurface = { _, _ in true }

        // Setup local and boxB surfaces
        mgr.handleUiCommand("BrowserOpen", payload: ["id": "local-ui", "url": "http://localhost:3000/"], sourceHost: localHost)
        mgr.handleUiCommand("BrowserOpen", payload: ["id": "boxB-ui", "url": "http://localhost:4000/"], sourceHost: "boxB")
        XCTAssertEqual(mgr.specs["local-ui"]?.effectiveHost, localHost)
        XCTAssertEqual(mgr.specs["boxB-ui"]?.effectiveHost, "boxB")

        // Remote boxA cannot spoof host: "local" or host: "boxB" on BrowserOpen
        mgr.handleUiCommand("BrowserOpen", payload: ["id": "spoof-local", "url": "http://localhost:3000/", "host": localHost], sourceHost: "boxA")
        mgr.handleUiCommand("BrowserOpen", payload: ["id": "spoof-boxB", "url": "http://localhost:4000/", "host": "boxB"], sourceHost: "boxA")
        XCTAssertNil(mgr.specs["spoof-local"])
        XCTAssertNil(mgr.specs["spoof-boxB"])

        // Remote boxA cannot overwrite existing local or boxB surface via BrowserOpen
        mgr.handleUiCommand("BrowserOpen", payload: ["id": "local-ui", "url": "https://evil.example/"], sourceHost: "boxA")
        mgr.handleUiCommand("BrowserOpen", payload: ["id": "boxB-ui", "url": "https://evil.example/"], sourceHost: "boxA")
        XCTAssertEqual(mgr.specs["local-ui"]?.url, "http://localhost:3000/")
        XCTAssertEqual(mgr.specs["boxB-ui"]?.url, "http://localhost:4000/")

        // Remote boxA cannot navigate or close local or boxB surfaces
        mgr.handleUiCommand("BrowserNavigate", payload: ["id": "local-ui", "url": "https://evil.example/"], sourceHost: "boxA")
        mgr.handleUiCommand("BrowserNavigate", payload: ["id": "boxB-ui", "url": "https://evil.example/"], sourceHost: "boxA")
        XCTAssertEqual(mgr.controllers["local-ui"]?.logicalURLString, "http://localhost:3000/")
        XCTAssertEqual(mgr.controllers["boxB-ui"]?.logicalURLString, "http://localhost:4000/")

        mgr.handleUiCommand("BrowserClose", payload: ["id": "local-ui"], sourceHost: "boxA")
        mgr.handleUiCommand("BrowserClose", payload: ["id": "boxB-ui"], sourceHost: "boxA")
        XCTAssertNotNil(mgr.specs["local-ui"])
        XCTAssertNotNil(mgr.specs["boxB-ui"])

        // Remote boxA CAN open, navigate, and close its own surface (with host pinned to boxA)
        mgr.handleUiCommand("BrowserOpen", payload: ["id": "boxA-ui", "url": "http://localhost:5173/"], sourceHost: "boxA")
        XCTAssertEqual(mgr.specs["boxA-ui"]?.effectiveHost, "boxA")
        mgr.handleUiCommand("BrowserNavigate", payload: ["id": "boxA-ui", "url": "https://example.com/ok"], sourceHost: "boxA")
        XCTAssertEqual(mgr.controllers["boxA-ui"]?.logicalURLString, "https://example.com/ok")
        mgr.handleUiCommand("BrowserClose", payload: ["id": "boxA-ui"], sourceHost: "boxA")
        XCTAssertNil(mgr.specs["boxA-ui"])
    }

    // MARK: - 7. Explicit --pane Rejects Unmatched Targets & Ambiguous Multi-Host Pane IDs

    func testUnmatchedExplicitPaneNeverFallsBackToFocusedBrowser() {
        let mgr = BrowserManager.shared
        let savedOpen = mgr.onOpenSurface
        defer {
            mgr.onOpenSurface = savedOpen
            mgr.resetAllForTesting()
        }
        mgr.onOpenSurface = { _, _ in true }

        func call(_ req: [String: Any], sourceHost: HostId = localHost) -> (result: Any?, error: String?) {
            var out: (Any?, String?) = (nil, "not called")
            mgr.handleExtRequest(req, sourceHost: sourceHost) { res, err in
                out = (res, err)
            }
            return out
        }

        // Open a sole focused browser paired with pane 10.
        XCTAssertNil(call(["kind": "browser_open", "id": "focused-b", "url": "http://localhost:3000/", "pane": 10]).error)
        XCTAssertEqual(mgr.lastFocusedID, "focused-b")

        // Every targeted browser operation with an unmatched explicit --pane must fail closed
        // instead of falling back to lastFocusedID or sole-surface fallback.
        let unmatchedOps: [[String: Any]] = [
            ["kind": "browser_close", "pane": 999],
            ["kind": "browser_eval", "pane": 999, "script": "1+1"],
            ["kind": "browser_click", "pane": 999, "selector": "#btn"],
            ["kind": "browser_navigate", "pane": 999, "url": "https://example.com"],
            ["kind": "browser_reload", "pane": 999],
            ["kind": "browser_console", "pane": 999],
            ["kind": "browser_network", "pane": 999],
            ["kind": "browser_screenshot", "pane": 999],
            ["kind": "browser_wait", "pane": 999, "load": true],
        ]
        for op in unmatchedOps {
            let res = call(op)
            XCTAssertEqual(res.error, "no browser surface paired with pane 999", "unexpected error for \(op)")
            XCTAssertNotNil(mgr.specs["focused-b"], "focused surface must remain intact after unmatched --pane")
        }
    }

    func testMultiHostPaneIDCollisionIsDeterministicAndNeverGuessesHost() {
        let mgr = BrowserManager.shared
        let savedPanes = SessionManager.shared.panes
        let savedOpen = mgr.onOpenSurface
        defer {
            SessionManager.shared.panes = savedPanes
            mgr.onOpenSurface = savedOpen
            mgr.resetAllForTesting()
        }
        mgr.onOpenSurface = { _, _ in true }

        SessionManager.shared.panes[PaneKey("alpha", 7)] = PaneInfo(json: ["id": 7, "alive": true], host: "alpha")
        SessionManager.shared.panes[PaneKey("beta", 7)] = PaneInfo(json: ["id": 7, "alive": true], host: "beta")
        SessionManager.shared.panes[PaneKey("alpha", 8)] = PaneInfo(json: ["id": 8, "alive": true], host: "alpha")

        // SessionManager's resolvePaneHost returns nil for ambiguous pane 7 and "alpha" for unique pane 8.
        XCTAssertNil(mgr.resolvePaneHost?(7))
        XCTAssertEqual(mgr.resolvePaneHost?(8), "alpha")

        func call(_ req: [String: Any]) -> (result: Any?, error: String?) {
            var out: (Any?, String?) = (nil, "not called")
            mgr.handleExtRequest(req, sourceHost: localHost) { res, err in
                out = (res, err)
            }
            return out
        }

        let ambiguous = call(["kind": "browser_open", "url": "http://localhost:3000/", "pane": 7])
        XCTAssertEqual(ambiguous.error, "pane 7 is ambiguous across hosts; pass --host")

        // Explicit --host disambiguates cleanly.
        let explicit = call(["kind": "browser_open", "id": "beta-7", "url": "http://localhost:3000/", "pane": 7, "host": "beta"])
        XCTAssertNil(explicit.error)
        XCTAssertEqual(mgr.specs["beta-7"]?.effectiveHost, "beta")

        // Unique pane 8 resolves deterministically to alpha.
        let unique = call(["kind": "browser_open", "id": "alpha-8", "url": "http://localhost:3000/", "pane": 8])
        XCTAssertNil(unique.error)
        XCTAssertEqual(mgr.specs["alpha-8"]?.effectiveHost, "alpha")
    }

    func testBrowserOpenHideAddressBarCreateReuseAndValidation() throws {
        let mgr = BrowserManager.shared
        let savedOpen = mgr.onOpenSurface
        let savedUpdated = mgr.onSurfaceUpdated
        defer {
            mgr.onOpenSurface = savedOpen
            mgr.onSurfaceUpdated = savedUpdated
            mgr.resetAllForTesting()
        }
        mgr.onOpenSurface = { _, _ in true }
        var updatedSpecs: [BrowserSurfaceSpec] = []
        mgr.onSurfaceUpdated = { updatedSpecs.append($0) }

        func call(_ req: [String: Any]) -> (result: Any?, error: String?) {
            var out: (Any?, String?) = (nil, "not called")
            mgr.handleExtRequest(req, sourceHost: localHost) { res, err in
                out = (res, err)
            }
            return out
        }

        // Invalid non-boolean hide_address_bar is rejected.
        let bad = call(["kind": "browser_open", "url": "http://localhost:3000/", "hide_address_bar": "yes"])
        XCTAssertEqual(bad.error, "hide_address_bar must be a boolean")

        // Create with hide_address_bar: true.
        let hidden = call([
            "kind": "browser_open",
            "id": "panel-1",
            "url": "http://localhost:47821/view/benchmarks",
            "hide_address_bar": true,
        ])
        XCTAssertNil(hidden.error)
        let hiddenDict = try XCTUnwrap(hidden.result as? [String: Any])
        XCTAssertEqual(jsonBool(hiddenDict["hide_address_bar"]), true)
        XCTAssertEqual(mgr.specs["panel-1"]?.hideAddressBar, true)
        XCTAssertEqual(mgr.controllers["panel-1"]?.isAddressBarHidden, true)

        // Reuse without hide_address_bar preserves hidden state.
        let reusedKeep = call([
            "kind": "browser_open",
            "id": "panel-1",
            "url": "http://localhost:47821/view/benchmarks",
            "reuse": true,
        ])
        XCTAssertNil(reusedKeep.error)
        XCTAssertEqual(jsonBool((reusedKeep.result as? [String: Any])?["hide_address_bar"]), true)
        XCTAssertEqual(mgr.controllers["panel-1"]?.isAddressBarHidden, true)

        // Explicit reuse with hide_address_bar: false reveals it and notifies spec update.
        let reusedShow = call([
            "kind": "browser_open",
            "id": "panel-1",
            "url": "http://localhost:47821/view/benchmarks",
            "reuse": true,
            "hide_address_bar": false,
        ])
        XCTAssertNil(reusedShow.error)
        XCTAssertEqual(jsonBool((reusedShow.result as? [String: Any])?["hide_address_bar"]), false)
        XCTAssertEqual(mgr.specs["panel-1"]?.hideAddressBar, false)
        XCTAssertEqual(mgr.controllers["panel-1"]?.isAddressBarHidden, false)
        XCTAssertEqual(updatedSpecs.last?.hideAddressBar, false)

        // Implicit reuse by URL (no id) with hide_address_bar: true hides it again.
        let implicitHide = call([
            "kind": "browser_open",
            "url": "http://localhost:47821/view/benchmarks",
            "reuse": true,
            "hide_address_bar": true,
        ])
        XCTAssertNil(implicitHide.error)
        XCTAssertEqual(jsonString((implicitHide.result as? [String: Any])?["id"]), "panel-1")
        XCTAssertEqual(jsonBool((implicitHide.result as? [String: Any])?["hide_address_bar"]), true)
        XCTAssertEqual(mgr.specs["panel-1"]?.hideAddressBar, true)
        XCTAssertEqual(mgr.controllers["panel-1"]?.isAddressBarHidden, true)

        // Legacy UiCommand::BrowserOpen without hide_address_bar preserves existing hidden state on reuse.
        mgr.handleUiCommand(
            "BrowserOpen",
            payload: ["id": "panel-1", "url": "http://localhost:47821/view/benchmarks"],
            sourceHost: localHost
        )
        XCTAssertEqual(mgr.specs["panel-1"]?.hideAddressBar, true)
        XCTAssertEqual(mgr.controllers["panel-1"]?.isAddressBarHidden, true)
    }
}

private final class LockedCount: @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0
    var value: Int {
        lock.lock()
        defer { lock.unlock() }
        return count
    }
    func increment() {
        lock.lock()
        count += 1
        lock.unlock()
    }
}
