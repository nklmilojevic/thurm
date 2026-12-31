import AppKit
import QuartzCore

extension TerminalView {
    /// Matches `TermMode::REPORT_EVENT_TYPES` (`1 << 19`) in `thurm-term`.
    private static let kittyReportEventTypesMode: UInt32 = 1 << 19

    static func shouldForwardKeyRelease(modes: UInt32, hasCommand: Bool, hasMarkedText: Bool) -> Bool {
        !hasCommand && !hasMarkedText && (modes & kittyReportEventTypesMode) != 0
    }

    @discardableResult
    func flushPendingFallbackTab() -> Bool {
        guard let pending = pendingFallbackTab else { return false }
        pendingFallbackTab = nil
        guard !isDetached, !isOffline,
              SessionManager.shared.panes[pending.pane]?.alive == true
        else { return false }
        sendFallbackTab(pane: pending.pane, action: pending.action)
        return true
    }

    func closeCompletion() {
        completionRefresh?.cancel()
        completionRefresh = nil
        completionQuery &+= 1
        flushPendingFallbackTab()
        completion.close()
    }

    // MARK: Tab completion

    /// Tab and the menu's navigation keys. Returns true when the key was consumed.
    func handleCompletionKey(_ event: NSEvent) -> Bool {
        let mods = event.modifierFlags.intersection([.command, .control, .option, .shift])
        if completion.isVisible {
            switch event.keyCode {
            case 48: // Tab / Shift-Tab
                completion.move(mods.contains(.shift) ? -1 : 1)
                return true
            case 125: completion.move(1); return true   // down
            case 126: completion.move(-1); return true  // up
            case 36, 76: // return, enter: accept
                if let item = completion.selected { acceptCompletion(item) }
                return true
            case 124 where mods.isEmpty: // right: accept (Cmd+Right goes to the end of the line)
                if let item = completion.selected { acceptCompletion(item) }
                return true
            case 53: // escape
                closeCompletion()
                return true
            default:
                // Typing goes to the shell; the menu follows what is typed.
                scheduleCompletionRefresh()
                return false
            }
        }
        guard event.keyCode == 48, mods.isEmpty, !hasMarkedText() else { return false }
        let action: UInt8 = event.isARepeat ? KeyActionCode.repeating : KeyActionCode.press
        return startCompletion(action: action)
    }

    /// Asks the daemon for candidates asynchronously without blocking the main thread. Returns
    /// `false` synchronously when completion is disabled or ineligible so Tab goes straight to
    /// the shell; otherwise forwards literal Tab if the reply is empty, focus/marked-text guards
    /// prevent showing completions while the pane is still live, or before any subsequent input.
    func startCompletion(action: UInt8 = KeyActionCode.press) -> Bool {
        guard !isDetached, !isOffline, config.tabCompletion,
              (snapshotModes & TermMode.altScreen) == 0,
              SessionManager.shared.panes[pane]?.atPrompt == true
        else { return false }
        completionRefresh?.cancel()
        completionRefresh = nil
        flushPendingFallbackTab()
        completionQuery &+= 1
        let query = completionQuery
        let expectedPane = pane
        pendingFallbackTab = PendingFallbackTab(pane: expectedPane, action: action, query: query)
        let request: (PaneKey, @escaping @MainActor @Sendable (Any?) -> Void) -> Void = completionRequester ?? { pane, cb in
            Core.shared.requestAsync(object: ["Complete": ["pane": pane.number]], host: pane.host,
                                     timeout: 1, completion: cb)
        }
        request(expectedPane) { [weak self] resp in
            guard let self else { return }
            let hasPending = self.pendingFallbackTab?.query == query
            guard !self.isDetached,
                  !self.isOffline,
                  self.window != nil,
                  self.pane == expectedPane,
                  query == self.completionQuery,
                  self.completionFocusOverrideForTesting ?? self.isKeyFocused,
                  !self.hasMarkedText()
            else {
                if hasPending {
                    self.flushPendingFallbackTab()
                }
                return
            }
            self.pendingFallbackTab = nil
            guard (self.snapshotModes & TermMode.altScreen) == 0,
                  SessionManager.shared.panes[expectedPane]?.atPrompt == true,
                  let (word, items) = self.parseCompletions(resp), !items.isEmpty
            else {
                if SessionManager.shared.panes[expectedPane]?.alive == true {
                    self.sendFallbackTab(pane: expectedPane, action: action)
                }
                return
            }
            if items.count == 1 {
                self.insertCompletion(items[0].text, replacing: word, final: !items[0].isDirectory)
                return
            }
            // Complete the common prefix, then offer the rest.
            let common = TerminalTextInputLogic.commonCompletionPrefix(items.map(\.text))
            var typed = word
            if common.count > word.count {
                self.insertCompletion(common, replacing: word, final: false)
                typed = common
            }
            self.showCompletions(items, word: typed)
        }
        return true
    }

    private func sendFallbackTab(pane: PaneKey, action: UInt8) {
        if let sender = fallbackTabSender {
            sender(pane, action)
            return
        }
        if let sender = keySenderForTesting {
            sender(pane, KeyKind.named, KeyMapping.tab, 0, action, nil)
            return
        }
        Core.shared.key(pane, kind: KeyKind.named, code: KeyMapping.tab, mods: 0,
                        action: action, text: nil, shifted: 0, baseLayout: 0)
    }

    func parseCompletions(_ resp: Any?) -> (String, [CompletionCandidate])? {
        guard let v = JSON.variant(resp), v.name == "Completions", let d = v.payload as? [String: Any]
        else { return nil }
        let word = jsonString(d["word"]) ?? ""
        let items = (d["items"] as? [[String: Any]] ?? []).compactMap { i -> CompletionCandidate? in
            guard let text = jsonString(i["text"]) else { return nil }
            return CompletionCandidate(text: text, kind: jsonString(i["kind"]) ?? "",
                                       description: jsonString(i["description"]))
        }
        return (word, items)
    }

