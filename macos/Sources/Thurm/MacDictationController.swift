import AppKit
import AVFAudio
import Foundation
import Speech
import os

enum MacDictationPermissionKind: Equatable, Sendable {
    case microphone
    case speechRecognition
}

enum MacDictationState: Equatable, Sendable {
    case idle
    case requestingPermission
    case listening(partial: String)
    case finalizing
    case permissionDenied(MacDictationPermissionKind)
    case unavailable(String)
    case failed(String)

    var isActive: Bool {
        switch self {
        case .requestingPermission, .listening, .finalizing:
            return true
        case .idle, .permissionDenied, .unavailable, .failed:
            return false
        }
    }

    var partialText: String? {
        if case .listening(let partial) = self {
            return partial
        }
        return nil
    }
}

enum MacSpeechRecognitionEvent: Equatable, Sendable {
    case partial(String)
    case final(String)
    case audioLevel(Float)
}

enum MacSpeechRecognitionError: Error, Equatable, Sendable {
    case permissionDenied(MacDictationPermissionKind)
    case unavailable(String)
    case failed(String)
}

@MainActor
protocol MacSpeechRecognitionBackend: AnyObject {
    func requestPermissions() async -> MacDictationPermissionKind?
    func start(
        locale: Locale,
        onEvent: @escaping @MainActor @Sendable (MacSpeechRecognitionEvent) -> Void,
        onError: @escaping @MainActor @Sendable (MacSpeechRecognitionError) -> Void
    ) async throws
    func stop() async
    func cancel() async
}

/// Validates `AVAudioEngine.inputNode.outputFormat(forBus: 0)` before installing a tap so
/// missing/headless input hardware never triggers an unhandled CoreAudio `NSException`.
enum MacAudioInputFormatGuard: Sendable {
    static func validate(channelCount: AVAudioChannelCount, sampleRate: Double) throws {
        guard channelCount > 0, sampleRate.isFinite, sampleRate > 0 else {
            throw MacSpeechRecognitionError.unavailable("No audio input device available.")
        }
    }

    static func normalizedRMSLevel(from buffer: AVAudioPCMBuffer) -> Float {
        let frameCount = Int(buffer.frameLength)
        guard frameCount > 0, let channelData = buffer.floatChannelData else { return 0 }
        let samples = channelData[0]
        var sumSquares: Float = 0
        for i in 0..<frameCount {
            let s = samples[i]
            sumSquares += s * s
        }
        let rms = sqrt(sumSquares / Float(frameCount))
        return min(1, max(0, rms * 5))
    }
}

/// Dual-tier strictly on-device macOS Apple Speech backend:
/// - macOS 26+: `SpeechAnalyzer` + `SpeechTranscriber` when available and locale assets are installed.
/// - macOS 14-25 (or fallback): `SFSpeechRecognizer` with mandatory `supportsOnDeviceRecognition`
///   and `requiresOnDeviceRecognition = true`. Never streams audio to cloud speech servers.
@MainActor
final class AppleMacSpeechRecognitionBackend: MacSpeechRecognitionBackend {
    private var activeStopper: (@MainActor () async -> Void)?
    private var activeCanceller: (@MainActor () async -> Void)?

    func requestPermissions() async -> MacDictationPermissionKind? {
        switch AVAudioApplication.shared.recordPermission {
        case .granted:
            break
        case .denied:
            return .microphone
        case .undetermined:
            let granted = await AVAudioApplication.requestRecordPermission()
            if !granted { return .microphone }
        @unknown default:
            return .microphone
        }

        switch SFSpeechRecognizer.authorizationStatus() {
        case .authorized:
            return nil
        case .denied, .restricted:
            return .speechRecognition
        case .notDetermined:
            let resolved = await withCheckedContinuation { (cont: CheckedContinuation<SFSpeechRecognizerAuthorizationStatus, Never>) in
                SFSpeechRecognizer.requestAuthorization { status in
                    cont.resume(returning: status)
                }
            }
            return resolved == .authorized ? nil : .speechRecognition
        @unknown default:
            return .speechRecognition
        }
    }

    func start(
        locale: Locale,
        onEvent: @escaping @MainActor @Sendable (MacSpeechRecognitionEvent) -> Void,
        onError: @escaping @MainActor @Sendable (MacSpeechRecognitionError) -> Void
    ) async throws {
        await cancel()

        if #available(macOS 26.0, *) {
            if try await tryStartSpeechAnalyzer(locale: locale, onEvent: onEvent, onError: onError) {
                return
            }
        }

