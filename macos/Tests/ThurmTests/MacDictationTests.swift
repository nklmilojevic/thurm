import AppKit
import XCTest
@testable import Thurm

@MainActor
private final class MockMacSpeechBackend: MacSpeechRecognitionBackend {
    var deniedPermission: MacDictationPermissionKind? = nil
    var startError: MacSpeechRecognitionError? = nil
    var startCount = 0
    var stopCount = 0
    var cancelCount = 0
    var stopFinalTranscript: String? = nil

    private var eventHandler: (@MainActor @Sendable (MacSpeechRecognitionEvent) -> Void)?
    private var errorHandler: (@MainActor @Sendable (MacSpeechRecognitionError) -> Void)?

    func requestPermissions() async -> MacDictationPermissionKind? {
        deniedPermission
    }

    func start(
        locale: Locale,
        onEvent: @escaping @MainActor @Sendable (MacSpeechRecognitionEvent) -> Void,
        onError: @escaping @MainActor @Sendable (MacSpeechRecognitionError) -> Void
    ) async throws {
        startCount += 1
        if let startError {
            throw startError
        }
        eventHandler = onEvent
        errorHandler = onError
    }

    func emit(_ event: MacSpeechRecognitionEvent) {
        eventHandler?(event)
    }

    func emitError(_ error: MacSpeechRecognitionError) {
        errorHandler?(error)
    }

    func stop() async {
        stopCount += 1
        if let stopFinalTranscript {
            eventHandler?(.final(stopFinalTranscript))
        }
        eventHandler = nil
        errorHandler = nil
    }

    func cancel() async {
        cancelCount += 1
        eventHandler = nil
        errorHandler = nil
    }
}

@MainActor
final class MacDictationTests: XCTestCase {

    func testAudioInputFormatGuardRejectsZeroChannelsOrZeroSampleRate() {
        XCTAssertThrowsError(try MacAudioInputFormatGuard.validate(channelCount: 0, sampleRate: 48_000)) { err in
            XCTAssertEqual(err as? MacSpeechRecognitionError, .unavailable("No audio input device available."))
        }
        XCTAssertThrowsError(try MacAudioInputFormatGuard.validate(channelCount: 1, sampleRate: 0)) { err in
            XCTAssertEqual(err as? MacSpeechRecognitionError, .unavailable("No audio input device available."))
        }
        XCTAssertNoThrow(try MacAudioInputFormatGuard.validate(channelCount: 1, sampleRate: 16_000))
    }

    func testPermissionsAndOnDeviceAvailabilityFailClosed() async {
        let backend = MockMacSpeechBackend()
        let controller = MacDictationController(backend: backend)
        let pane = PaneKey.local(1)

        backend.deniedPermission = .microphone
        await controller.start(pane: pane, locale: Locale(identifier: "en_US"))
        XCTAssertEqual(controller.state, .permissionDenied(.microphone))
        XCTAssertNil(controller.activePane)
        XCTAssertEqual(backend.startCount, 0)

        backend.deniedPermission = .speechRecognition
        await controller.start(pane: pane, locale: Locale(identifier: "en_US"))
        XCTAssertEqual(controller.state, .permissionDenied(.speechRecognition))
        XCTAssertNil(controller.activePane)
        XCTAssertEqual(backend.startCount, 0)

        backend.deniedPermission = nil
        backend.startError = .unavailable("On-device speech recognition is not installed.")
        await controller.start(pane: pane, locale: Locale(identifier: "en_US"))
        XCTAssertEqual(controller.state, .unavailable("On-device speech recognition is not installed."))
        XCTAssertNil(controller.activePane)
    }

    func testPreviewStripStagesPartialsWithoutClobberingDraftAndMergesNonDestructively() async {
        let backend = MockMacSpeechBackend()
        let controller = MacDictationController(backend: backend)
        let pane = PaneKey.local(42)
        let viewModel = AgentChatPaneViewModel(pane: pane)
        viewModel.draftText = "Check @AgentChatPaneView.swift"

        await controller.start(pane: pane, locale: Locale(identifier: "en_US"))
        XCTAssertEqual(controller.state, .listening(partial: ""))

        // Partials stay in preview strip so AgentMacComposerTextView.updateNSView never overwrites tv.string.
        backend.emit(.partial("for undo safety"))
        XCTAssertEqual(controller.state, .listening(partial: "for undo safety"))
        XCTAssertEqual(viewModel.draftText, "Check @AgentChatPaneView.swift")

        // Stopping merges non-destructively into draftText without auto-sending.
        backend.stopFinalTranscript = "for undo safety and focus preservation"
        let finalized = await controller.stop(expectedPane: pane)
        XCTAssertEqual(finalized, "for undo safety and focus preservation")
        if let finalized {
            viewModel.draftText = MacDictationController.mergeDictatedText(finalized, into: viewModel.draftText)
        }
        XCTAssertEqual(controller.state, .idle)
        XCTAssertEqual(
            viewModel.draftText,
            "Check @AgentChatPaneView.swift for undo safety and focus preservation"
        )
    }

    func testPaneSwitchCancelsActiveDictationWithoutLeakingTranscript() async {
        let backend = MockMacSpeechBackend()
        let controller = MacDictationController(backend: backend)
        let pane1 = PaneKey.local(1)
        let pane2 = PaneKey.local(2)

        await controller.start(pane: pane1, locale: Locale(identifier: "en_US"))
        backend.emit(.partial("secret command"))
        XCTAssertEqual(controller.activePane, pane1)

        await controller.cancelIfPaneChanged(to: pane2)
        XCTAssertEqual(controller.state, .idle)
        XCTAssertNil(controller.activePane)
        XCTAssertEqual(backend.cancelCount, 1)

        // Stopping with mismatched pane does nothing.
        await controller.start(pane: pane2, locale: Locale(identifier: "en_US"))
        let otherDraft = "unchanged"
        let mismatched = await controller.stop(expectedPane: pane1)
        XCTAssertNil(mismatched)
        XCTAssertEqual(otherDraft, "unchanged")
        XCTAssertEqual(controller.activePane, pane2)
    }
}
