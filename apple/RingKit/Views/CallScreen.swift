import SwiftUI

/// Whichever call screen this device needs: incoming, outgoing or in-call.
struct CallScreen: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        ZStack {
            if let session = model.activeCall {
                if session.role == .outgoing && session.call.answeredAt == nil && session.phase != .active {
                    OutgoingCallView(session: session)
                } else {
                    InCallView(session: session)
                }
            }
            if let ring = model.inAppRing {
                IncomingCallView(ring: ring)
                    .transition(.move(edge: .bottom).combined(with: .opacity))
                    .zIndex(1)
            }
        }
        .animation(.smooth(duration: 0.3), value: model.inAppRing?.invitationID)
        #if os(iOS)
        // The incoming screen is ink in both themes; a dark-on-ink status bar would vanish.
        .statusBarHidden(model.inAppRing != nil)
        #endif
        #if os(macOS)
        .frame(minWidth: 420, minHeight: 560)
        #endif
    }
}

// MARK: - Incoming

struct IncomingCallView: View {
    var ring: IncomingRing
    @Environment(AppModel.self) private var model
    /// The Mac's ringing panel uses the compact desktop layout.
    var compact = false
    @State private var declining = false
    @State private var reason = ""
    @State private var confirmBlock: Account?
    @FocusState private var reasonFocused: Bool

    private static let reasons = ["Can't talk right now", "In a meeting", "Call you back soon", "Text me instead"]

    var body: some View {
        VStack(spacing: 0) {
            if !compact { Spacer(minLength: 24) }
            identity
            Spacer(minLength: compact ? 16 : 24)
            if declining { declineReasons.transition(.opacity.combined(with: .move(edge: .bottom))) }
            controls
                .padding(.top, declining ? 16 : 0)
            if ring.video {
                Button("Answer without video") { model.answer(ring, withoutVideo: true) }
                    .font(RingFont.ui(15, .medium))
                    .foregroundStyle(Palette.momentForeground)
                    .buttonStyle(.plain)
                    .padding(.top, compact ? 12 : 20)
            }
            HStack(spacing: 36) {
                Button("Silence") { model.silence(ring) }
                    .accessibilityHint("Stops ringing on all your devices without declining")
                Button(Labels.Safety.incomingBlock) { confirmBlock = ring.from }
                    .accessibilityHint("Declines the call and blocks \(ring.from.label)")
            }
            .font(RingFont.ui(15))
            .foregroundStyle(Palette.momentMuted)
            .buttonStyle(.plain)
            .padding(.vertical, compact ? 10 : 16)
            .blockConfirmation($confirmBlock, confirmTitle: Labels.Safety.declineAndBlock) { _ in
                model.declineAndBlock(ring)
            }
        }
        .padding(.horizontal, compact ? 20 : 24)
        .padding(.top, compact ? 22 : 0)
        .frame(width: compact ? 340 : nil)
        .frame(maxWidth: compact ? nil : .infinity, maxHeight: compact ? nil : .infinity)
        .background(Palette.momentBackground.ignoresSafeArea())
        .animation(.smooth(duration: 0.25), value: declining)
    }

