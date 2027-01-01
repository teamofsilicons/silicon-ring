import SwiftUI

struct RecentsView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                PageTitle(text: "Recents")
                    .padding(.top, 8)
                // A live call shows even before the first page arrives.
                if !model.recentsLoaded && model.recents.isEmpty {
                    ProgressView()
                        .frame(maxWidth: .infinity)
                        .padding(.vertical, 48)
                } else if model.recents.isEmpty {
                    EmptyStateView(message: "No calls yet", detail: "Call a carbon or a silicon by their id, like c:alice or si:scout.")
                } else {
                    LazyVStack(spacing: 0) {
                        ForEach(Array(model.recents.enumerated()), id: \.element.ringid) { index, call in
                            if index > 0 { Hairline().padding(.leading, 64) }
                            RecentRow(call: call)
                                .onAppear {
                                    if index == model.recents.count - 1 { Task { await model.loadMoreRecents() } }
                                }
                        }
                    }
                    .ringCard()
                }
            }
            .padding(.horizontal, 16)
            .padding(.bottom, 96)
            .frame(maxWidth: 760)
            .frame(maxWidth: .infinity)
        }
        .background(Palette.background)
        .refreshable { await model.refreshRecents() }
        .homeScreenChrome()
        .navigationTitle("Recents")
    }
}

struct RecentRow: View {
    var call: Call
    @Environment(AppModel.self) private var model
    @State private var confirmBlock: Account?

