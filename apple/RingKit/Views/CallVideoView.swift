import LiveKit
import SwiftUI

/// The call once a camera is on: everyone else in tiles, this person's own camera small in a
/// corner, and the last words said over the bottom. The Transcript button opens all of it, beside
/// the video where there is room and below it on a phone.
struct CallVideoView: View {
    var session: CallSession
    @State private var showsTranscript = false

    var body: some View {
        VStack(spacing: 8) {
            GeometryReader { geometry in
                let wide = geometry.size.width > 760
                let layout = wide ? AnyLayout(HStackLayout(spacing: 12)) : AnyLayout(VStackLayout(spacing: 8))
                layout {
                    stage
                    if showsTranscript {
                        TranscriptView(lines: session.visibleLines, myUUID: session.myUUID)
                            .padding(.horizontal, 8)
                            .frame(width: wide ? 320 : nil, height: wide ? nil : geometry.size.height * 0.4)
                            .transition(.opacity)
                    }
                }
            }
            if session.hasSilicon {
                Text(session.siliconsSee ? "Silicons on this call can see your video." : "Silicons hear this call but don't see video.")
                    .font(RingFont.ui(13))
                    .foregroundStyle(Palette.textMuted)
                    .multilineTextAlignment(.center)
            }
        }
        .padding(.horizontal, 12)
        .animation(.smooth(duration: 0.25), value: showsTranscript)
    }

    private var stage: some View {
        VideoGrid(people: session.others, cameras: session.remoteCameras, speaking: session.speakingUUIDs)
            .overlay(alignment: .bottom) { captions }
            .overlay {
                if let camera = session.localCamera { SelfView(camera: camera) }
            }
    }

    /// Above the names in the tiles' lower corners.
    private var captions: some View {
        HStack(alignment: .bottom, spacing: 8) {
            if !showsTranscript {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(session.visibleLines.filter { $0.style != .event }.suffix(2)) { line in
                        caption(line)
                    }
                }
                .animation(.smooth(duration: 0.25), value: session.visibleLines.last?.id)
            }
            Spacer(minLength: 0)
            Button {
                showsTranscript.toggle()
            } label: {
                Text("Transcript")
                    .pixelLabel(11, color: showsTranscript ? Palette.momentBackground : Palette.momentForeground)
                    .padding(.horizontal, 10)
                    .frame(height: 30)
                    .background(Capsule().fill(showsTranscript ? Palette.momentForeground : Palette.momentBackground.opacity(0.7)))
                    .contentShape(Rectangle().inset(by: -7))
            }
            .buttonStyle(PressScaleStyle())
            .accessibilityAddTraits(showsTranscript ? .isSelected : [])
            .accessibilityHint(showsTranscript ? "Closes the transcript" : "Opens the whole transcript")
        }
        .padding(.horizontal, 8)
        .padding(.bottom, 44)
    }

    private func caption(_ line: TranscriptLine) -> some View {
        let who = line.speaker.map { $0.uuid == session.myUUID ? "You" : $0.label } ?? "Someone"
        return Text("\(Text(who).font(RingFont.ui(15, .medium)))  \(line.text)")
            .font(RingFont.ui(15))
            .foregroundStyle(line.style == .partial ? Palette.momentMuted : Palette.momentForeground)
            .lineLimit(2)
            // The newest words are the ones to see.
            .truncationMode(.head)
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .background(RoundedRectangle(cornerRadius: 8, style: .continuous).fill(Palette.momentBackground.opacity(0.7)))
            .frame(maxWidth: 560, alignment: .leading)
    }
}

/// One person fills the space, two to four share it, and more than that scroll.
private struct VideoGrid: View {
    var people: [Account]
    var cameras: [String: CameraFeed]
    var speaking: Set<String>

    private let spacing: CGFloat = 8

    var body: some View {
        GeometryReader { geometry in
            let columns = columns(in: geometry.size)
            if people.count > 4 {
                ScrollView {
                    LazyVGrid(columns: Array(repeating: GridItem(.flexible(), spacing: spacing), count: columns), spacing: spacing) {
                        ForEach(people, id: \.uuid) { tile($0).aspectRatio(4 / 3, contentMode: .fit) }
                    }
                }
                .scrollIndicators(.hidden)
            } else {
                VStack(spacing: spacing) {
                    ForEach(rows(of: columns), id: \.first?.uuid) { row in
                        HStack(spacing: spacing) {
                            ForEach(row, id: \.uuid) { tile($0) }
                        }
                    }
                }
            }
        }
    }

    private func columns(in size: CGSize) -> Int {
        switch people.count {
        case ...1: 1
        case 2: size.width > size.height ? 2 : 1
        case 3, 4: 2
        default: size.width > 760 ? 3 : 2
        }
    }

    private func rows(of columns: Int) -> [[Account]] {
        stride(from: 0, to: people.count, by: columns).map { Array(people[$0..<min($0 + columns, people.count)]) }
    }

    private func tile(_ person: Account) -> some View {
        VideoTile(account: person, camera: cameras[person.uuid], isSpeaking: speaking.contains(person.uuid))
    }
}