    private var identity: some View {
        VStack(spacing: compact ? 10 : 16) {
            ZStack {
                ExpandingRings(color: Palette.momentForeground)
                    .frame(width: avatarSize, height: avatarSize)
                AvatarView(account: ring.from, size: avatarSize, onMoment: true)
            }
            .frame(width: avatarSize * 1.9, height: avatarSize * 1.9)
            VStack(spacing: 6) {
                Text(ring.from.label)
                    .font(RingFont.display(compact ? 32 : 36))
                    .foregroundStyle(Palette.momentForeground)
                    .multilineTextAlignment(.center)
                    .lineLimit(2)
                    .minimumScaleFactor(0.6)
                if ring.from.hasDisplayName {
                    Text(ring.from.id).pixelID(13, color: Palette.momentMuted)
                }
            }
            HStack(spacing: 8) {
                KindBadge(account: ring.from, onMoment: true)
                Text(ring.video ? "Is video calling" : "Is calling").pixelLabel(12, color: Palette.momentMuted)
            }
            if !ring.alreadyOnCall.isEmpty {
                Text("With \(ring.alreadyOnCall.joined(separator: ", "))")
                    .pixelLabel(11, color: Palette.momentMuted)
                    .multilineTextAlignment(.center)
            }
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("\(ring.from.label) is \(ring.video ? "video calling" : "calling")")
    }

    private var avatarSize: CGFloat { compact ? 88 : 120 }

    private var declineReasons: some View {
        VStack(spacing: 10) {
            FlowLayout(spacing: 8) {
                ForEach(Self.reasons, id: \.self) { text in
                    Button(text) { model.decline(ring, reason: text) }
                        .font(RingFont.ui(14))
                        .foregroundStyle(Palette.momentForeground)
                        .padding(.horizontal, 12)
                        .frame(height: 34)
                        .background(Capsule().fill(Palette.momentSurface))
                        .overlay(Capsule().strokeBorder(Palette.momentMuted.opacity(0.35), lineWidth: 0.5))
                        .buttonStyle(PressScaleStyle())
                }
            }
            HStack(spacing: 8) {
                TextField("", text: $reason, prompt: Text("Something else…").foregroundStyle(Palette.momentMuted))
                    .font(RingFont.ui(15))
                    .foregroundStyle(Palette.momentForeground)
                    .textFieldStyle(.plain)
                    .focused($reasonFocused)
                    .submitLabel(.send)
                    .onSubmit(sendReason)
                    .padding(.horizontal, 12)
                    .frame(height: 40)
                    .background(RoundedRectangle(cornerRadius: 8, style: .continuous).fill(Palette.momentSurface))
                Button(action: sendReason) {
                    Image(systemName: "arrow.up")
                        .font(.system(size: 15, weight: .medium))
                        .foregroundStyle(Palette.momentBackground)
                        .frame(width: 40, height: 40)
                        .background(Circle().fill(Palette.momentForeground))
                }
                .buttonStyle(PressScaleStyle())
                .disabled(reason.trimmingCharacters(in: .whitespaces).isEmpty)
                .accessibilityLabel("Decline with this reason")
            }
            Text("Tap decline again to decline without a reason")
                .pixelLabel(10, color: Palette.momentMuted)
        }
        .frame(maxWidth: 420)
    }

    private func sendReason() {
        // The server counts Unicode code points, not characters.
        let trimmed = reason.trimmingCharacters(in: .whitespacesAndNewlines)
        let text = String(String.UnicodeScalarView(trimmed.unicodeScalars.prefix(model.limits.declineReason)))
        guard !text.isEmpty else { return }
        model.decline(ring, reason: text)
    }

    private func declineTapped() {
        if declining {
            model.decline(ring, reason: nil)
        } else {
            declining = true
        }
    }

    @ViewBuilder
    private var controls: some View {
        if Metrics.isTouch {
            HStack(spacing: 18) {
                RoundCallButton(symbol: "phone.down", label: "Decline", kind: .danger, size: 64, action: declineTapped)
                SlideToAnswer(symbol: ring.video ? "video.fill" : "phone.fill") { model.answer(ring) }
            }
            .frame(maxWidth: 460)
        } else {
            HStack(spacing: 12) {
                Button(action: declineTapped) {
                    Label("Decline", systemImage: "phone.down")
                }
                .buttonStyle(RingButtonStyle(kind: .danger, fullWidth: true))
                Button {
                    model.answer(ring)
                } label: {
                    Label("Accept", systemImage: ring.video ? "video" : "phone")
                }
                .buttonStyle(RingButtonStyle(kind: .success, fullWidth: true))
                .keyboardShortcut(.defaultAction)
            }
        }
    }
}

/// A real slide-to-answer control: drag the cream thumb to the end of the track. Reaching the end
/// answers at once; letting go past most of the way answers too; anything shorter springs back.
struct SlideToAnswer: View {
    var symbol = "phone.fill"
    var onAnswer: () -> Void
    @State private var offset: CGFloat = 0
    @State private var answered = false
    /// True while a finger is down. It also resets when the system cancels the touch, which never
    /// reaches onEnded, so the thumb is never left stranded mid-track.
    @GestureState private var dragging = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private let thumb: CGFloat = 56
    private let inset: CGFloat = 4