        try await startLegacyOnDeviceRecognizer(locale: locale, onEvent: onEvent, onError: onError)
    }

    func stop() async {
        let stopper = activeStopper
        activeStopper = nil
        activeCanceller = nil
        await stopper?()
    }

    func cancel() async {
        let canceller = activeCanceller
        activeStopper = nil
        activeCanceller = nil
        await canceller?()
    }

    // MARK: - macOS 26+ SpeechAnalyzer Tier

    @available(macOS 26.0, *)
    private func tryStartSpeechAnalyzer(
        locale: Locale,
        onEvent: @escaping @MainActor @Sendable (MacSpeechRecognitionEvent) -> Void,
        onError: @escaping @MainActor @Sendable (MacSpeechRecognitionError) -> Void
    ) async throws -> Bool {
        guard SpeechTranscriber.isAvailable,
              let matchedLocale = await SpeechTranscriber.supportedLocale(equivalentTo: locale) else {
            return false
        }
        let installed = await SpeechTranscriber.installedLocales
        let isInstalled = installed.contains(matchedLocale)
            || installed.contains { $0.identifier == matchedLocale.identifier }
        guard isInstalled else {
            return false
        }

        let transcriber = SpeechTranscriber(locale: matchedLocale, preset: .progressiveTranscription)
        let engine = AVAudioEngine()
        let inputNode = engine.inputNode
        let inputFormat = inputNode.outputFormat(forBus: 0)
        try MacAudioInputFormatGuard.validate(channelCount: inputFormat.channelCount, sampleRate: inputFormat.sampleRate)

        let targetFormat = await SpeechAnalyzer.bestAvailableAudioFormat(
            compatibleWith: [transcriber],
            considering: inputFormat
        ) ?? inputFormat

        let analyzer = SpeechAnalyzer(modules: [transcriber])
        try await analyzer.prepareToAnalyze(in: targetFormat)

        let (stream, continuation) = AsyncStream.makeStream(of: AnalyzerInput.self)
        let tapBridge = MacModernAudioTapBridge(
            sourceFormat: inputFormat,
            targetFormat: targetFormat,
            continuation: continuation,
            onLevel: { level in
                Task { @MainActor in
                    onEvent(.audioLevel(level))
                }
            }
        )

        inputNode.installTap(onBus: 0, bufferSize: 1024, format: inputFormat) { buffer, _ in
            tapBridge.handle(buffer: buffer)
        }

        do {
            engine.prepare()
            try engine.start()
            try await analyzer.start(inputSequence: stream)
        } catch {
            inputNode.removeTap(onBus: 0)
            engine.stop()
            continuation.finish()
            await analyzer.cancelAndFinishNow()
            throw MacSpeechRecognitionError.failed(error.localizedDescription)
        }

        let resultsTask = Task { @MainActor in
            var committed = ""
            var lastEmitted = ""
            do {
                for try await result in transcriber.results {
                    let segment = String(result.text.characters)
                    if result.isFinal {
                        committed = Self.appendSegment(committed, segment)
                        lastEmitted = committed
                        onEvent(.final(committed))
                    } else {
                        let combined = Self.appendSegment(committed, segment)
                        lastEmitted = combined
                        onEvent(.partial(combined))
                    }
                }
                if !lastEmitted.isEmpty {
                    onEvent(.final(lastEmitted))
                }
            } catch is CancellationError {
                // Normal cancellation.
            } catch {
                onError(.failed(error.localizedDescription))
            }
        }

        activeStopper = {
            inputNode.removeTap(onBus: 0)
            engine.stop()
            continuation.finish()
            do {
                try await analyzer.finalizeAndFinishThroughEndOfInput()
            } catch {
                await analyzer.cancelAndFinishNow()
            }
            _ = await resultsTask.result
        }

        activeCanceller = {
            inputNode.removeTap(onBus: 0)
            engine.stop()
            continuation.finish()
            resultsTask.cancel()
            await analyzer.cancelAndFinishNow()
        }

        return true
    }

    // MARK: - macOS 14+ Legacy On-Device SFSpeechRecognizer Tier

    private func startLegacyOnDeviceRecognizer(
        locale: Locale,
        onEvent: @escaping @MainActor @Sendable (MacSpeechRecognitionEvent) -> Void,
        onError: @escaping @MainActor @Sendable (MacSpeechRecognitionError) -> Void
    ) async throws {
        guard let recognizer = SFSpeechRecognizer(locale: locale), recognizer.isAvailable else {
            throw MacSpeechRecognitionError.unavailable("On-device speech recognition is currently unavailable.")
        }
        guard recognizer.supportsOnDeviceRecognition else {
            throw MacSpeechRecognitionError.unavailable(
                "On-device speech recognition is not installed for \(locale.identifier) on this Mac."
            )
        }

        let engine = AVAudioEngine()
        let inputNode = engine.inputNode
        let format = inputNode.outputFormat(forBus: 0)
        try MacAudioInputFormatGuard.validate(channelCount: format.channelCount, sampleRate: format.sampleRate)

        let request = SFSpeechAudioBufferRecognitionRequest()
        request.requiresOnDeviceRecognition = true
        request.shouldReportPartialResults = true
        request.addsPunctuation = true

        let bridge = MacLegacyAudioTapBridge(request: request) { level in
            Task { @MainActor in
                onEvent(.audioLevel(level))
            }
        }
        inputNode.installTap(onBus: 0, bufferSize: 1024, format: format) { buffer, _ in
            bridge.handle(buffer: buffer)
        }

        do {
            engine.prepare()
            try engine.start()
        } catch {
            inputNode.removeTap(onBus: 0)
            engine.stop()
            request.endAudio()
            throw MacSpeechRecognitionError.failed(error.localizedDescription)
        }

        let waiter = MacFinalizationWaiter()
        let recognitionTask = recognizer.recognitionTask(with: request) { result, error in
            let transcript = result?.bestTranscription.formattedString
            let isFinal = result?.isFinal ?? false
            let errorMessage = error?.localizedDescription
            Task { @MainActor in
                if let transcript {
                    if isFinal {
                        onEvent(.final(transcript))
                        await waiter.finish()
                    } else {
                        onEvent(.partial(transcript))
                    }
                } else if isFinal {
                    await waiter.finish()
                }
                if let errorMessage, !isFinal {
                    await waiter.finish()
                    onError(.failed(errorMessage))
                }
            }
        }

        activeStopper = {
            inputNode.removeTap(onBus: 0)
            engine.stop()
            request.endAudio()
            await waiter.wait(timeout: .milliseconds(1200))
            recognitionTask.finish()
        }

        activeCanceller = {
            inputNode.removeTap(onBus: 0)
            engine.stop()
            request.endAudio()
            recognitionTask.cancel()
            await waiter.finish()
        }
    }

    nonisolated static func appendSegment(_ base: String, _ segment: String) -> String {
        let trimmedSeg = segment.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedSeg.isEmpty else { return base }
        if base.isEmpty { return trimmedSeg }
        let trimmedBase = base.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmedBase.isEmpty { return trimmedSeg }
        if let first = trimmedSeg.first, ",.!?;:)]}".contains(first) {
            return trimmedBase + trimmedSeg
        }
        return trimmedBase + " " + trimmedSeg
    }
}