    func showCompletions(_ items: [CompletionCandidate], word: String) {
        guard let window = window else { return }
        let rect = window.convertToScreen(convert(cursorRect(), to: nil))
        completion.show(items, word: word, anchor: rect, parent: window)
    }

    /// After a typed key reaches the shell (and it echoed), re-query; close when nothing is left.
    func scheduleCompletionRefresh() {
        completionRefresh?.cancel()
        // Every key makes answers to earlier queries stale, also the one still on its way.
        completionQuery &+= 1
        let query = completionQuery
        let work = DispatchWorkItem { [weak self] in
            guard let self, self.completion.isVisible, !self.isOffline else { return }
            Core.shared.requestAsync(object: ["Complete": ["pane": self.pane.number]], host: self.pane.host,
                                     timeout: 2) { [weak self] resp in
                guard let self, query == self.completionQuery, self.completion.isVisible else { return }
                guard let (word, items) = self.parseCompletions(resp), !items.isEmpty,
                      SessionManager.shared.panes[self.pane]?.atPrompt == true
                else {
                    self.completion.close()
                    return
                }
                self.showCompletions(items, word: word)
            }
        }
        completionRefresh = work
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(60), execute: work)
    }

    func acceptCompletion(_ item: CompletionCandidate) {
        let word = completion.word
        closeCompletion()
        insertCompletion(item.text, replacing: word, final: !item.continuesWord)
    }

    /// Types the completion into the shell: only the missing part when `text` extends `word`,
    /// else backspaces over the word first. Special characters are escaped.
    func insertCompletion(_ text: String, replacing word: String, final: Bool) {
        guard let out = TerminalTextInputLogic.completionInput(text: text, replacing: word, final: final) else {
            return
        }
        dispatchPlainInput(out)
    }

    /// Cursor cell rectangle in view coordinates.
    func cursorRect() -> NSRect {
        let info = renderer.snapshot.info
        let cell = cellSizePoints
        let scale = backingScale
        let anchorY = CGFloat(terminalAnchorOffsetPixels) / scale
        let x = CGFloat(padXPixels) / scale + CGFloat(info.cursor_col) * cell.width
        let y = CGFloat(padYPixels) / scale + CGFloat(info.cursor_row) * cell.height + anchorY
        return NSRect(x: x, y: y, width: cell.width, height: cell.height)
    }

    func updateMarkedTextOverlay() {
        guard markedText.length > 0 else {
            markedLabel?.removeFromSuperview()
            markedLabel = nil
            return
        }
        let label: NSTextField
        if let existing = markedLabel {
            label = existing
        } else {
            label = NSTextField(labelWithString: "")
            label.drawsBackground = true
            label.isBordered = false
            addSubview(label)
            markedLabel = label
        }
        let fontSize = SessionManager.shared.effectiveFontSize
        let font = NSFont(name: config.fontFamily, size: fontSize)
            ?? NSFont.monospacedSystemFont(ofSize: fontSize, weight: .regular)
        let attrs: [NSAttributedString.Key: Any] = [
            .font: font,
            .foregroundColor: colorFromRGB(config.theme.foreground),
            .underlineStyle: NSUnderlineStyle.single.rawValue,
        ]
        label.attributedStringValue = NSAttributedString(string: markedText.string, attributes: attrs)
        label.backgroundColor = colorFromRGB(config.theme.background)
        label.sizeToFit()
        let rect = cursorRect()
        label.frame = NSRect(x: rect.minX, y: rect.minY, width: max(label.frame.width, rect.width),
                             height: max(label.frame.height, rect.height))
    }

    // MARK: Keyboard Copy Mode

    @objc func enterCopyMode(_ sender: Any?) {
        guard !isDetached, !isOffline else { return }
        if isInCopyMode {
            exitCopyModeSession()
        } else {
            enterCopyModeSession()
        }
    }

    func enterCopyModeSession() {
        forwardedCopyKeyCodes.removeAll()
        guard !isDetached, !isOffline else { return }
        if completion.isVisible {
            closeCompletion()
        }
        container?.hideFindBar()
        unmarkText()
        inputContext?.discardMarkedText()
        if let wc = window?.windowController as? TerminalWindowController {
            wc.keySequenceController.focusLost()
        }
        guard let snap = copyModeEnterForTesting?(pane) ?? Core.shared.enterCopyMode(pane) else {
            return
        }
        copyModeState = snap
        updateCopyModeOverlay()
        container?.refreshHeaders()
        needsRender = true
    }

    func exitCopyModeSession() {
        _ = copyModeExitForTesting?(pane) ?? Core.shared.exitCopyMode(pane)
        clearCopyModeUI()
        if !isDetached {
            needsRender = true
        }
    }

    func clearCopyModeUI() {
        unmarkText()
        inputContext?.discardMarkedText()
        guard copyModeState != nil || copyModePill != nil else { return }
        copyModeState = nil
        updateCopyModeOverlay()
        container?.refreshHeaders()
    }

    func syncCopyModeStateFromCore() {
        let next = copyModeStateForTesting?(pane) ?? Core.shared.copyModeState(pane)
        guard next != copyModeState else { return }
        if !isCopyModeTextInputPending(next?.pending), hasMarkedText() {
            unmarkText()
            inputContext?.discardMarkedText()
        }
        copyModeState = next
        updateCopyModeOverlay()
        container?.refreshHeaders()
    }

    func beginCopyModeSearch(forward: Bool) {
        guard isInCopyMode, copyModeState?.pending == CopyModePendingKey.none else { return }
        dispatchCopyModeKeyJSON(CopyModeKeyTranslator.charKeyEventJSON(forward ? "/" : "?"))
    }

    func stepCopyModeSearch(forward: Bool) {
        guard isInCopyMode, copyModeState?.pending == CopyModePendingKey.none else { return }
        let mods: UInt8 = forward ? 0 : KeyMods.shift
        dispatchCopyModeKeyJSON(CopyModeKeyTranslator.charKeyEventJSON(forward ? "n" : "N", mods: mods, shifted: "N"))
    }

    private func isCopyModeTextInputPending(_ pending: CopyModePendingKey?) -> Bool {
        guard let pending else { return false }
        switch pending {
        case .searchForward, .searchBackward, .f, .F, .t, .T:
            return true
        case .none, .g:
            return false
        }
    }

    func dispatchCopyModeTextInput(_ text: String) {
        for ch in text {
            guard isInCopyMode, isCopyModeTextInputPending(copyModeState?.pending) else { break }
            let scalars = ch.unicodeScalars
            guard scalars.allSatisfy({ CopyModeKeyTranslator.isPrintableScalar($0.value) }) else { continue }
            dispatchCopyModeKeyJSON(CopyModeKeyTranslator.charKeyEventJSON(ch))
        }
    }

    func dispatchCopyModeKeyJSON(_ keyJSON: String) {
        guard isInCopyMode else { return }
        if let result = copyModeKeyForTesting?(pane, keyJSON) ?? Core.shared.handleCopyModeKey(pane, keyJSON: keyJSON) {
            applyCopyModeKeyResult(result)
        } else {
            syncCopyModeStateFromCore()
        }
    }

    @discardableResult
    func handleCopyModeKeyEvent(_ event: NSEvent) -> Bool {
        guard isInCopyMode else { return false }
        if completion.isVisible {
            closeCompletion()
        }
        guard let keyJSON = CopyModeKeyTranslator.keyEventJSON(from: event, optionAsAlt: config.optionAsAlt) else {
            return true
        }
        dispatchCopyModeKeyJSON(keyJSON)
        return true
    }

    private func handleCopyModeKeyDown(_ event: NSEvent) {
        let flags = event.modifierFlags
        let optionIsAlt = KeyMapping.optionActsAsAlt(event, setting: config.optionAsAlt)
        let isNamed = KeyMapping.named[event.keyCode] != nil
        if isCopyModeTextInputPending(copyModeState?.pending),
           !flags.contains(.control),
           !optionIsAlt,
           (!isNamed || hasMarkedText()) {
            let hadMarked = hasMarkedText()
            keyTextAccumulator = []
            keyCommandIssued = false
            interpretKeyEvents([event])
            let committed = keyTextAccumulator ?? []
            keyTextAccumulator = nil

            if !committed.isEmpty {
                let text = committed.joined()
                dispatchCopyModeTextInput(text)
                if keyCommandIssued {
                    _ = handleCopyModeKeyEvent(event)
                }
                return
            }
            if hadMarked || hasMarkedText() {
                if keyCommandIssued && !hasMarkedText() {
                    _ = handleCopyModeKeyEvent(event)
                }
                return
            }
        }
        _ = handleCopyModeKeyEvent(event)
    }

    func applyCopyModeKeyResult(_ result: CopyModeKeyResult) {
        switch result.outcome {
        case .ignored:
            if let snap = result.snapshot {
                if !isCopyModeTextInputPending(snap.pending), hasMarkedText() {
                    unmarkText()
                    inputContext?.discardMarkedText()
                }
                if snap != copyModeState {
                    copyModeState = snap
                    updateCopyModeOverlay()
                    container?.refreshHeaders()
                }
            } else {
                clearCopyModeUI()
                needsRender = true
            }
        case .handled:
            if let snap = result.snapshot {
                if !isCopyModeTextInputPending(snap.pending), hasMarkedText() {
                    unmarkText()
                    inputContext?.discardMarkedText()
                }
                copyModeState = snap
                updateCopyModeOverlay()
                container?.refreshHeaders()
                needsRender = true
            } else {
                clearCopyModeUI()
                needsRender = true
            }
        case .exit:
            clearCopyModeUI()
            needsRender = true
        case .yank:
            if let yanked = result.yanked, !yanked.isEmpty {
                copyModeClipboardWriter(yanked)
                captureTransientCopyPulseSpans(from: copyModeState)
                copyModePulseTriggeredForTesting?()
                triggerCopyPulse()
            }
            clearCopyModeUI()
            needsRender = true
        }
    }

    // MARK: Keyboard

    private func shouldForwardPerformableCopy(_ event: NSEvent) -> Bool {
        guard !isOffline, !isDetached, !isInCopyMode, !hasNativeSelection(),
              (snapshotModes & TermMode.kittyKeyboardProtocol) != 0 else { return false }
        return MainMenu.matchesAction(
            #selector(copy(_:)),
            event: event,
            in: mainMenuForTesting?() ?? NSApp.mainMenu
        )
    }

    private func prepareForKeyDown() {
        SessionManager.shared.paneDidReceiveUserInteraction(pane)
        if window?.firstResponder === self {
            reportFocus()
        }
        if Perf.enabled { Perf.shared.key(pane: pane) }
        accessibilityModel.lastKey = CACurrentMediaTime()
        NSCursor.setHiddenUntilMouseMoves(true)
        if smoothScroll.active {
            smoothScroll.reset()
            Core.shared.setSmoothScroll(pane, active: false)
        }
        resetBlink()
        flushPendingFallbackTab()
        completionQuery &+= 1
    }

    private func forwardPerformableCopy(_ event: NSEvent) {
        if isOffline { return }
        prepareForKeyDown()
        let action = event.isARepeat ? KeyActionCode.repeating : KeyActionCode.press
        if !event.isARepeat {
            forwardedCopyKeyCodes.insert(event.keyCode)
        }
        sendKey(event, action: action, text: nil, optionIsAlt: false)
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        guard event.type == .keyDown, window?.firstResponder === self else { return false }
        let flags = event.modifierFlags
        // Command shortcuts belong to the menu, except Copy when no native selection exists:
        // AppKit consumes disabled menu key equivalents instead of passing them to keyDown,
        // so forward here so Kitty-protocol TUIs (e.g. Codex) receive Super+c.
        if flags.contains(.command) {
            if shouldForwardPerformableCopy(event) {
                forwardPerformableCopy(event)
                return true
            }
            return false
        }
        // Control combinations (Ctrl+Tab, Ctrl+Return, ...) would otherwise be eaten by AppKit.
        if flags.contains(.control) {
            keyDown(with: event)
            return true
        }
        return false
    }

    override func keyDown(with event: NSEvent) {
        if isOffline { return }
        prepareForKeyDown()
        let flags = event.modifierFlags
        let action = event.isARepeat ? KeyActionCode.repeating : KeyActionCode.press

        if flags.contains(.command) {
            if isInCopyMode {
                _ = handleCommandFallback(event, allowLineEdit: false)
                return
            }
            // Not a menu shortcut: a few fallbacks, otherwise forward with the Super modifier.
            if handleCommandFallback(event) { return }
            if !event.isARepeat {
                forwardedCopyKeyCodes.insert(event.keyCode)
            }
            sendKey(event, action: action, text: nil, optionIsAlt: false)
            return
        }
        if isInCopyMode {
            handleCopyModeKeyDown(event)
            return
        }
        if handleCompletionKey(event) { return }

        let optionIsAlt = KeyMapping.optionActsAsAlt(event, setting: config.optionAsAlt)
        let hadMarked = hasMarkedText()

        if optionIsAlt && !hadMarked {
            // Option is Alt: send the unmodified character with the Alt modifier and skip
            // macOS composition (so Option+e does not start a dead key).
            var text: String? = nil
            if !flags.contains(.control),
               let t = event.characters(byApplyingModifiers: flags.intersection([.shift, .capsLock])),
               KeyMapping.isPrintable(t) {
                text = t
            }
            sendKey(event, action: action, text: text, optionIsAlt: true)
            return
        }

        keyTextAccumulator = []
        keyCommandIssued = false
        interpretKeyEvents([event])
        let committed = keyTextAccumulator ?? []
        keyTextAccumulator = nil

        if !committed.isEmpty {
            let text = committed.joined()
            if hadMarked {
                // IME / dead key commit: plain text, not a key press.
                Core.shared.input(pane, text: text)
                // Some input methods (Korean) commit and pass the key on too: Return, arrows,
                // Backspace still do what they do.
                if keyCommandIssued {
                    sendKey(event, action: action, text: nil, optionIsAlt: false)
                }
            } else {
                sendKey(event, action: action, text: KeyMapping.isPrintable(text) ? text : nil, optionIsAlt: false)
            }
            return
        }
        if hadMarked || hasMarkedText() {
            // Composition ended and the input method passed the key on.
            if keyCommandIssued && !hasMarkedText() {
                sendKey(event, action: action, text: nil, optionIsAlt: false)
            }
            // Otherwise the input method consumed the key (preedit update / cancel).
            return
        }
        sendKey(event, action: action, text: nil, optionIsAlt: false)
    }

    override func keyUp(with event: NSEvent) {
        let wasForwardedCopy = forwardedCopyKeyCodes.remove(event.keyCode) != nil
        if isOffline || isInCopyMode { return }
        guard Self.shouldForwardKeyRelease(
            modes: snapshotModes,
            hasCommand: event.modifierFlags.contains(.command) && !wasForwardedCopy,
            hasMarkedText: hasMarkedText()
        ) else { return }
        let optionIsAlt = wasForwardedCopy ? false : KeyMapping.optionActsAsAlt(event, setting: config.optionAsAlt)
        sendKey(event, action: KeyActionCode.release, text: nil, optionIsAlt: optionIsAlt)
    }

    override func flagsChanged(with event: NSEvent) {
        updateHover(modifiers: event.modifierFlags)
        if !event.modifierFlags.contains(.command) {
            forwardedCopyKeyCodes.removeAll()
        }
        if isOffline || isInCopyMode { return }
        let flags = event.modifierFlags
        let optionIsAlt = config.optionAsAlt != .none
        let mods = KeyMapping.mods(flags, optionIsAlt: optionIsAlt)
        if event.keyCode == 0x39 {
            let down = flags.contains(.capsLock)
            Core.shared.key(pane, kind: KeyKind.named, code: KeyMapping.capsLock, mods: mods,
                            action: down ? KeyActionCode.press : KeyActionCode.release,
                            text: nil, shifted: 0, baseLayout: 0)
            return
        }
        guard let m = KeyMapping.modifierKeys[event.keyCode] else { return }
        let down = (flags.rawValue & m.mask) != 0
        Core.shared.key(pane, kind: KeyKind.named, code: m.key, mods: mods,
                        action: down ? KeyActionCode.press : KeyActionCode.release,
                        text: nil, shifted: 0, baseLayout: 0)
    }

    /// Converts an NSEvent into a `thurm_key_event`.
    func sendKey(_ event: NSEvent, action: UInt8, text: String?, optionIsAlt: Bool) {
        let keyCode = event.keyCode
        let named = KeyMapping.named[keyCode]
        // Option never composes text on named keys (arrows, F-keys...), so it is always Alt there.
        let mods = KeyMapping.mods(event.modifierFlags, optionIsAlt: optionIsAlt || named != nil)
        if let named = named {
            // Keypad keys keep their text (digits, operators) for the legacy encoding.
            let keyText = KeyMapping.isKeypad(keyCode) ? text : nil
            dispatchKey(kind: KeyKind.named, code: named, mods: mods, action: action,
                        text: keyText, shifted: 0, baseLayout: 0)
            return
        }
        let base = KeyMapping.baseLayoutScalar(keyCode)
        let code = KeyMapping.lowercasedScalar(event.characters(byApplyingModifiers: []))
            ?? KeyMapping.lowercasedScalar(event.charactersIgnoringModifiers)
            ?? base
        guard code != 0 else {
            if let t = text, action != KeyActionCode.release {
                dispatchPlainInput(t)
            }
            return
        }
        var shifted: UInt32 = 0
        if let s = event.characters(byApplyingModifiers: .shift), let first = s.unicodeScalars.first {
            shifted = first.value
        }
        dispatchKey(kind: KeyKind.text, code: code, mods: mods, action: action,
                    text: action == KeyActionCode.release ? nil : text,
                    shifted: shifted, baseLayout: base == code ? 0 : base)
    }

    private func dispatchKey(kind: UInt32, code: UInt32, mods: UInt8, action: UInt8,
                             text: String?, shifted: UInt32, baseLayout: UInt32) {
        if let sender = keySenderForTesting {
            sender(pane, kind, code, mods, action, text)
            return
        }
        Core.shared.key(pane, kind: kind, code: code, mods: mods, action: action,
                        text: text, shifted: shifted, baseLayout: baseLayout)
    }

    private func dispatchPlainInput(_ text: String) {
        if let sender = plainInputSenderForTesting {
            sender(pane, text)
            return
        }
        Core.shared.input(pane, text: text)
    }

    /// Command shortcuts that the menu may not match on every layout.
    func handleCommandFallback(_ event: NSEvent, allowLineEdit: Bool = true) -> Bool {
        if MainMenu.physicalFallback(event) { return true }
        if MainMenu.commandKeyFallback(event) { return true }
        let flags = event.modifierFlags
        // Line editing as in other macOS terminals: Cmd+Backspace deletes to its start (Ctrl+U),
        // Cmd+Left/Right go to its start/end (Ctrl+A/Ctrl+E).
        if allowLineEdit,
           let text = TerminalTextInputLogic.commandLineEditSequence(
            keyCode: event.keyCode,
            hasShift: flags.contains(.shift),
            hasControl: flags.contains(.control),
            hasOption: flags.contains(.option)) {
            Core.shared.input(pane, text: text)
            return true
        }
        guard flags.contains(.shift) else { return false }
        switch event.keyCode {
        case 0x21: // [
            window?.selectPreviousTab(nil)
            return true
        case 0x1E: // ]
            window?.selectNextTab(nil)
            return true
        case 0x2B: // ,
            SessionManager.shared.reloadConfig(notifyDaemon: true)
            return true
        default:
            return false
        }
    }

    // MARK: NSTextInputClient

    func insertText(_ string: Any, replacementRange: NSRange) {
        let text: String
        if let s = string as? NSAttributedString {
            text = s.string
        } else if let s = string as? String {
            text = s
        } else {
            return
        }
        unmarkText()
        if keyTextAccumulator != nil {
            keyTextAccumulator?.append(text)
            return
        }
        // Outside keyDown (character palette, dictation, ...): plain text.
        if isOffline { return }
        if isInCopyMode {
            if isCopyModeTextInputPending(copyModeState?.pending) {
                dispatchCopyModeTextInput(text)
            }
            return
        }
        if window?.firstResponder === self {
            reportFocus()
        }
        if pendingFallbackTab != nil {
            completionQuery &+= 1
            flushPendingFallbackTab()
        }
        dispatchPlainInput(text)
    }

    override func doCommand(by selector: Selector) {
        // Keys like Return, arrows and Ctrl combinations are sent as key events after
        // interpretKeyEvents returns (never beep); note that the input method passed it on.
        if keyTextAccumulator != nil { keyCommandIssued = true }
    }

    func setMarkedText(_ string: Any, selectedRange: NSRange, replacementRange: NSRange) {
        if let s = string as? NSAttributedString {
            markedText = NSMutableAttributedString(attributedString: s)
        } else if let s = string as? String {
            markedText = NSMutableAttributedString(string: s)
        } else {
            return
        }
        markedSelection = containsMarkedRange(selectedRange) ? selectedRange : nil
        updateMarkedTextOverlay()
    }

    func unmarkText() {
        if markedText.length > 0 {
            markedSelection = nil
            markedText.mutableString.setString("")
            updateMarkedTextOverlay()
        }
    }

    func selectedRange() -> NSRange {
        markedSelection ?? NSRange(location: NSNotFound, length: 0)
    }

    func markedRange() -> NSRange {
        markedText.length > 0 ? NSRange(location: 0, length: markedText.length) : NSRange(location: NSNotFound, length: 0)
    }

    func hasMarkedText() -> Bool {
        markedText.length > 0
    }

    // AppKit ranges address only the current preedit in UTF-16 units.
    private func containsMarkedRange(_ range: NSRange) -> Bool {
        let length = markedText.length
        guard length > 0, range.location >= 0, range.location <= length else { return false }
        return range.length >= 0 && range.length <= length - range.location
    }

    func attributedSubstring(forProposedRange range: NSRange, actualRange: NSRangePointer?) -> NSAttributedString? {
        guard containsMarkedRange(range) else { return nil }
        actualRange?.pointee = range
        return markedText.attributedSubstring(from: range)
    }

    func validAttributesForMarkedText() -> [NSAttributedString.Key] {
        [.underlineStyle, .backgroundColor, .foregroundColor]
    }

    func firstRect(forCharacterRange range: NSRange, actualRange: NSRangePointer?) -> NSRect {
        guard let window = window else { return .zero }
        let inWindow = convert(cursorRect(), to: nil)
        return window.convertToScreen(inWindow)
    }

    func characterIndex(for point: NSPoint) -> Int {
        NSNotFound
    }

    // MARK: Mouse

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        if let t = trackingArea { removeTrackingArea(t) }
        let t = NSTrackingArea(rect: bounds,
                               options: [.mouseMoved, .mouseEnteredAndExited, .activeInKeyWindow, .inVisibleRect],
                               owner: self, userInfo: nil)
        addTrackingArea(t)
        trackingArea = t
    }

    override func resetCursorRects() {
        // Inset so the dividers' resize cursors (which extend into the panes) win. A pane
        // opening or closing can be thinner than the inset, which leaves no rect (null).
        let rect = bounds.insetBy(dx: 4, dy: 4)
        guard !rect.isNull, !rect.isEmpty else { return }
        addCursorRect(rect, cursor: .iBeam)
    }

    func cellPosition(_ point: NSPoint) -> TerminalCellPosition {
        guard let s = shaper else {
            return TerminalCellPosition(col: 0, row: 0, rightHalf: false, x: 0, y: 0, inGrid: false)
        }
        let gridCols = renderer.snapshot.valid ? renderer.snapshot.cols : cols
        let gridRows = renderer.snapshot.valid ? renderer.snapshot.rows : rows
        return TerminalInputLogic.cellPosition(
            point: point,
            scale: backingScale,
            padXPixels: padXPixels,
            padYPixels: padYPixels,
            smoothScrollY: smoothScrollY,
            cellWidth: s.cellWidth,
            cellHeight: s.cellHeight,
            gridCols: gridCols,
            gridRows: gridRows,
            anchorYOffsetPixels: terminalAnchorOffsetPixels
        )
    }

    func mouseMods(_ flags: NSEvent.ModifierFlags) -> UInt8 {
        var m: UInt8 = 0
        if flags.contains(.shift) { m |= KeyMods.shift }
        if flags.contains(.control) { m |= KeyMods.ctrl }
        if flags.contains(.option) { m |= KeyMods.alt }
        if flags.contains(.command) { m |= KeyMods.superKey }
        return m
    }

    func sendMouse(_ event: NSEvent, kind: UInt8, button: UInt8) {
        if isOffline || isInCopyMode { return }
        let p = cellPosition(convert(event.locationInWindow, from: nil))
        let clicks = (event.type == .mouseMoved) ? 1 : max(1, event.clickCount)
        Core.shared.mouse(pane, kind: kind, button: button, mods: mouseMods(event.modifierFlags), clicks: clicks,
                          col: p.col, row: p.row, rightHalf: p.rightHalf, x: p.x, y: p.y)
    }

    override func mouseDown(with event: NSEvent) {
        closeCompletion()
        SessionManager.shared.paneDidReceiveUserInteraction(pane)
        if window?.firstResponder !== self {
            window?.makeFirstResponder(self)
        }
        reportFocus()
        let modifiers = event.modifierFlags.intersection([.command, .option, .control, .shift])
        let point = convert(event.locationInWindow, from: nil)
        if modifiers == [.command, .option], let container {
            pressedButton = nil
            container.focus(pane)
            let dragged = container.isFloating(pane)
                ? container.trackCardDrag(pane, from: event, preferEdges: true)
                : container.trackPaneDrag(pane, from: event)
            // A click without a drag opens web links in Leaf (website view / PR view) or previews
            // the file under the pointer (in Leaf when available, else macOS Quick Look).
            if !dragged {
                let p = cellPosition(point)
                if p.inGrid, let url = linkURL(col: p.col, row: p.row), !url.isFileURL {
                    SessionManager.shared.openLink(url, from: pane, in: window, preferLeaf: true)
                } else if let file = fileReference(at: point) {
                    previewFile(filePreviewRequest(file))
                }
            }
            return
        }
        if event.modifierFlags.contains(.command) {
            let p = cellPosition(point)
            if let url = linkURL(col: p.col, row: p.row) {
                SessionManager.shared.openLink(url, from: pane, in: window, preferLeaf: false)
                return
            }
        }
        if !isInCopyMode, let hit = commandBlockHit(at: point) {
            let gutterEnabled = config.commandBlocksGutter != .off
            let canToggleFold = hit.block.phase == .finished && (hit.block.totalOutputLines > 0 || hit.block.folded)
            if gutterEnabled && hit.isGutter && event.modifierFlags.contains(.option) {
                pressedButton = nil
                NSMenu.popUpContextMenu(commandBlockActionMenu(for: hit.block), with: event, for: self)
                return
            }
            if hit.isFoldSummaryRow || (gutterEnabled && hit.isGutter && canToggleFold) {
                pressedButton = nil
                _ = commandBlockActionRouter.toggleFold(pane: pane, blockId: hit.block.id, in: self)
                return
            }
        }
        if isInCopyMode {
            pressedButton = nil
            return
        }
        pressedButton = MouseButtonCode.left
        sendMouse(event, kind: MouseKindCode.press, button: MouseButtonCode.left)
    }

    override func mouseDragged(with event: NSEvent) {
        guard pressedButton != nil, !isInCopyMode else { return }
        sendMouse(event, kind: MouseKindCode.move, button: MouseButtonCode.left)
    }

    override func mouseUp(with event: NSEvent) {
        guard pressedButton != nil else { return }
        pressedButton = nil
        if isInCopyMode { return }
        sendMouse(event, kind: MouseKindCode.release, button: MouseButtonCode.left)
    }

    override func rightMouseDown(with event: NSEvent) {
        closeCompletion()
        let reporting = !isInCopyMode && (snapshotModes & TermMode.mouseAny) != 0
        if reporting && !event.modifierFlags.contains(.shift) {
            rightPressReported = true
            sendMouse(event, kind: MouseKindCode.press, button: MouseButtonCode.right)
            return
        }
        if window?.firstResponder !== self {
            window?.makeFirstResponder(self)
        }
        reportFocus()
        let point = convert(event.locationInWindow, from: nil)
        let p = cellPosition(point)
        let link = p.inGrid ? linkURL(col: p.col, row: p.row) : nil
        let clickedBlock: CommandBlockInfo?
        if !isInCopyMode && (snapshotModes & TermMode.altScreen) == 0 {
            clickedBlock = (p.inGrid ? CommandBlockUIState.blockAt(viewportRow: p.row, in: commandBlocks) : nil)
                ?? commandBlockHit(at: point)?.block
        } else {
            clickedBlock = nil
        }
        NSMenu.popUpContextMenu(
            contextMenu(link: link, file: fileReference(at: point), commandBlock: clickedBlock),
            with: event,
            for: self
        )
    }

    /// The file path (or `file:` link) shown at `point`, as the context menu's Quick Look finds it.
    func fileReference(at point: NSPoint) -> TerminalFileReference? {
        let p = cellPosition(point)
        guard p.inGrid else { return nil }
        let (text, columns) = renderer.snapshot.rowText(p.row)
        return TerminalFileReference.at(text: text, columns: columns, column: p.col,
                                        link: linkURL(col: p.col, row: p.row))
    }

    override func rightMouseUp(with event: NSEvent) {
        if rightPressReported {
            rightPressReported = false
            sendMouse(event, kind: MouseKindCode.release, button: MouseButtonCode.right)
        }
    }

    override func rightMouseDragged(with event: NSEvent) {
        if rightPressReported {
            sendMouse(event, kind: MouseKindCode.move, button: MouseButtonCode.right)
        }
    }

    func otherButton(_ event: NSEvent) -> UInt8 {
        switch event.buttonNumber {
        case 2: return MouseButtonCode.middle
        case 3: return MouseButtonCode.back
        case 4: return MouseButtonCode.forward
        default: return MouseButtonCode.middle
        }
    }

    override func otherMouseDown(with event: NSEvent) {
        closeCompletion()
        if isInCopyMode { return }
        sendMouse(event, kind: MouseKindCode.press, button: otherButton(event))
    }

    override func otherMouseUp(with event: NSEvent) {
        if isInCopyMode { return }
        sendMouse(event, kind: MouseKindCode.release, button: otherButton(event))
    }

    override func otherMouseDragged(with event: NSEvent) {
        if isInCopyMode { return }
        sendMouse(event, kind: MouseKindCode.move, button: otherButton(event))
    }

    override func mouseMoved(with event: NSEvent) {
        let point = convert(event.locationInWindow, from: nil)
        lastMouseLocation = point
        if let c = container {
            // Evaluate focus-follows-mouse before `handlePointerMoved` can reveal a hover
            // `PaneHeader` over this pane's top strip, and check all sibling completions / text
            // inputs (Find bar, inline renames, sheets).
            let anyCompletionVisible = c.views.values.contains { $0.completion.isVisible }
            if FocusFollowsMousePolicy.shouldFocus(FocusFollowsMouseInput(
                enabled: config.focusFollowsMouse,
                appIsActive: NSApp.isActive,
                windowIsKey: window?.isKeyWindow == true,
                hasModalWindow: NSApp.modalWindow != nil,
                hasAttachedSheet: window?.attachedSheet != nil,
                isTextInputFirstResponder: window?.firstResponder is NSTextView,
                isMenuTracking: MenuTrackingMonitor.shared.isTracking,
                hasPressedMouseButtons: NSEvent.pressedMouseButtons != 0,
                isInteractivelyResizing: c.isInteractivelyResizing,
                isPaletteVisible: CommandPalette.shared.isVisible,
                isCompletionVisible: anyCompletionVisible,
                targetIsHitView: window?.contentView?.hitTest(event.locationInWindow) === self,
                isAlreadyFocused: c.focusedPane == pane
            )) {
                c.focus(pane)
            }
            c.handlePointerMoved(inWindow: event.locationInWindow)
        }
        updateHover(modifiers: event.modifierFlags)
        if stickyCommandHeaderContains(point) {
            // Preserve the sticky dock's arrow cursor when the pointer is over it.
        } else if let c = container, c.dividerAt(convert(point, to: c)) != nil {
            // The divider shows its own cursor.
        } else if hoveredBlockId != nil || hoverLink != 0 || hoverSpan != nil {
            NSCursor.pointingHand.set()
        } else if !event.modifierFlags.contains(.command) {
            NSCursor.iBeam.set()
        }
        if !isInCopyMode, (snapshotModes & TermMode.mouseMotion) != 0 {
            sendMouse(event, kind: MouseKindCode.move, button: MouseButtonCode.none)
        }
    }

    override func magnify(with event: NSEvent) {
        guard config.pinchToZoom else { return }
        let steps = pinchZoom.step(
            magnification: event.magnification,
            begins: event.phase == .began || event.phase == .mayBegin,
            ends: event.phase == .ended || event.phase == .cancelled
        )
        if steps != 0 {
            SessionManager.shared.changeFontSize(by: CGFloat(steps))
        }
    }

    override func mouseExited(with event: NSEvent) {
        lastMouseLocation = nil
        updateHover(modifiers: [])
    }

    override func scrollWheel(with event: NSEvent) {
        guard let s = shaper else { return }
        if event.phase == .began || event.phase == .mayBegin {
            wheelState.beginGesture()
        }
        let delta = TerminalWheelState.normalizedDelta(
            scrollingDeltaY: event.scrollingDeltaY,
            hasPreciseDeltas: event.hasPreciseScrollingDeltas,
            cellHeightPoints: CGFloat(s.cellHeight) / backingScale
        )
        let raw = !isInCopyMode && (snapshotModes & TermMode.mouseAny) != 0
        let altScreen = !isInCopyMode && (snapshotModes & TermMode.altScreen) != 0
        if !raw && !altScreen && config.smoothScroll && event.hasPreciseScrollingDeltas && renderer.snapshot.valid {
            let info = renderer.snapshot.info
            let wasActive = smoothScroll.active
            smoothScroll.applyTrackpadDelta(
                delta,
                multiplier: config.scrollMultiplier,
                displayOffset: Int(info.display_offset),
                historySize: Int(info.history_size),
                now: CACurrentMediaTime()
            )
            if smoothScroll.active != wasActive {
                Core.shared.setSmoothScroll(pane, active: smoothScroll.active)
            }
            needsRender = true
            return
        }
        let p = cellPosition(convert(event.locationInWindow, from: nil))
        let mods = mouseMods(event.modifierFlags)
        let result = wheelState.consume(
            delta: delta,
            multiplier: config.scrollMultiplier,
            rawMouseMode: raw,
            col: p.col,
            row: p.row,
            mods: mods
        )
        if Perf.enabled { Perf.shared.scrollEvent(pane: pane, lines: result.lines) }
        guard result.lines != 0 else { return }
        if let prev = result.flushed {
            Core.shared.wheel(pane, lines: prev.lines, col: prev.col, row: prev.row, mods: prev.mods)
        }
        wakeLink()
    }

    // MARK: Hyperlinks

    func stickyCommandHeaderContains(_ point: NSPoint) -> Bool {
        guard let sticky = stickyCommandHeader, !sticky.isHidden, !sticky.frame.isEmpty else {
            return false
        }
        return sticky.frame.contains(point)
    }

    /// Hit-tests `point` against command block gutters and fold summary rows.
    func commandBlockHit(at point: NSPoint) -> CommandBlockHit? {
        guard !isDetached, !isOffline, !isInCopyMode,
              (snapshotModes & TermMode.altScreen) == 0,
              !commandBlocks.isEmpty,
              let s = shaper
        else { return nil }
        let gridCols = renderer.snapshot.valid ? renderer.snapshot.cols : cols
        let gridRows = renderer.snapshot.valid ? renderer.snapshot.rows : rows
        let hasPeek = smoothScrollY > 0 && renderer.snapshot.peekCells.count == gridCols
        return CommandBlockUIState.blockHit(
            pointInView: point,
            cellHeight: s.cellHeight,
            padXPixels: padXPixels,
            padYPixels: padYPixels,
            anchorYOffset: terminalAnchorOffsetPixels,
            scale: backingScale,
            blocks: commandBlocks,
            smoothScrollY: smoothScrollY,
            rows: max(1, gridRows),
            hasPeek: hasPeek
        )
    }

    /// Cmd-hover highlighting of OSC 8 links and plain URLs, plus command block gutter hover.
    func updateHover(modifiers: NSEvent.ModifierFlags) {
        var newLink: UInt16 = 0
        var newSpan: (row: Int, start: Int, end: Int)?
        var newHoveredBlockId: UInt64?
        let overStickyHeader = lastMouseLocation.map { stickyCommandHeaderContains($0) } ?? false

        if !overStickyHeader, let point = lastMouseLocation, bounds.contains(point) {
            if modifiers.contains(.command) {
                let p = cellPosition(point)
                if let cell = renderer.snapshot.cell(col: p.col, row: p.row), cell.link != 0 {
                    newLink = cell.link
                } else if let found = plainURL(col: p.col, row: p.row) {
                    newSpan = (row: p.row, start: found.start, end: found.end)
                }
            }
            if let hit = commandBlockHit(at: point),
               hit.isFoldSummaryRow || (hit.isGutter && config.commandBlocksGutter != .off) {
                newHoveredBlockId = hit.block.id
            }
        }
        let spanChanged: Bool
        switch (hoverSpan, newSpan) {
        case (nil, nil): spanChanged = false
        case let (a?, b?): spanChanged = a.row != b.row || a.start != b.start || a.end != b.end
        default: spanChanged = true
        }
        if newLink != hoverLink || spanChanged || newHoveredBlockId != hoveredBlockId {
            hoverLink = newLink
            hoverSpan = newSpan
            hoveredBlockId = newHoveredBlockId
            needsRender = true
            if !overStickyHeader {
                if newLink != 0 || newSpan != nil || newHoveredBlockId != nil {
                    NSCursor.pointingHand.set()
                } else if lastMouseLocation != nil {
                    NSCursor.iBeam.set()
                }
            }
        }
    }

    func linkURL(col: Int, row: Int) -> URL? {
        let snap = renderer.snapshot
        if let cell = snap.cell(col: col, row: row), cell.link != 0 {
            let index = Int(cell.link) - 1
            if index >= 0, index < snap.links.count, let url = URL(string: snap.links[index]) {
                return url
            }
        }
        return plainURL(col: col, row: row)?.url
    }

    /// A URL written in the row text under (col, row).
    func plainURL(col: Int, row: Int) -> (url: URL, start: Int, end: Int)? {
        let (text, map) = renderer.snapshot.rowText(row)
        return TerminalTextInputLogic.plainURLMatch(in: text, columnMap: map, at: col)
    }
}