    var body: some View {
        GeometryReader { geometry in
            let travel = max(0, geometry.size.width - thumb - inset * 2)
            ZStack(alignment: .leading) {
                Capsule().fill(Palette.momentSurface)
                ShimmerText(text: "slide to answer", animate: !reduceMotion && offset == 0)
                    .frame(maxWidth: .infinity)
                    .padding(.leading, thumb)
                    .opacity(travel > 0 ? 1 - Double(offset / travel) * 1.4 : 1)
                Circle()
                    .fill(Palette.momentForeground)
                    .frame(width: thumb, height: thumb)
                    .overlay(
                        Image(systemName: symbol)
                            .font(.system(size: 22, weight: .regular))
                            .foregroundStyle(Palette.success)
                    )
                    .shadow(color: .black.opacity(0.25), radius: 6, y: 2)
                    .offset(x: inset + offset)
                    .gesture(
                        DragGesture(minimumDistance: 0)
                            .updating($dragging) { _, state, _ in state = true }
                            .onChanged { value in
                                guard !answered else { return }
                                offset = min(max(0, value.translation.width), travel)
                                if travel > 0, offset >= travel - 1 { answer(travel: travel) }
                            }
                            .onEnded { _ in settle(travel: travel) }
                    )
                    .onChange(of: dragging) { _, isDragging in
                        if !isDragging { settle(travel: travel) }
                    }
            }
        }
        .frame(height: thumb + inset * 2)
        .task(id: answered) {
            // An answer that didn't go through leaves this screen up: bring the thumb back so the
            // person can try again.
            guard answered else { return }
            do { try await Task.sleep(for: .seconds(4)) } catch { return }
            answered = false
            withAnimation(.spring(response: 0.35, dampingFraction: 0.8)) { offset = 0 }
        }
        .accessibilityElement()
        .accessibilityLabel("Slide to answer")
        .accessibilityAddTraits(.isButton)
        .accessibilityAction { onAnswer() }
    }

    /// The finger lifted, or the system took the touch away.
    private func settle(travel: CGFloat) {
        guard !answered else { return }
        if travel > 0, offset > travel * 0.8 {
            answer(travel: travel)
        } else if offset != 0 {
            withAnimation(.spring(response: 0.35, dampingFraction: 0.8)) { offset = 0 }
        }
    }

    private func answer(travel: CGFloat) {
        guard !answered else { return }
        answered = true
        withAnimation(.smooth(duration: 0.15)) { offset = travel }
        #if os(iOS)
        UIImpactFeedbackGenerator(style: .medium).impactOccurred()
        #endif
        onAnswer()
    }
}

private struct ShimmerText: View {
    var text: String
    var animate: Bool

    var body: some View {
        TimelineView(.animation(paused: !animate)) { timeline in
            let phase = (timeline.date.timeIntervalSinceReferenceDate / 2.4).truncatingRemainder(dividingBy: 1)
            Text(text)
                .font(RingFont.ui(17))
                .foregroundStyle(Palette.momentMuted)
                .overlay {
                    if animate {
                        LinearGradient(
                            stops: [
                                .init(color: .clear, location: max(0, phase - 0.2)),
                                .init(color: Palette.momentForeground, location: phase),
                                .init(color: .clear, location: min(1, phase + 0.2)),
                            ],
                            startPoint: .leading, endPoint: .trailing)
                        .mask(Text(text).font(RingFont.ui(17)))
                    }
                }
        }
    }
}

/// Wraps chips onto as many lines as they need.
struct FlowLayout: Layout {
    var spacing: CGFloat = 8

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let rows = arrange(subviews, width: proposal.width ?? .infinity)
        let height = rows.map(\.height).reduce(0, +) + spacing * CGFloat(max(0, rows.count - 1))
        let width = rows.map(\.width).max() ?? 0
        return CGSize(width: proposal.width ?? width, height: height)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        var y = bounds.minY
        for row in arrange(subviews, width: bounds.width) {
            var x = bounds.minX + (bounds.width - row.width) / 2
            for index in row.indices {
                let size = subviews[index].sizeThatFits(.unspecified)
                subviews[index].place(at: CGPoint(x: x, y: y), proposal: ProposedViewSize(size))
                x += size.width + spacing
            }
            y += row.height + spacing
        }
    }

    private struct Row {
        var indices: [Int] = []
        var width: CGFloat = 0
        var height: CGFloat = 0
    }

    private func arrange(_ subviews: Subviews, width: CGFloat) -> [Row] {
        var rows: [Row] = [Row()]
        for index in subviews.indices {
            let size = subviews[index].sizeThatFits(.unspecified)
            let needed = rows[rows.count - 1].indices.isEmpty ? size.width : rows[rows.count - 1].width + spacing + size.width
            if needed > width && !rows[rows.count - 1].indices.isEmpty {
                rows.append(Row())
            }
            var row = rows[rows.count - 1]
            row.width = row.indices.isEmpty ? size.width : row.width + spacing + size.width
            row.height = max(row.height, size.height)
            row.indices.append(index)
            rows[rows.count - 1] = row
        }
        return rows
    }
}

