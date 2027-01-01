#if DEBUG
import CoreGraphics
import CoreVideo
import Foundation
import LiveKit
import SwiftUI

/// A camera that draws its picture instead of filming: on the simulator, which has none, and with
/// `-RingDevMedia YES`. Its picture moves, and says which camera it stands for, so that a still
/// frame, a mirrored one and a flipped camera can be told apart. Compiled out of Release.
@MainActor
enum DevCamera {
    static var isUsed: Bool {
        #if targetEnvironment(simulator)
        true
        #else
        DevHooks.devMedia
        #endif
    }

    private static var backCameras: Set<ObjectIdentifier> = []

    static func makeTrack() async -> LocalVideoTrack {
        let track = await LocalVideoTrack.createBufferTrack(
            name: "camera", source: .camera, options: BufferCaptureOptions(dimensions: .h720_169, fps: 15))
        if let camera = track.capturer as? BufferCapturer { film(camera) }
        return track
    }

    static func isFront(_ camera: BufferCapturer) -> Bool { !backCameras.contains(ObjectIdentifier(camera)) }

    static func flip(_ camera: BufferCapturer) {
        let id = ObjectIdentifier(camera)
        if backCameras.remove(id) == nil { backCameras.insert(id) }
    }

    /// Draws while the camera runs, until its track is gone.
    private static func film(_ camera: BufferCapturer) {
        let id = ObjectIdentifier(camera)
        Task { @MainActor [weak camera] in
            var step = 0
            while let running = camera {
                if running.captureState == .started, let picture = draw(step: step, front: isFront(running)) {
                    running.capture(picture)
                    step += 1
                }
                try? await Task.sleep(for: .milliseconds(66))
            }
            backCameras.remove(id)
        }
    }

    /// A drawn screen, for sharing one without the system's picker. Until the task is cancelled.
    static func drawScreen(on capturer: BufferCapturer) -> Task<Void, Never> {
        Task { @MainActor [weak capturer] in
            var step = 0
            while !Task.isCancelled, let running = capturer {
                if let picture = draw(step: step, size: CGSize(width: 1920, height: 1080), title: "Shared screen",
                                      color: CGColor(red: 0.20, green: 0.22, blue: 0.44, alpha: 1)) { running.capture(picture) }
                step += 1
                try? await Task.sleep(for: .milliseconds(66))
            }
        }
    }

    /// Upright on a phone, wide on iPad and Mac.
    private static var size: CGSize {
        #if os(iOS)
        if UIDevice.current.userInterfaceIdiom == .phone { return CGSize(width: 720, height: 1280) }
        #endif
        return CGSize(width: 1280, height: 720)
    }

    private static func draw(step: Int, front: Bool) -> CVPixelBuffer? {
        draw(step: step, size: size, title: front ? "Front camera" : "Back camera",
             color: front ? CGColor(red: 0.16, green: 0.30, blue: 0.36, alpha: 1) : CGColor(red: 0.36, green: 0.24, blue: 0.16, alpha: 1))
    }

    private static func draw(step: Int, size: CGSize, title: String, color: CGColor) -> CVPixelBuffer? {
        var buffer: CVPixelBuffer?
        let attributes = [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary
        CVPixelBufferCreate(nil, Int(size.width), Int(size.height), kCVPixelFormatType_32BGRA, attributes, &buffer)
        guard let buffer else { return nil }
        CVPixelBufferLockBaseAddress(buffer, [])
        defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
        guard let context = CGContext(
            data: CVPixelBufferGetBaseAddress(buffer), width: Int(size.width), height: Int(size.height), bitsPerComponent: 8,
            bytesPerRow: CVPixelBufferGetBytesPerRow(buffer), space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGImageAlphaInfo.premultipliedFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue) else { return nil }
        context.setFillColor(color)
        context.fill(CGRect(origin: .zero, size: size))
        let angle = Double(step) / 15
        let center = CGPoint(x: size.width * (0.5 + 0.28 * cos(angle)), y: size.height * (0.5 + 0.28 * sin(angle)))
        context.setFillColor(CGColor(red: 0.93, green: 0.91, blue: 0.88, alpha: 1))
        context.fillEllipse(in: CGRect(x: center.x - 70, y: center.y - 70, width: 140, height: 140))
        let text = NSAttributedString(string: title, attributes: [
            NSAttributedString.Key(kCTFontAttributeName as String): CTFontCreateWithName("Helvetica" as CFString, 84, nil),
            NSAttributedString.Key(kCTForegroundColorAttributeName as String): CGColor(red: 1, green: 1, blue: 1, alpha: 1),
        ])
        context.textPosition = CGPoint(x: size.width / 2 - 250, y: size.height / 2)
        CTLineDraw(CTLineCreateWithAttributedString(text), context)
        return buffer
    }
}
#endif