@available(macOS 26.0, *)
private final class MacModernAudioTapBridge: @unchecked Sendable {
    private let lock = OSAllocatedUnfairLock<UInt64>(initialState: 0)
    private let converter: AVAudioConverter?
    private let targetFormat: AVAudioFormat
    private let continuation: AsyncStream<AnalyzerInput>.Continuation
    private let onLevel: @Sendable (Float) -> Void

    init(
        sourceFormat: AVAudioFormat,
        targetFormat: AVAudioFormat,
        continuation: AsyncStream<AnalyzerInput>.Continuation,
        onLevel: @escaping @Sendable (Float) -> Void
    ) {
        self.targetFormat = targetFormat
        self.continuation = continuation
        self.onLevel = onLevel
        if sourceFormat != targetFormat {
            self.converter = AVAudioConverter(from: sourceFormat, to: targetFormat)
        } else {
            self.converter = nil
        }
    }

    func handle(buffer: AVAudioPCMBuffer) {
        let level = MacAudioInputFormatGuard.normalizedRMSLevel(from: buffer)
        let emitLevel = lock.withLock { count -> Bool in
            count &+= 1
            return count % 3 == 0
        }
        if emitLevel {
            onLevel(level)
        }

        if let converter {
            let ratio = targetFormat.sampleRate / max(1, buffer.format.sampleRate)
            let outCapacity = AVAudioFrameCount(max(1, Double(buffer.frameLength) * ratio + 64))
            guard let converted = AVAudioPCMBuffer(pcmFormat: targetFormat, frameCapacity: outCapacity) else {
                return
            }
            var error: NSError?
            let consumed = OSAllocatedUnfairLock<Bool>(initialState: false)
            converter.convert(to: converted, error: &error) { _, outStatus in
                let already = consumed.withLock { flag -> Bool in
                    let prev = flag
                    flag = true
                    return prev
                }
                if already {
                    outStatus.pointee = .noDataNow
                    return nil
                }
                outStatus.pointee = .haveData
                return buffer
            }
            if error == nil && converted.frameLength > 0 {
                continuation.yield(AnalyzerInput(buffer: converted))
            }
        } else {
            continuation.yield(AnalyzerInput(buffer: buffer))
        }
    }
}

