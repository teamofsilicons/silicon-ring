import AVFoundation
import Foundation
import LiveKit
#if canImport(ScreenCaptureKit)
import ScreenCaptureKit
#endif
#if os(macOS)
import AppKit
#endif

/// This device's screen, or one window of a Mac, as the call sees it. The person chooses it in the
/// system's own picker, which is also how they allow it: Ring sees nothing else of the screen, and
/// asks for no access of its own.
@MainActor
final class SharedScreen {
    /// At most 1920x1080 at 15 fps: sharp text matters more than smooth movement. Without the
    /// screen's sound, which the server refuses.
    nonisolated static let longSide: CGFloat = 1920
    nonisolated static let shortSide: CGFloat = 1080
    nonisolated static let fps = 15

    /// VP8, like the camera, with a smaller copy of 1280x720 for who shows it small.
    static let publishOptions = VideoPublishOptions(
        screenShareEncoding: VideoParameters.presetScreenShareH1080FPS15.encoding, simulcast: true,
        screenShareSimulcastLayers: [.presetScreenShareH720FPS15], preferredCodec: .vp8, degradationPreference: .maintainResolution)

    let track: LocalVideoTrack
    /// Ended from outside Ring: in the system's own controls, or because the window was closed.
    var onEnded: (() -> Void)?
    private var stopSource: (() -> Void)?

    private init(track: LocalVideoTrack) {
        self.track = track
    }

    /// Lets go of the screen. Idempotent.
    func stop() {
        onEnded = nil
        stopSource?()
        stopSource = nil
    }

    private static func makeTrack() async -> (LocalVideoTrack, BufferCapturer)? {
        let track = await LocalVideoTrack.createBufferTrack(
            source: .screenShareVideo, options: BufferCaptureOptions(dimensions: .h1080_169, fps: fps))
        guard let capturer = track.capturer as? BufferCapturer else { return nil }
        return (track, capturer)
    }

    /// A Mac, and an iPhone or iPad from iOS 27 on. (Before that an iPhone shares its screen only
    /// through a separate broadcast extension.)
    static var isAvailable: Bool {
        #if DEBUG
        if DevCamera.isUsed { return true }
        #endif
        #if canImport(ScreenCaptureKit)
        if #available(iOS 27.0, macOS 14.0, *) { return true }
        #endif
        return false
    }

    /// The system's picker, then the chosen screen, running; nil when the person chose none.
    static func choose() async throws -> SharedScreen? {
        #if DEBUG && os(iOS)
        if DevCamera.isUsed {
            guard let (track, capturer) = await makeTrack() else { return nil }
            let screen = SharedScreen(track: track)
            let drawing = DevCamera.drawScreen(on: capturer)
            screen.stopSource = { drawing.cancel() }
            return screen
        }
        #endif
        #if canImport(ScreenCaptureKit)
        if #available(iOS 27.0, macOS 14.0, *) {
            guard let filter = try await chosen() else { return nil }
            guard let (track, capturer) = await makeTrack() else {
                ScreenPicker.shared.release()
                return nil
            }
            let screen = SharedScreen(track: track)
            let stream = ScreenStream(filter: filter.value, capturer: capturer)
            screen.stopSource = {
                stream.stop()
                ScreenPicker.shared.release()
            }
            stream.onEnded = { [weak screen] in
                Task { @MainActor in screen?.onEnded?() }
            }
            do {
                try await stream.start()
            } catch {
                screen.stop()
                throw error
            }
            return screen
        }
        #endif
        return nil
    }

    #if canImport(ScreenCaptureKit)
    @available(iOS 27.0, macOS 14.0, *)
    private static func chosen() async throws -> ChosenContent? {
        #if DEBUG && os(macOS)
        // Ring's own window, which needs neither the picker nor anybody's leave.
        if DevHooks.devMedia, #available(macOS 14.4, *) {
            let own = NSApp.windows.filter(\.isVisible).max { $0.frame.width * $0.frame.height < $1.frame.width * $1.frame.height }
            return try await SCShareableContent.currentProcess.windows.first { Int($0.windowID) == own?.windowNumber }
                .map { ChosenContent(value: SCContentFilter(desktopIndependentWindow: $0)) }
        }
        #endif
        return try await ScreenPicker.shared.choose()
    }
    #endif

    /// The size a screen of `size` pixels goes out in: as it is, or scaled down to fit.
    nonisolated static func fitted(_ size: CGSize) -> CGSize {
        guard size.width > 0, size.height > 0 else { return CGSize(width: longSide, height: shortSide) }
        let scale = min(1, longSide / max(size.width, size.height), shortSide / min(size.width, size.height))
        // Video takes even sizes only.
        func even(_ value: CGFloat) -> CGFloat { max(2, (value * scale / 2).rounded(.down) * 2) }
        return CGSize(width: even(size.width), height: even(size.height))
    }
}

