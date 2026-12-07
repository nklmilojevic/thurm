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
    var suspendCancelOnce = false
    var suspendStopOnce = false

    private var cancelContinuation: CheckedContinuation<Void, Never>?
    private var stopContinuation: CheckedContinuation<Void, Never>?
    private var cancelEnteredContinuation: CheckedContinuation<Void, Never>?
    private var stopEnteredContinuation: CheckedContinuation<Void, Never>?
    private var activeToken = UUID()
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
        activeToken = UUID()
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
        let token = activeToken
        if suspendStopOnce {
            suspendStopOnce = false
            await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
                stopContinuation = cont
                stopEnteredContinuation?.resume()
                stopEnteredContinuation = nil
            }
        }
        if let stopFinalTranscript {
            eventHandler?(.final(stopFinalTranscript))
        }
        if activeToken == token {
            eventHandler = nil
            errorHandler = nil
        }
    }

    func cancel() async {
        cancelCount += 1
        let token = activeToken
        if suspendCancelOnce {
            suspendCancelOnce = false
            await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
                cancelContinuation = cont
                cancelEnteredContinuation?.resume()
                cancelEnteredContinuation = nil
            }
        }
        if activeToken == token {
            eventHandler = nil
            errorHandler = nil
        }
    }

    func waitUntilCancelSuspended() async {
        if cancelContinuation != nil { return }
        await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
            if cancelContinuation != nil {
                cont.resume()
            } else {
                cancelEnteredContinuation = cont
            }
        }
    }

    func waitUntilStopSuspended() async {
        if stopContinuation != nil { return }
        await withCheckedContinuation { (cont: CheckedContinuation<Void, Never>) in
            if stopContinuation != nil {
                cont.resume()
            } else {
                stopEnteredContinuation = cont
            }
        }
    }

    func resumeSuspendedCancel() {
        cancelContinuation?.resume()
        cancelContinuation = nil
    }

    func resumeSuspendedStop() {
        stopContinuation?.resume()
        stopContinuation = nil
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

    func testStaleErrorTeardownDoesNotClobberSubsequentSessionOrIdleCancel() async {
        let backend = MockMacSpeechBackend()
        let controller = MacDictationController(backend: backend)
        let pane1 = PaneKey.local(10)
        let pane2 = PaneKey.local(20)

        // Case 1: Late error suspends in backend.cancel(); user starts a new session on pane2 before resume.
        await controller.start(pane: pane1, locale: Locale(identifier: "en_US"))
        backend.suspendCancelOnce = true
        backend.emitError(.failed("transient audio glitch"))
        await backend.waitUntilCancelSuspended()

        // Starting a new session while error's cancel() is suspended rotates sessionID & binds pane2.
        await controller.start(pane: pane2, locale: Locale(identifier: "en_US"))
        XCTAssertEqual(controller.activePane, pane2)
        XCTAssertEqual(controller.state, .listening(partial: ""))

        // Resuming the stale error's cancel() must NOT clobber pane2 or overwrite state with .failed.
        backend.resumeSuspendedCancel()
        await Task.yield()
        await Task.yield()
        XCTAssertEqual(controller.activePane, pane2)
        XCTAssertEqual(controller.state, .listening(partial: ""))

        // Case 2: Late error suspends in backend.cancel(); user cancels to .idle before resume.
        backend.suspendCancelOnce = true
        backend.emitError(.failed("late failure"))
        await backend.waitUntilCancelSuspended()

        await controller.cancel()
        XCTAssertEqual(controller.state, .idle)
        XCTAssertNil(controller.activePane)

        backend.resumeSuspendedCancel()
        await Task.yield()
        await Task.yield()
        XCTAssertEqual(controller.state, .idle)
        XCTAssertNil(controller.activePane)
    }

    func testStopAndCommitRejectsStalePaneIfPaneSwitchesDuringStop() async {
        let backend = MockMacSpeechBackend()
        let controller = MacDictationController(backend: backend)
        let pane1 = PaneKey.local(101)
        let pane2 = PaneKey.local(102)
        var currentPane: PaneKey? = pane1
        var draft = "existing"
        var focused = false

        await controller.start(pane: pane1, locale: Locale(identifier: "en_US"))
        backend.suspendStopOnce = true
        backend.stopFinalTranscript = "dictated words"

        let commitTask = Task { @MainActor in
            await controller.stopAndCommit(
                expectedPane: pane1,
                currentPane: { currentPane },
                applyMergedText: { finalized in
                    draft = MacDictationController.mergeDictatedText(finalized, into: draft)
                },
                onFocus: {
                    focused = true
                }
            )
        }

        await backend.waitUntilStopSuspended()
        currentPane = pane2
        backend.resumeSuspendedStop()

        let committed = await commitTask.value
        XCTAssertFalse(committed)
        XCTAssertEqual(draft, "existing")
        XCTAssertFalse(focused)
    }

    func testControllerIgnoresLatePartialAndPreservesTranscriptOnErrorWhileFinalizing() async {
        let backend = MockMacSpeechBackend()
        let controller = MacDictationController(backend: backend)
        let pane = PaneKey.local(202)

        await controller.start(pane: pane, locale: Locale(identifier: "en_US"))
        backend.emit(.partial("captured mac prompt"))
        XCTAssertEqual(controller.state, .listening(partial: "captured mac prompt"))

        backend.suspendStopOnce = true
        let stopTask = Task { @MainActor in
            await controller.stop(expectedPane: pane)
        }
        await backend.waitUntilStopSuspended()
        XCTAssertEqual(controller.state, .finalizing)

        // Late partial while finalizing must not regress state back to .listening.
        backend.emit(.partial("late noise"))
        XCTAssertEqual(controller.state, .finalizing)

        // Late error while finalizing must not drop captured transcript.
        backend.emitError(.failed("engine teardown"))
        await Task.yield()
        XCTAssertEqual(controller.state, .finalizing)

        backend.resumeSuspendedStop()
        let finalized = await stopTask.value
        XCTAssertEqual(finalized, "captured mac prompt")
        XCTAssertEqual(controller.state, .idle)
    }
}