// MARK: - Outgoing

struct OutgoingCallView: View {
    var session: CallSession
    @Environment(AppModel.self) private var model

    var body: some View {
        let person = session.counterpart
        VStack(spacing: 0) {
            Spacer(minLength: 24)
            VStack(spacing: 16) {
                ZStack {
                    if session.phase == .voicemail {
                        SpeakingPulse(active: true, color: Palette.accent)
                            .frame(width: 120, height: 120)
                    } else if session.isLive {
                        ExpandingRings(color: Palette.ink)
                            .frame(width: 120, height: 120)
                    }
                    AvatarView(account: person, size: 120)
                }
                .frame(width: 230, height: 230)
                VStack(spacing: 6) {
                    Text(person.label)
                        .font(RingFont.display(Metrics.isTouch ? 36 : 44))
                        .foregroundStyle(Palette.ink)
                        .multilineTextAlignment(.center)
                        .lineLimit(2)
                        .minimumScaleFactor(0.6)
                    if person.hasDisplayName {
                        Text(person.id).pixelID(13)
                    }
                }
                KindBadge(account: person)
                Text(status)
                    .pixelLabel(13, color: session.phase == .voicemail ? Palette.accentText : Palette.textSecondary)
                    .multilineTextAlignment(.center)
                    .padding(.top, 8)
                    .contentTransition(.opacity)
                    .animation(.easeOut(duration: 0.15), value: status)
                RecordingIndicator()
            }
            .padding(.horizontal, 24)
            Spacer(minLength: 24)
            if session.phase == .voicemail {
                Button("Done") { model.hangUp() }
                    .buttonStyle(RingButtonStyle(kind: .primary))
                    .frame(width: 160)
                    .padding(.bottom, 24)
                    .accessibilityHint("Hangs up and sends your message")
            }
            HStack(spacing: model.canUseCamera(session) ? 24 : 36) {
                RoundCallButton(symbol: session.muted ? "mic.slash.fill" : "mic.slash", label: session.muted ? "Unmute" : "Mute",
                                kind: session.muted ? .toggled : .normal, onMoment: false) { model.toggleMute() }
                    .disabled(!session.isLive)
                if model.canUseCamera(session) { CameraButton(session: session, size: 64) }
                RoundCallButton(symbol: "phone.down.fill", label: session.isLive ? "End" : "Close", kind: .danger, onMoment: false) {
                    model.hangUp()
                }
                AudioRouteButton(onMoment: false)
            }
            .padding(.bottom, 40)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .overlay {
            if let camera = session.localCamera {
                SelfView(camera: camera).padding(8).transition(.opacity)
            }
        }
        .animation(.smooth(duration: 0.25), value: session.localCamera == nil)
        .background(Palette.background.ignoresSafeArea())
    }

    private var status: String { session.statusText }
}

// MARK: - In call

struct InCallView: View {
    var session: CallSession
    @Environment(AppModel.self) private var model
    #if os(iOS)
    @Environment(\.horizontalSizeClass) private var sizeClass
    #endif
    @State private var showsPeople = false

    var body: some View {
        VStack(spacing: 0) {
            VStack(spacing: 0) {
                header
                if session.showsVideo {
                    CallVideoView(session: session)
                        .transition(.opacity)
                } else {
                    avatars
                        .frame(maxHeight: .infinity)
                        // A little above the middle, where a face is looked for.
                        .padding(.bottom, 48)
                }
            }
            .animation(.smooth(duration: 0.25), value: session.showsVideo)
            // A call that connected before this device agreed to the recording notice: the notice
            // covers the people, and end stays in reach below it. The microphone stays off until it
            // is answered.
            .overlay {
                if let request = recordingNotice {
                    RecordingNoticeView(request: request, placement: .callScreen)
                        .transition(.opacity)
                }
            }
            .animation(.smooth(duration: 0.25), value: recordingNotice?.id)
            if let offer = model.pendingOffer {
                AskingDeviceBanner(offer: offer)
                    .padding(.top, 10)
                    .transition(.opacity)
            }
            if session.isSharing {
                SharingBanner(session: session)
                    .padding(.top, 10)
                    .transition(.opacity)
            }
            controls
        }
        .animation(.smooth(duration: 0.25), value: model.pendingOffer?.to)
        .animation(.smooth(duration: 0.25), value: session.isSharing)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Palette.background.ignoresSafeArea())
        .sheet(isPresented: $showsPeople) {
            DialerView(mode: .invite)
        }
        // A sheet covers the incoming screen and the recording notice: make way for them.
        .onChange(of: model.inAppRing?.invitationID) { _, id in if id != nil { showsPeople = false } }
        .onChange(of: model.recordingNoticePlacement) { _, placement in if placement != nil { showsPeople = false } }
        .onChange(of: model.offeredCall?.ringid) { _, ringid in if ringid != nil { showsPeople = false } }
        .onChange(of: session.isLive) { _, live in if !live { showsPeople = false } }
    }

