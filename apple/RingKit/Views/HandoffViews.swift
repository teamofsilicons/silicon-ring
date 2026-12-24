import SwiftUI

/// "Move call": asks another of this account's devices to take the call this device is on.
struct MoveCallButton: View {
    /// A round button among the call controls, or a small one in a phone's header.
    var isRound = true
    @Environment(AppModel.self) private var model
    @State private var choosing = false

    private static let symbol = "laptopcomputer.and.iphone"

    var body: some View {
        Group {
            if isRound {
                RoundCallButton(symbol: Self.symbol, label: "Move", size: 60, onMoment: false) { choosing = true }
            } else {
                Button {
                    choosing = true
                } label: {
                    Image(systemName: Self.symbol)
                        .font(.system(size: 17, weight: .light))
                        .foregroundStyle(Palette.textSecondary)
                        .frame(width: 44, height: 44)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            }
        }
        .accessibilityLabel("Move call")
        .accessibilityHint("Asks another of your devices to take the call")
        .popover(isPresented: $choosing) {
            MoveCallList { device in
                choosing = false
                model.offerCall(to: device)
            }
            .presentationCompactAdaptation(.popover)
        }
    }
}

/// This account's other devices.
private struct MoveCallList: View {
    var choose: (Device) -> Void
    @Environment(AppModel.self) private var model
    @State private var loaded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text("Move call to").pixelLabel(11)
                .padding(.horizontal, 14)
                .padding(.top, 14)
                .padding(.bottom, 6)
                .accessibilityAddTraits(.isHeader)
            let devices = model.moveTargets
            if devices.isEmpty {
                Text(loaded ? "Sign in to Ring on another device to move the call there." : "Loading your devices…")
                    .font(RingFont.ui(14))
                    .foregroundStyle(Palette.textMuted)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.horizontal, 14)
                    .padding(.bottom, 14)
            } else {
                ViewThatFits(in: .vertical) {
                    rows(devices)
                    ScrollView { rows(devices) }
                }
                .frame(maxHeight: 320)
                .padding(.bottom, 6)
            }
        }
        .frame(width: 280, alignment: .leading)
        .background(Palette.surfaceRaised)
        .task {
            await model.refreshDevices()
            loaded = true
        }
    }

    private func rows(_ devices: [Device]) -> some View {
        VStack(spacing: 0) {
            ForEach(Array(devices.enumerated()), id: \.element.deviceID) { index, device in
                if index > 0 { Hairline().padding(.leading, 50) }
                Button {
                    choose(device)
                } label: {
                    HStack(spacing: 12) {
                        Image(systemName: device.platform?.symbol ?? DeviceName.symbol)
                            .font(.system(size: 15, weight: .light))
                            .foregroundStyle(Palette.textSecondary)
                            .frame(width: 24)
                        Text(device.label)
                            .font(RingFont.ui(15))
                            .foregroundStyle(Palette.foreground)
                            .lineLimit(2)
                            .multilineTextAlignment(.leading)
                        Spacer(minLength: 0)
                    }
                    .padding(.horizontal, 14)
                    .frame(minHeight: 44)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            }
        }
    }
}

/// On the call another device was asked to take: "Asking Shubham's Mac… Cancel".
struct AskingDeviceBanner: View {
    var offer: HandoffOffer
    @Environment(AppModel.self) private var model

    var body: some View {
        HStack(spacing: 10) {
            ProgressView().controlSize(.small)
            Text("Asking \(model.deviceLabel(offer.to))…")
                .font(RingFont.ui(14))
                .foregroundStyle(Palette.foreground)
                .lineLimit(1)
            Button(Labels.cancel) { model.cancelOffer() }
                .buttonStyle(RingButtonStyle(kind: .ghost, small: true))
        }
        .padding(.leading, 14)
        .padding(.trailing, 4)
        .padding(.vertical, 4)
        .background(RoundedRectangle(cornerRadius: 10, style: .continuous).fill(Palette.beige))
        .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(Palette.borderStrong, lineWidth: 0.5))
        .padding(.horizontal, 16)
    }
}

/// On the device asked, over everything else: "Continue your call with Alice here?"
struct OfferedCallPrompt: View {
    var offer: OfferedCall
    @Environment(AppModel.self) private var model

    var body: some View {
        ViewThatFits(in: .horizontal) {
            HStack(spacing: 14) {
                question.lineLimit(1)
                buttons
            }
            VStack(alignment: .leading, spacing: 12) {
                question.fixedSize(horizontal: false, vertical: true)
                buttons
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(14)
        .background(
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .fill(Palette.beige)
                .shadow(color: .black.opacity(0.14), radius: 16, y: 10)
        )
        .overlay(RoundedRectangle(cornerRadius: 12, style: .continuous).strokeBorder(Palette.borderStrong, lineWidth: 0.5))
        .padding(.horizontal, 16)
        .frame(maxWidth: 640)
        .accessibilityElement(children: .contain)
    }

    private var question: some View {
        Text(offer.question)
            .font(RingFont.ui(15, .medium))
            .foregroundStyle(Palette.foreground)
    }

    private var buttons: some View {
        HStack(spacing: 6) {
            Button(Labels.Handoff.take) { model.takeOffer(offer) }
                .buttonStyle(RingButtonStyle(kind: .primary, small: true))
            Button(Labels.Handoff.notNow) { model.declineOffer(offer) }
                .buttonStyle(RingButtonStyle(kind: .ghost, small: true))
        }
    }
}