private final class MacLegacyAudioTapBridge: @unchecked Sendable {
    private let lock = OSAllocatedUnfairLock<UInt64>(initialState: 0)
    private let request: SFSpeechAudioBufferRecognitionRequest
    private let onLevel: @Sendable (Float) -> Void

    init(
        request: SFSpeechAudioBufferRecognitionRequest,
        onLevel: @escaping @Sendable (Float) -> Void
    ) {
        self.request = request
        self.onLevel = onLevel
    }

    func handle(buffer: AVAudioPCMBuffer) {
        request.append(buffer)
        let level = MacAudioInputFormatGuard.normalizedRMSLevel(from: buffer)
        let emitLevel = lock.withLock { count -> Bool in
            count &+= 1
            return count % 3 == 0
        }
        if emitLevel {
            onLevel(level)
        }
    }
}

private actor MacFinalizationWaiter {
    private var finished = false
    private var continuations: [CheckedContinuation<Void, Never>] = []

    func finish() {
        guard !finished else { return }
        finished = true
        let pending = continuations
        continuations.removeAll()
        for cont in pending {
            cont.resume()
        }
    }

    func wait(timeout: Duration) async {
        if finished { return }
        let timeoutTask = Task {
            try? await Task.sleep(for: timeout)
            self.finish()
        }
        await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
            if finished {
                cont.resume()
            } else {
                continuations.append(cont)
            }
        }
        timeoutTask.cancel()
    }
}

/// Strictly on-device dictation controller for `AgentChatPaneView`, staging partials in a
/// dedicated preview strip above `AgentMacComposerTextView` and committing non-destructively
/// into `draftText` only upon stop/confirm (never overwriting selection/undo mid-dictation and
/// never auto-sending).
@MainActor
final class MacDictationController: ObservableObject {
    @Published private(set) var state: MacDictationState = .idle
    @Published private(set) var activePane: PaneKey? = nil
    @Published private(set) var audioLevel: Float = 0
    private(set) var observedPane: PaneKey? = nil

    private let backend: MacSpeechRecognitionBackend
    private var sessionID = UUID()
    private var latestTranscript = ""

    init(backend: MacSpeechRecognitionBackend? = nil) {
        self.backend = backend ?? AppleMacSpeechRecognitionBackend()
    }

    /// Non-destructive merge preserving existing draft text and `@file` mentions.
    nonisolated static func mergeDictatedText(_ dictated: String, into existingDraft: String) -> String {
        let cleaned = dictated.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !cleaned.isEmpty else { return existingDraft }
        let trimmedExisting = existingDraft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedExisting.isEmpty else { return cleaned }
        if existingDraft.hasSuffix(" ") || existingDraft.hasSuffix("\n") {
            return existingDraft + cleaned
        }
        return existingDraft + " " + cleaned
    }

    static func openSystemPrivacySettings(for kind: MacDictationPermissionKind) {
        let urlString: String
        switch kind {
        case .microphone:
            urlString = "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
        case .speechRecognition:
            urlString = "x-apple.systempreferences:com.apple.preference.security?Privacy_SpeechRecognition"
        }
        if let url = URL(string: urlString) {
            NSWorkspace.shared.open(url)
        }
    }