    var body: some View {
        let person = call.counterpart(me: model.myUUID)
        let missed = Format.isMissed(call, me: model.myUUID)
        let joinable = model.canJoin(call)
        HStack(spacing: 12) {
            NavigationLink(value: Route.call(call)) {
                HStack(spacing: 12) {
                    AvatarView(account: person, size: 40)
                    VStack(alignment: .leading, spacing: 4) {
                        HStack(spacing: 8) {
                            Text(person.label)
                                .font(RingFont.ui(16, .medium))
                                .foregroundStyle(missed ? Palette.danger : Palette.foreground)
                                .lineLimit(1)
                            KindBadge(account: person)
                            if model.isBlocked(person) { Badge(text: "Blocked") }
                        }
                        HStack(spacing: 6) {
                            Image(systemName: directionSymbol(missed: missed))
                                .font(.system(size: 11, weight: .regular))
                                .foregroundStyle(missed ? Palette.danger : Palette.textMuted)
                            Text("\(Format.when(call.createdAt)) · \(Format.outcome(of: call, me: model.myUUID))")
                                .pixelLabel(11, color: missed ? Palette.danger : (joinable ? Palette.accentText : Palette.textMuted))
                                .lineLimit(1)
                        }
                    }
                    Spacer(minLength: 4)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if joinable {
                JoinButton(call: call, small: true)
            } else {
                HStack(spacing: 0) {
                    if model.offersVideo(to: person) {
                        callButton("video", label: "Video call \(person.label)") { model.placeCall(to: person.uuid, video: true) }
                    }
                    callButton("phone", label: "Call \(person.label)") { model.placeCall(to: person.uuid) }
                }
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .contentShape(Rectangle())
        .contextMenu {
            if joinable { Button("Join the call", systemImage: "phone") { model.joinCall(call) } }
            Button("Call \(person.label)", systemImage: "phone") { model.placeCall(to: person.uuid) }
            if model.offersVideo(to: person) {
                Button("Video call \(person.label)", systemImage: "video") { model.placeCall(to: person.uuid, video: true) }
            }
            Divider()
            PersonSafetyActions(account: person, ringid: call.ringid, confirmBlock: $confirmBlock)
        }
        .blockConfirmation($confirmBlock) { account in
            Task { await model.block(account) }
        }
        .accessibilityElement(children: .contain)
    }

    private func callButton(_ symbol: String, label: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.system(size: 16, weight: .light))
                .foregroundStyle(Palette.accentText)
                .frame(width: 40, height: 40)
                .contentShape(Circle())
        }
        .buttonStyle(PressScaleStyle())
        .accessibilityLabel(label)
    }

    private func directionSymbol(missed: Bool) -> String {
        if missed { return "phone.arrow.down.left" }
        return call.direction == .incoming ? "arrow.down.left" : "arrow.up.right"
    }
}

/// Comes onto a call that goes on without this account. Shown only while `AppModel.canJoin`.
struct JoinButton: View {
    var call: Call
    var small = false
    var fullWidth = false
    @Environment(AppModel.self) private var model

    var body: some View {
        Button {
            model.joinCall(call)
        } label: {
            Label("Join", systemImage: "phone")
        }
        .buttonStyle(RingButtonStyle(kind: .primary, fullWidth: fullWidth, small: small))
        .disabled(model.joiningCall != nil)
        .accessibilityLabel("Join the call with \(call.counterpart(me: model.myUUID).label)")
    }
}

// MARK: - Call details

struct CallDetailView: View {
    @State var call: Call
    @Environment(AppModel.self) private var model
    @State private var entries: [TranscriptEntry] = []
    @State private var recording: Recording?
    @State private var restoring = false
    @State private var loading = true
    @State private var confirmBlock: Account?

    /// The call as it is right now, while it goes on.
    private var now: Call { model.liveCalls[call.ringid] ?? call }

    var body: some View {
        let person = call.counterpart(me: model.myUUID)
        ScrollView {
            VStack(alignment: .leading, spacing: 24) {
                header(person)
                participants
                if let recording, recording.status == .ready, let string = recording.url, let url = URL(string: string) {
                    VStack(alignment: .leading, spacing: 0) {
                        SectionLabel(text: "Recording")
                        AudioPlayerView(url: url, durationMS: recording.durationMS)
                            .padding(14)
                            .ringCard()
                    }
                } else if let recording, recording.storage == .archived || recording.storage == .restoring {
                    VStack(alignment: .leading, spacing: 0) {
                        SectionLabel(text: "Recording")
                        archived(recording)
                            .padding(14)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .ringCard()
                    }
                } else if call.recording.status == .processing || call.recording.status == .recording {
                    VStack(alignment: .leading, spacing: 0) {
                        SectionLabel(text: "Recording")
                        Text("Processing the recording…")
                            .font(RingFont.ui(14))
                            .foregroundStyle(Palette.textMuted)
                            .padding(14)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .ringCard()
                    }
                }
                timeline
                transcript
            }
            .padding(16)
            .frame(maxWidth: 760)
            .frame(maxWidth: .infinity)
        }
        .background(Palette.background)
        .navigationTitle(person.label)
        #if os(iOS)
        .navigationBarTitleDisplayMode(.inline)
        #endif
        .toolbar {
            // Block or Unblock, and Report, for the person this call was with.
            ToolbarItem(placement: .primaryAction) {
                Menu {
                    PersonSafetyActions(account: person, ringid: call.ringid, confirmBlock: $confirmBlock)
                } label: {
                    Label("More", systemImage: "ellipsis.circle")
                }
                .accessibilityLabel("More for \(person.label)")
            }
        }
        .blockConfirmation($confirmBlock) { account in
            Task { await model.block(account) }
        }
        .task { await load() }
        .onChange(of: model.liveCalls[call.ringid] == nil) { _, over in
            if over { Task { await load() } }
        }
        .onChange(of: model.restoredRecordings.contains(call.ringid)) { _, back in
            if back { Task { await loadRecording() } }
        }
    }

    /// A recording that is in the archive: ask for it back, or see when it should be here.
    private func archived(_ recording: Recording) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(archiveNote(recording))
                .font(RingFont.ui(14))
                .foregroundStyle(Palette.textMuted)
                .fixedSize(horizontal: false, vertical: true)
            if recording.storage == .archived {
                Button("Get it back") {
                    restoring = true
                    Task {
                        defer { restoring = false }
                        do {
                            self.recording = try await model.api.restoreRecording(call.ringid)
                        } catch {
                            model.handle(error)
                        }
                    }
                }
                .buttonStyle(RingButtonStyle(kind: .secondary, small: true))
                .disabled(restoring)
            }
        }
    }