/// Someone else on a video call: their camera, or their avatar while it is off.
private struct VideoTile: View {
    var account: Account
    var camera: CameraFeed?
    var isSpeaking: Bool
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
        ZStack {
            Rectangle().fill(camera == nil ? Palette.surfaceMuted : Palette.momentBackground)
            // Off the screen, nothing is drawn or asked for.
            if let track = camera?.track, scenePhase != .background {
                CameraPicture(track: track).id(ObjectIdentifier(track))
            } else {
                AvatarView(account: account, size: 84, onMoment: camera != nil)
            }
        }
        .overlay(alignment: .bottomLeading) { name }
        .clipShape(RoundedRectangle(cornerRadius: Metrics.cardRadius, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: Metrics.cardRadius, style: .continuous)
                .strokeBorder(isSpeaking ? Palette.accent : Palette.border, lineWidth: isSpeaking ? 1.5 : 0.5)
        )
        .animation(.easeOut(duration: 0.15), value: isSpeaking)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("\(account.label), camera \(camera == nil ? "off" : "on")")
    }

    private var name: some View {
        HStack(spacing: 6) {
            Text(account.label)
                .font(RingFont.ui(13, .medium))
                .foregroundStyle(Palette.momentForeground)
                .lineLimit(1)
            if account.isSilicon { Text("Silicon").pixelLabel(10, color: Palette.momentMuted) }
        }
        .padding(.horizontal, 8)
        .frame(height: 24)
        .background(RoundedRectangle(cornerRadius: 6, style: .continuous).fill(Palette.momentBackground.opacity(0.7)))
        .padding(8)
    }
}

/// A camera's picture, filling its tile unless that would cut most of it away: an upright phone's
/// picture in a wide tile, or the other way round, shows whole.
private struct CameraPicture: View {
    var track: any VideoTrack
    @StateObject private var observer: TrackDelegateObserver

    init(track: any VideoTrack) {
        self.track = track
        _observer = StateObject(wrappedValue: TrackDelegateObserver(track: track))
    }

    var body: some View {
        GeometryReader { geometry in
            SwiftUIVideoView(track, layoutMode: fills(geometry.size) ? .fill : .fit, mirrorMode: .off)
        }
    }

    private func fills(_ tile: CGSize) -> Bool {
        guard let picture = observer.dimensions, picture.width > 0, picture.height > 0, tile.width > 0, tile.height > 0 else { return true }
        let ratio = CGFloat(picture.width) / CGFloat(picture.height) / (tile.width / tile.height)
        return max(ratio, 1 / ratio) < 1.8
    }
}

/// This person's own camera, as in a mirror. On touch it can be dragged to any corner, and a phone
/// or tablet can switch to its other camera.
struct SelfView: View {
    var camera: LocalCamera
    @Environment(AppModel.self) private var model
    @State private var corner = UnitPoint.topTrailing
    @GestureState private var drag = CGSize.zero
    @StateObject private var observer: TrackDelegateObserver

    init(camera: LocalCamera) {
        self.camera = camera
        _observer = StateObject(wrappedValue: TrackDelegateObserver(track: camera.track))
    }

    private let margin: CGFloat = 8

    var body: some View {
        GeometryReader { geometry in
            let size = size(in: geometry.size)
            picture
                .frame(width: size.width, height: size.height)
                .position(center(of: size, in: geometry.size))
                .offset(drag)
                #if os(iOS)
                .gesture(move(size, in: geometry.size))
                #endif
                .animation(.smooth(duration: 0.25), value: corner)
        }
    }

    private var picture: some View {
        SwiftUIVideoView(camera.track, layoutMode: .fill, mirrorMode: camera.isMirrored ? .mirror : .off)
            .background(Palette.momentBackground)
            .overlay(alignment: .bottomTrailing) {
                if camera.canFlip {
                    Button(action: model.flipCamera) {
                        Image(systemName: "arrow.triangle.2.circlepath.camera")
                            .font(.system(size: 13, weight: .regular))
                            .foregroundStyle(Palette.momentForeground)
                            .frame(width: 32, height: 32)
                            .background(Circle().fill(Palette.momentBackground.opacity(0.7)))
                            .padding(6)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(PressScaleStyle())
                    .accessibilityLabel("Switch camera")
                }
            }
            .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(Palette.borderStrong, lineWidth: 0.5))
            .shadow(color: .black.opacity(0.18), radius: 8, y: 4)
            .contentShape(Rectangle())
            .accessibilityElement(children: .contain)
            .accessibilityLabel("Your camera")
    }

    /// In the camera's own shape, and never most of the space.
    private func size(in space: CGSize) -> CGSize {
        let picture = observer.dimensions.map { CGSize(width: CGFloat($0.width), height: CGFloat($0.height)) } ?? CGSize(width: 9, height: 16)
        let longest = min(space.width > 760 ? 220 : 150, min(space.width, space.height) * 0.45)
        let scale = longest / max(picture.width, picture.height, 1)
        return CGSize(width: picture.width * scale, height: picture.height * scale)
    }

    private func center(of size: CGSize, in space: CGSize) -> CGPoint {
        CGPoint(
            x: corner.x == 0 ? margin + size.width / 2 : space.width - margin - size.width / 2,
            // Clear of the names and the last words at the bottom.
            y: corner.y == 0 ? margin + size.height / 2 : space.height - margin - 72 - size.height / 2)
    }

    #if os(iOS)
    private func move(_ size: CGSize, in space: CGSize) -> some Gesture {
        DragGesture()
            .updating($drag) { value, drag, _ in drag = value.translation }
            .onEnded { value in
                let start = center(of: size, in: space)
                corner = UnitPoint(
                    x: start.x + value.predictedEndTranslation.width < space.width / 2 ? 0 : 1,
                    y: start.y + value.predictedEndTranslation.height < space.height / 2 ? 0 : 1)
            }
    }
    #endif
}