#if canImport(ScreenCaptureKit)
/// Carries the system's answer from its own queue to the main actor: nothing else holds the filter.
@available(iOS 27.0, macOS 14.0, *)
private struct ChosenContent: @unchecked Sendable {
    let value: SCContentFilter
}

/// The system's picker: a screen, an app or a window on the Mac, the whole screen on iPhone and iPad.
@available(iOS 27.0, macOS 14.0, *)
@MainActor
private final class ScreenPicker: NSObject, SCContentSharingPickerObserver {
    static let shared = ScreenPicker()

    private var waiting: CheckedContinuation<ChosenContent?, any Error>?

    /// What the person chose, or nil when they closed the picker.
    func choose() async throws -> ChosenContent? {
        finish(.success(nil))
        let picker = SCContentSharingPicker.shared
        var configuration = SCContentSharingPickerConfiguration()
        #if os(macOS)
        configuration.allowedPickerModes = [.singleDisplay, .singleWindow, .singleApplication]
        configuration.allowsChangingSelectedContent = false
        picker.maximumStreamCount = 1
        #endif
        picker.defaultConfiguration = configuration
        picker.add(self)
        picker.isActive = true
        return try await withCheckedThrowingContinuation { continuation in
            waiting = continuation
            picker.present()
        }
    }

    /// Nothing is shared any more: the system takes Ring out of its own sharing menu.
    func release() {
        let picker = SCContentSharingPicker.shared
        picker.remove(self)
        picker.isActive = false
    }

    private func finish(_ result: Result<ChosenContent?, any Error>) {
        guard let waiting else { return }
        self.waiting = nil
        if case .success(.some) = result {} else { release() }
        waiting.resume(with: result)
    }

    nonisolated func contentSharingPicker(_ picker: SCContentSharingPicker, didUpdateWith filter: SCContentFilter, for stream: SCStream?) {
        let chosen = ChosenContent(value: filter)
        Task { @MainActor in self.finish(.success(chosen)) }
    }

    nonisolated func contentSharingPicker(_ picker: SCContentSharingPicker, didCancelFor stream: SCStream?) {
        Task { @MainActor in self.finish(.success(nil)) }
    }

    nonisolated func contentSharingPickerStartDidFailWithError(_ error: any Error) {
        Task { @MainActor in self.finish(.failure(error)) }
    }
}

/// Hands the chosen screen's pictures to the track. The system sends one only when something
/// changed; a still screen goes out again once a second, so that whoever comes onto the call, or asks
/// for another size, gets a picture too. Everything here runs on `queue`.
@available(iOS 27.0, macOS 14.0, *)
private final class ScreenStream: NSObject, SCStreamOutput, SCStreamDelegate, @unchecked Sendable {
    /// Set before `start`, and called at most once, when the stream ends by itself.
    var onEnded: (@Sendable () -> Void)?

    private let filter: SCContentFilter
    private let capturer: BufferCapturer
    private let queue = DispatchQueue(label: "com.teamofsilicons.ring.screen", qos: .userInteractive)
    private var stream: SCStream?
    private var repeater: DispatchSourceTimer?
    private var last: (picture: CVPixelBuffer, rotation: VideoRotation, at: ContinuousClock.Instant)?
    /// The content's own size, as the stream is set up for it.
    private var contentSize: CGSize

    init(filter: SCContentFilter, capturer: BufferCapturer) {
        self.filter = filter
        self.capturer = capturer
        let scale = CGFloat(filter.pointPixelScale)
        contentSize = CGSize(width: filter.contentRect.width * scale, height: filter.contentRect.height * scale)
    }