    /// The recording notice, when it is about this call.
    private var recordingNotice: RecordingNoticeRequest? {
        guard model.recordingNoticePlacement == .callScreen, model.activeCall === session else { return nil }
        return model.recordingNotice
    }

    private var header: some View {
        VStack(spacing: 0) {
            HStack {
                Button {
                    withAnimation(.smooth) { session.minimized = true }
                } label: {
                    Image(systemName: "chevron.down")
                        .font(.system(size: 17, weight: .light))
                        .foregroundStyle(Palette.textSecondary)
                        .frame(width: 44, height: 44)
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Minimize call")
                .opacity(session.isLive ? 1 : 0)
                Spacer()
                VStack(spacing: 6) {
                    Group {
                        if session.isLive {
                            CallTimer(since: session.answeredAt)
                        } else {
                            Text(session.endSummary ?? "Call ended")
                        }
                    }
                    .pixelLabel(13, color: session.isLive ? Palette.textSecondary : Palette.danger)
                    RecordingIndicator()
                }
                Spacer()
                mediaIndicator
                    .frame(width: 44, height: 44)
            }
            .padding(.horizontal, 8)
        }
        .padding(.top, 8)
        .padding(.bottom, 12)
    }

    private var avatars: some View {
        let people = session.others
        return HStack(alignment: .top, spacing: people.count > 2 ? 18 : 32) {
            ForEach(people.prefix(4), id: \.uuid) { person in
                let size: CGFloat = people.count == 1 ? 104 : (people.count == 2 ? 84 : 64)
                VStack(spacing: 10) {
                    ZStack {
                        SpeakingPulse(active: session.speakingUUIDs.contains(person.uuid), color: Palette.accent)
                            .frame(width: size, height: size)
                        AvatarView(account: person, size: size)
                    }
                    VStack(spacing: 4) {
                        Text(person.label)
                            .font(RingFont.display(people.count == 1 ? 30 : 20))
                            .foregroundStyle(Palette.ink)
                            .lineLimit(1)
                            .minimumScaleFactor(0.7)
                        // The id under the name (`si:tos`, `c:alice`); a nameless account already shows it.
                        if person.hasDisplayName {
                            Text(person.id)
                                .pixelID(people.count == 1 ? 12 : 11)
                                .lineLimit(1)
                                .truncationMode(.middle)
                        }
                    }
                    if person.isSilicon { KindBadge(account: person) }
                }
                .frame(maxWidth: 200)
                .accessibilityElement(children: .combine)
            }
        }
        .padding(.horizontal, 16)
    }

    @ViewBuilder
    private var mediaIndicator: some View {
        switch session.mediaState {
        case .connecting, .reconnecting:
            ProgressView().controlSize(.small)
                .accessibilityLabel("Connecting audio")
        case .disconnected:
            Image(systemName: "wifi.exclamationmark")
                .foregroundStyle(Palette.warning)
                .accessibilityLabel("Audio disconnected")
        default:
            if canMove, isPhone {
                MoveCallButton(isRound: false)
            } else {
                Color.clear
            }
        }
    }

    /// An iPhone, or an iPad window as narrow as one: Move call sits in the header, since the row
    /// of controls has no room for it.
    private var isPhone: Bool {
        #if os(iOS)
        sizeClass == .compact
        #else
        false
        #endif
    }

    private var canMove: Bool { model.meta?.hasHandoff == true && session.phase == .active }

    /// One row of buttons where they fit, otherwise two: three and three, as on the phone's own call
    /// screen.
    private var controls: some View {
        let camera = model.canUseCamera(session)
        // A fifth button on a phone takes a little from each.
        let size: CGFloat = isPhone && camera ? 56 : 60
        return ViewThatFits(in: .horizontal) {
            HStack(spacing: isPhone && camera ? 16 : (Metrics.isTouch ? 26 : 32)) {
                firstControls(size: size, camera: camera)
                lastControls(size: size)
            }
            HStack(spacing: 14) {
                firstControls(size: size, camera: camera)
                lastControls(size: size)
            }
            VStack(spacing: 16) {
                HStack(spacing: Metrics.isTouch ? 36 : 32) { firstControls(size: size, camera: camera) }
                HStack(spacing: Metrics.isTouch ? 36 : 32) { lastControls(size: size) }
            }
        }
        .padding(.top, 12)
        .padding(.bottom, 32)
    }

    /// What this person sends: their voice, and one picture.
    @ViewBuilder
    private func firstControls(size: CGFloat, camera: Bool) -> some View {
        RoundCallButton(symbol: session.muted ? "mic.slash.fill" : "mic.slash", label: session.muted ? "Unmute" : "Mute",
                        kind: session.muted ? .toggled : .normal, size: size, onMoment: false) { model.toggleMute() }
            .disabled(session.waitsForNotice)
        if camera { CameraButton(session: session, size: size) }
        if model.canShareScreen(session) { ShareButton(session: session, size: size) }
    }

    @ViewBuilder
    private func lastControls(size: CGFloat) -> some View {
        AudioRouteButton(onMoment: false, size: size)
        RoundCallButton(symbol: model.meta?.hasRemove == true ? "person.2" : "person.badge.plus",
                        label: model.meta?.hasRemove == true ? "People" : "Add", size: size, onMoment: false) { showsPeople = true }
            .accessibilityHint("Shows who is on the call, and adds people")
        if canMove, !isPhone { MoveCallButton() }
        RoundCallButton(symbol: "phone.down.fill", label: session.isLive ? "End" : "Close", kind: .danger, size: size, onMoment: false) {
            model.hangUp()
        }
    }
}

/// Shares this device's screen in place of the camera; filled while it does.
struct ShareButton: View {
    var session: CallSession
    var size: CGFloat
    @Environment(AppModel.self) private var model

