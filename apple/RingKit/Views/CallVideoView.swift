import LiveKit
import SwiftUI

/// The call once a camera is on or somebody shares a screen: everyone else in tiles, a shared screen
/// as large as it can be, and this person's own camera small in a corner.
struct CallVideoView: View {
    var session: CallSession

    var body: some View {
        VStack(spacing: 8) {
            VideoGrid(people: session.others, cameras: session.remoteCameras, speaking: session.speakingUUIDs)
                .overlay {
                    if let camera = session.localCamera { SelfView(camera: camera) }
                }
            // While this device shares its screen, the banner below says so about that.
            if session.hasSilicon, !session.isSharing {
                Text(session.siliconsSee ? "Silicons on this call can see your video." : "Silicons hear this call but don't see video.")
                    .font(RingFont.ui(13))
                    .foregroundStyle(Palette.textMuted)
                    .multilineTextAlignment(.center)
            }
        }
        .padding(.horizontal, 12)
    }
}

/// One person fills the space, two to four share it, and more than that scroll. Somebody who shares
/// their screen gets most of it, with the others in a strip below.
private struct VideoGrid: View {
    var people: [Account]
    var cameras: [String: CameraFeed]
    var speaking: Set<String>

    private let spacing: CGFloat = 8

    /// Who shares a screen: the first of them, when more than one does.
    private var presenter: Account? { people.first { cameras[$0.uuid]?.isScreen == true } }

    var body: some View {
        if let presenter {
            presentation(by: presenter)
        } else {
            tiles
        }
    }

    private func presentation(by presenter: Account) -> some View {
        let others = people.filter { $0.uuid != presenter.uuid }
        return VStack(spacing: spacing) {
            tile(presenter)
            if !others.isEmpty {
                ScrollView(.horizontal) {
                    HStack(spacing: spacing) {
                        ForEach(others, id: \.uuid) { tile($0, isSmall: true).frame(width: 124) }
                    }
                }
                .scrollIndicators(.hidden)
                .frame(height: 93)
            }
        }
    }

    private var tiles: some View {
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

    private func tile(_ person: Account, isSmall: Bool = false) -> some View {
        VideoTile(account: person, camera: cameras[person.uuid], isSpeaking: speaking.contains(person.uuid), isSmall: isSmall)
    }
}

/// Someone else on a video call: their camera or the screen they share, or their avatar while neither is on.
private struct VideoTile: View {
    var account: Account
    var camera: CameraFeed?
    var isSpeaking: Bool
    /// In the strip below a shared screen.
    var isSmall = false
    @Environment(\.scenePhase) private var scenePhase

    var body: some View {
        ZStack {
            Rectangle().fill(camera == nil ? Palette.surfaceMuted : Palette.momentBackground)
            // Off the screen, nothing is drawn or asked for.
            if let track = camera?.track, scenePhase != .background {
                CameraPicture(track: track, isScreen: camera?.isScreen == true).id(ObjectIdentifier(track))
            } else {
                AvatarView(account: account, size: isSmall ? 40 : 84, onMoment: camera != nil)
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
        .accessibilityLabel("\(account.label), \(camera?.isScreen == true ? "sharing their screen" : "camera \(camera == nil ? "off" : "on")")")
    }

    private var name: some View {
        HStack(spacing: 6) {
            Text(account.label)
                .font(RingFont.ui(13, .medium))
                .foregroundStyle(Palette.momentForeground)
                .lineLimit(1)
            if account.isSilicon, !isSmall { Text("Silicon").pixelLabel(10, color: Palette.momentMuted) }
        }
        .padding(.horizontal, 8)
        .frame(height: 24)
        .background(RoundedRectangle(cornerRadius: 6, style: .continuous).fill(Palette.momentBackground.opacity(0.7)))
        .padding(isSmall ? 4 : 8)
    }
}

/// A camera's picture, filling its tile unless that would cut most of it away: an upright phone's
/// picture in a wide tile, or the other way round, shows whole. So does a screen, which is there to
/// be read.
private struct CameraPicture: View {
    var track: any VideoTrack
    var isScreen: Bool
    @StateObject private var observer: TrackDelegateObserver

    init(track: any VideoTrack, isScreen: Bool) {
        self.track = track
        self.isScreen = isScreen
        _observer = StateObject(wrappedValue: TrackDelegateObserver(track: track))
    }

    var body: some View {
        GeometryReader { geometry in
            SwiftUIVideoView(track, layoutMode: fills(geometry.size) ? .fill : .fit, mirrorMode: .off)
        }
    }

    private func fills(_ tile: CGSize) -> Bool {
        if isScreen { return false }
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