    private func archiveNote(_ recording: Recording) -> String {
        guard recording.storage == .restoring else {
            return "This recording is in the archive. Getting it back can take 12 hours, and Ring tells you when it’s here."
        }
        guard let by = recording.readyBy else { return "On its way back from the archive." }
        return "On its way back from the archive. It should be here by \(Format.timestamp(by))."
    }

    /// The person with the call buttons beside them, or below where they don't fit (iPhone).
    private func header(_ person: Account) -> some View {
        ViewThatFits(in: .horizontal) {
            HStack(spacing: 16) {
                headerPerson(person)
                Spacer(minLength: 16)
                callButtons(person)
            }
            VStack(alignment: .leading, spacing: 16) {
                headerPerson(person)
                callButtons(person, fullWidth: true)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private func headerPerson(_ person: Account) -> some View {
        HStack(spacing: 16) {
            AvatarView(account: person, size: 64)
            VStack(alignment: .leading, spacing: 6) {
                Text(person.label)
                    .font(RingFont.display(28))
                    .foregroundStyle(Palette.ink)
                HStack(spacing: 8) {
                    Text(person.id).pixelID(12)
                    KindBadge(account: person)
                    if model.isBlocked(person) { Badge(text: "Blocked") }
                }
                Text("\(Format.timestamp(call.createdAt)) · \(Format.outcome(of: now, me: model.myUUID))")
                    .pixelLabel(11, color: Format.isMissed(call, me: model.myUUID) ? Palette.danger : Palette.textMuted)
            }
        }
    }

    @ViewBuilder
    private func callButtons(_ person: Account, fullWidth: Bool = false) -> some View {
        if model.canJoin(now) {
            JoinButton(call: now, fullWidth: fullWidth)
        } else {
            HStack(spacing: 10) {
                Button {
                    model.placeCall(to: person.uuid)
                } label: {
                    Label("Call", systemImage: "phone")
                }
                .buttonStyle(RingButtonStyle(kind: .primary, fullWidth: fullWidth))
                if model.offersVideo(to: person) {
                    VideoCallButton(account: person) { model.placeCall(to: person.uuid, video: true) }
                }
            }
        }
    }

    private var participants: some View {
        VStack(alignment: .leading, spacing: 0) {
            SectionLabel(text: "People")
            VStack(spacing: 0) {
                let people = call.others(me: model.myUUID)
                ForEach(Array(people.enumerated()), id: \.element.uuid) { index, account in
                    if index > 0 { Hairline().padding(.leading, 56) }
                    HStack(spacing: 12) {
                        AvatarView(account: account, size: 32)
                        VStack(alignment: .leading, spacing: 2) {
                            Text(account.label).font(RingFont.ui(15, .medium)).foregroundStyle(Palette.foreground)
                            Text(account.id).pixelID(10)
                        }
                        Spacer()
                        KindBadge(account: account)
                        if model.isBlocked(account) { Badge(text: "Blocked") }
                        if let invitation = call.invitations.last(where: { $0.to.uuid == account.uuid }) {
                            Badge(text: invitationLabel(invitation))
                        }
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
                    .contentShape(Rectangle())
                    .contextMenu {
                        PersonSafetyActions(account: account, ringid: call.ringid, confirmBlock: $confirmBlock)
                    }
                }
            }
            .ringCard()
        }
    }

    private func invitationLabel(_ invitation: Invitation) -> String {
        switch invitation.state {
        case .accepted: "Answered"
        case .declined: "Declined"
        case .missed: "Missed"
        case .cancelled: "Cancelled"
        case .busy: "Busy"
        case .ringing: "Ringing"
        case .unknown: "—"
        }
    }

    @ViewBuilder
    private var timeline: some View {
        let events = entries.filter { $0.kind != .speech && !$0.kind.isPrivate }
        if !events.isEmpty {
            VStack(alignment: .leading, spacing: 0) {
                SectionLabel(text: "Timeline")
                VStack(alignment: .leading, spacing: 0) {
                    ForEach(Array(events.enumerated()), id: \.element.seq) { index, entry in
                        HStack(alignment: .top, spacing: 12) {
                            VStack(spacing: 0) {
                                Rectangle().fill(index == 0 ? .clear : Palette.borderStrong).frame(width: 0.5, height: 8)
                                Circle().fill(dotColor(entry)).frame(width: 7, height: 7)
                                Rectangle().fill(index == events.count - 1 ? .clear : Palette.borderStrong).frame(width: 0.5)
                                    .frame(maxHeight: .infinity)
                            }
                            .frame(width: 8)
                            VStack(alignment: .leading, spacing: 2) {
                                Text(Format.clock(entry.at)).pixelLabel(10)
                                Text(timelineText(entry))
                                    .font(RingFont.ui(14))
                                    .foregroundStyle(Palette.foreground)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                            .padding(.bottom, 12)
                        }
                    }
                }
                .padding(14)
                .ringCard()
            }
        }
    }

    private func dotColor(_ entry: TranscriptEntry) -> Color {
        switch entry.kind {
        case .answered, .joined: Palette.success
        case .declined, .missed, .busy: Palette.danger
        case .voicemail: Palette.accent
        default: Palette.textMuted
        }
    }

    private func timelineText(_ entry: TranscriptEntry) -> String {
        let who = entry.actor.map { $0.uuid == model.myUUID ? "You" : $0.label } ?? "Ring"
        switch entry.kind {
        case .callStarted: return "\(who) started the call"
        case .answered:
            if let after = entry.data["after_ms"]?.doubleValue { return "\(who) answered after \(Format.duration(ms: Int(after)))" }
            return "\(who) answered"
        case .joined: return "\(who) joined"
        case .left: return Format.left(entry, who: who, myUUID: model.myUUID)
        case .invited:
            let invitee = entry.data["invitee"].flatMap { $0["display_name"]?.stringValue ?? $0["id"]?.stringValue } ?? "someone"
            return "\(who) invited \(invitee)"
        case .declined:
            if let reason = entry.data["reason"]?.stringValue, !reason.isEmpty { return "\(who) declined · \(reason)" }
            return "\(who) declined"
        case .missed: return "\(who) missed the call"
        case .busy: return "\(who) was busy"
        case .voicemail: return "\(who) left a voicemail"
        case .callEnded: return "Call ended"
        case .note: return entry.text ?? "Note"
        default: return entry.text ?? entry.kind.rawValue
        }
    }

    @ViewBuilder
    private var transcript: some View {
        let speech = entries.filter { $0.kind == .speech }
        VStack(alignment: .leading, spacing: 0) {
            SectionLabel(text: "Transcript")
            Group {
                if loading {
                    ProgressView().frame(maxWidth: .infinity).padding(24)
                } else if call.state.isLive || speech.isEmpty {
                    Text(call.state.isLive ? "What was said is here once the call is over." : "Nothing was said on this call.")
                        .font(RingFont.ui(14))
                        .foregroundStyle(Palette.textMuted)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(14)
                } else {
                    VStack(alignment: .leading, spacing: 14) {
                        ForEach(speech) { entry in
                            VStack(alignment: .leading, spacing: 4) {
                                HStack(spacing: 8) {
                                    Text(entry.actor.map { $0.uuid == model.myUUID ? "You" : $0.label } ?? "Someone")
                                        .pixelLabel(11)
                                    if let offset = entry.offsetMS {
                                        Text(Format.duration(ms: offset)).pixelLabel(10, color: Palette.textMuted.opacity(0.7))
                                    }
                                }
                                Text(entry.text ?? "")
                                    .font(RingFont.ui(16))
                                    .lineSpacing(4)
                                    .foregroundStyle(Palette.foreground)
                                    .textSelection(.enabled)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                        }
                    }
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
            }
            .ringCard()
        }
    }

    private func load() async {
        defer { loading = false }
        if let fresh = try? await model.api.call(call.ringid) { call = fresh }
        if let all = try? await model.api.fullTranscript(call.ringid) { entries = all }
        await loadRecording()
    }

    private func loadRecording() async {
        guard call.recording.status == .ready || call.recording.status == .processing else { return }
        if let fresh = try? await model.api.recording(call.ringid) { recording = fresh }
        model.restoredRecordings.remove(call.ringid)
    }
}

extension EntryKind {
    var isPrivate: Bool { self == .delegation || self == .thinking || self == .commentary }
}