    var body: some View {
        RoundCallButton(symbol: session.isSharing ? "rectangle.inset.filled.and.person.filled" : "rectangle.on.rectangle", label: "Share",
                        kind: session.isSharing ? .toggled : .normal, size: size, onMoment: false) { model.toggleSharing() }
            .disabled(session.waitsForNotice || session.mediaState != .connected)
            .accessibilityLabel(session.isSharing ? "Stop sharing" : "Share screen")
    }
}

/// While this device's screen is on the call. In words, not as a picture: a screen that shows
/// itself goes on for ever.
struct SharingBanner: View {
    var session: CallSession
    @Environment(AppModel.self) private var model

    var body: some View {
        HStack(spacing: 12) {
            Image(systemName: "rectangle.on.rectangle")
                .font(.system(size: 15, weight: .light))
                .foregroundStyle(Palette.accentText)
            VStack(alignment: .leading, spacing: 2) {
                Text("You're sharing your screen")
                    .font(RingFont.ui(14, .medium))
                    .foregroundStyle(Palette.foreground)
                if session.hasSilicon {
                    Text(session.siliconsSee ? "Silicons on this call can see it." : "Silicons hear this call but don't see it.")
                        .font(RingFont.ui(13))
                        .foregroundStyle(Palette.textMuted)
                }
            }
            .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 8)
            Button("Stop") { model.toggleSharing() }
                .buttonStyle(RingButtonStyle(kind: .secondary, small: true))
                .accessibilityLabel("Stop sharing")
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .frame(maxWidth: 420)
        .ringCard()
        .padding(.horizontal, 16)
    }
}

/// Turns this person's camera on and off; filled while it is on.
struct CameraButton: View {
    var session: CallSession
    var size: CGFloat
    @Environment(AppModel.self) private var model

    var body: some View {
        RoundCallButton(symbol: session.cameraOn ? "video.fill" : "video", label: "Camera",
                        kind: session.cameraOn ? .toggled : .normal, size: size, onMoment: false) { model.toggleCamera() }
            .disabled(session.waitsForNotice)
            .accessibilityValue(session.cameraOn ? "On" : "Off")
    }
}