    func start() async throws {
        let stream = SCStream(filter: filter, configuration: configuration(), delegate: self)
        try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue: queue)
        queue.sync { self.stream = stream }
        DevLog.log("screen chosen, \(Int(contentSize.width))x\(Int(contentSize.height))")
        try await stream.startCapture()
        DevLog.log("screen capture started")
        queue.async { [weak self] in self?.startRepeating() }
        #if os(macOS)
        // A window that is set aside (by Stage Manager, say) sends nothing until it is brought back. It
        // is shared all the same, black until then.
        queue.asyncAfter(deadline: .now() + 0.7) { [weak self] in
            guard let self, self.stream != nil, last == nil, let picture = Self.blank(SharedScreen.fitted(contentSize)) else { return }
            DevLog.log("the window sends nothing yet")
            send(picture, rotation: ._0)
        }
        #endif
    }

    #if os(macOS)
    private static func blank(_ size: CGSize) -> CVPixelBuffer? {
        var picture: CVPixelBuffer?
        let attributes = [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary
        CVPixelBufferCreate(nil, Int(size.width), Int(size.height), kCVPixelFormatType_32BGRA, attributes, &picture)
        guard let picture else { return nil }
        CVPixelBufferLockBaseAddress(picture, [])
        memset(CVPixelBufferGetBaseAddress(picture), 0, CVPixelBufferGetBytesPerRow(picture) * CVPixelBufferGetHeight(picture))
        CVPixelBufferUnlockBaseAddress(picture, [])
        return picture
    }
    #endif

    func stop() {
        queue.async { [self] in
            onEnded = nil
            repeater?.cancel()
            repeater = nil
            last = nil
            guard let stream else { return }
            self.stream = nil
            stream.stopCapture { _ in }
        }
    }

    private func configuration() -> SCStreamConfiguration {
        let configuration = SCStreamConfiguration()
        let size = SharedScreen.fitted(contentSize)
        configuration.width = Int(size.width)
        configuration.height = Int(size.height)
        configuration.capturesAudio = false
        #if os(macOS)
        configuration.minimumFrameInterval = CMTime(value: 1, timescale: CMTimeScale(SharedScreen.fps))
        configuration.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        configuration.scalesToFit = true
        configuration.showsCursor = true
        #endif
        return configuration
    }

    private func startRepeating() {
        guard stream != nil, repeater == nil else { return }
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now() + 0.25, repeating: 0.25)
        timer.setEventHandler { [weak self] in
            guard let self, let last, last.at.duration(to: .now) >= .milliseconds(900) else { return }
            send(last.picture, rotation: last.rotation)
        }
        timer.resume()
        repeater = timer
    }

    private func send(_ picture: CVPixelBuffer, rotation: VideoRotation) {
        last = (picture, rotation, .now)
        capturer.capture(picture, rotation: rotation)
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen, self.stream === stream, sampleBuffer.isValid, let picture = sampleBuffer.imageBuffer,
              let info = (CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]])?.first,
              let status = (info[.status] as? Int).flatMap(SCFrameStatus.init(rawValue:)), status == .complete || status == .started else { return }
        #if os(macOS)
        followSize(info)
        send(picture, rotation: ._0)
        #else
        // iPhone and iPad send every change, up to 120 a second.
        if let last, last.at.duration(to: .now) < .milliseconds(1000 / SharedScreen.fps - 6) { return }
        send(picture, rotation: Self.rotation(info))
        #endif
    }

    #if os(macOS)
    /// A window that was resized: the picture takes its new shape, rather than black beside it.
    private func followSize(_ info: [SCStreamFrameInfo: Any]) {
        guard let value = info[.contentRect], let rect = CGRect(dictionaryRepresentation: value as! CFDictionary),
              let scale = info[.contentScale] as? CGFloat, let pixels = info[.scaleFactor] as? CGFloat, scale > 0 else { return }
        let size = CGSize(width: rect.width / scale * pixels, height: rect.height / scale * pixels)
        guard abs(size.width - contentSize.width) > 8 || abs(size.height - contentSize.height) > 8 else { return }
        contentSize = size
        stream?.updateConfiguration(configuration()) { _ in }
    }
    #else
    /// An iPhone's picture stays upright as the phone is held; held sideways, this says so.
    private static func rotation(_ info: [SCStreamFrameInfo: Any]) -> VideoRotation {
        switch (info[.videoOrientation] as? UInt32).flatMap(CGImagePropertyOrientation.init(rawValue:)) {
        case .right, .rightMirrored: ._90
        case .down, .downMirrored: ._180
        case .left, .leftMirrored: ._270
        default: ._0
        }
    }
    #endif

    func stream(_ stream: SCStream, didStopWithError error: any Error) {
        let ended = ObjectIdentifier(stream)
        queue.async { [self] in
            guard self.stream.map(ObjectIdentifier.init) == ended else { return }
            DevLog.log("screen sharing ended: \(error)")
            self.stream = nil
            repeater?.cancel()
            repeater = nil
            last = nil
            onEnded?()
            onEnded = nil
        }
    }
}
#endif