    func start(pane: PaneKey, locale: Locale = .current) async {
        if state.isActive {
            await cancel()
        }

        let currentSession = UUID()
        sessionID = currentSession
        activePane = pane
        observedPane = pane
        latestTranscript = ""
        audioLevel = 0
        state = .requestingPermission

        if let denied = await backend.requestPermissions() {
            guard sessionID == currentSession else { return }
            activePane = nil
            state = .permissionDenied(denied)
            return
        }
        guard sessionID == currentSession else { return }

        do {
            try await backend.start(
                locale: locale,
                onEvent: { [weak self] event in
                    guard let self, self.sessionID == currentSession else { return }
                    self.handleEvent(event)
                },
                onError: { [weak self] error in
                    guard let self, self.sessionID == currentSession else { return }
                    self.handleError(error)
                }
            )
            guard sessionID == currentSession else {
                await backend.cancel()
                return
            }
            if case .requestingPermission = state {
                state = .listening(partial: latestTranscript)
            }
        } catch let error as MacSpeechRecognitionError {
            guard sessionID == currentSession else { return }
            activePane = nil
            audioLevel = 0
            applyError(error)
        } catch {
            guard sessionID == currentSession else { return }
            activePane = nil
            audioLevel = 0
            state = .failed(error.localizedDescription)
        }
    }

    @discardableResult
    func stop(expectedPane: PaneKey? = nil) async -> String? {
        if let expectedPane, activePane != expectedPane {
            return nil
        }
        guard state.isActive else { return nil }

        let stoppingSession = sessionID
        state = .finalizing
        await backend.stop()

        guard sessionID == stoppingSession else { return nil }
        let finalized = latestTranscript.trimmingCharacters(in: .whitespacesAndNewlines)
        sessionID = UUID()
        activePane = nil
        audioLevel = 0
        state = .idle
        latestTranscript = ""
        return finalized.isEmpty ? nil : finalized
    }

    @discardableResult
    func stopAndCommit(
        expectedPane: PaneKey,
        currentPane: @MainActor () -> PaneKey?,
        applyMergedText: @MainActor (String) -> Void,
        onFocus: @MainActor () -> Void = {}
    ) async -> Bool {
        guard let finalized = await stop(expectedPane: expectedPane) else { return false }
        guard currentPane() == expectedPane else { return false }
        applyMergedText(finalized)
        onFocus()
        return true
    }

    func setObservedPane(_ pane: PaneKey?) {
        observedPane = pane
    }

    func cancel() async {
        let hadActive = activePane != nil || state.isActive
        sessionID = UUID()
        activePane = nil
        latestTranscript = ""
        audioLevel = 0
        if state != .idle {
            state = .idle
        }
        if hadActive {
            await backend.cancel()
        }
    }

    func dismissError() {
        if !state.isActive {
            state = .idle
        }
    }

    func cancelIfPaneChanged(to newPane: PaneKey) async {
        guard activePane != nil, activePane != newPane else { return }
        await cancel()
    }

    private func handleEvent(_ event: MacSpeechRecognitionEvent) {
        switch event {
        case .partial(let text):
            switch state {
            case .listening, .requestingPermission:
                latestTranscript = text
                state = .listening(partial: text)
            case .finalizing, .idle, .permissionDenied, .unavailable, .failed:
                return
            }
        case .final(let text):
            let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty {
                latestTranscript = trimmed
            }
            if case .listening = state {
                state = .listening(partial: latestTranscript)
            }
        case .audioLevel(let level):
            audioLevel = min(1, max(0, level))
        }
    }

    private func handleError(_ error: MacSpeechRecognitionError) {
        if case .finalizing = state, !latestTranscript.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return
        }
        let errorSession = sessionID
        Task { @MainActor [weak self] in
            guard let self, self.sessionID == errorSession else { return }
            await self.backend.cancel()
            guard self.sessionID == errorSession else { return }
            self.sessionID = UUID()
            self.activePane = nil
            self.audioLevel = 0
            self.latestTranscript = ""
            self.applyError(error)
        }
    }

    private func applyError(_ error: MacSpeechRecognitionError) {
        switch error {
        case .permissionDenied(let kind):
            state = .permissionDenied(kind)
        case .unavailable(let reason):
            state = .unavailable(reason)
        case .failed(let message):
            state = .failed(message)
        }
    }
}
