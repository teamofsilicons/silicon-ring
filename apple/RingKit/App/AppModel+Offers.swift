import Foundation

/// Moving a call by asking: this device offers its call to another ("Move call"), or is asked to
/// take one. Nothing moves until the device asked takes the call, which is the same step as
/// "Switch to this iPhone" (`switchHere`).
extension AppModel {
    // MARK: Offering

    /// The devices this device's call can be moved to. The command line can't carry a call.
    var moveTargets: [Device] {
        devices.filter { !$0.current && $0.deviceID != myDeviceID && $0.platform != .cli }
    }

    /// The offer of this device's call that waits for an answer: "Asking Shubham's Mac…".
    var pendingOffer: HandoffOffer? {
        guard let offer = sentOffer, let session = activeCall, session.isLive, session.ringid == offer.ringid else { return nil }
        return offer
    }

    func offerCall(to device: Device) {
        guard let session = activeCall, session.isLive, let myDeviceID else { return }
        let target = DeviceRef(deviceID: device.deviceID, name: device.name, platform: device.platform, app: device.app)
        // Shown at once; the server's own copy replaces it.
        let asking = HandoffOffer(ringid: session.ringid, from: DeviceRef(deviceID: myDeviceID), to: target, expiresAt: Date().addingTimeInterval(60))
        sentOffer = asking
        Task {
            do {
                let offered = try await api.offerHandoff(session.ringid, to: device.deviceID)
                guard activeCall === session, session.isLive else { return }
                if sentOffer?.to.deviceID == device.deviceID {
                    awaitAnswer(to: offered.offer)
                } else if sentOffer == nil {
                    // Cancelled before the server had it.
                    _ = try? await api.withdrawHandoff(session.ringid)
                }
            } catch {
                if sentOffer == asking { sentOffer = nil }
                guard activeCall === session, session.isLive else { return }
                if (error as? RingError)?.code == "device_offline" {
                    show("\(deviceLabel(target)) isn't connected to Ring. Open the app there and try again.", style: .error)
                } else {
                    handle(error)
                }
            }
        }
    }

    /// "Cancel" while another device is asked.
    func cancelOffer() {
        guard let offer = sentOffer else { return }
        sentOffer = nil
        withdrawOffer(offer.ringid)
    }

    private func awaitAnswer(to offer: HandoffOffer) {
        sentOffer = offer
        Task {
            try? await Task.sleep(for: .seconds(max(1, offer.expiresAt.timeIntervalSinceNow)))
            if sentOffer == offer { offerRefused(offer) }
        }
    }

    private func offerRefused(_ offer: HandoffOffer) {
        let waiting = pendingOffer != nil
        sentOffer = nil
        if waiting { show("\(deviceLabel(offer.to)) didn't take the call.") }
    }

    private func withdrawOffer(_ ringid: String) {
        Task {
            do {
                try await api.withdrawHandoff(ringid)
            } catch {
                handle(error, silently: true)
            }
        }
    }

    // MARK: Being asked

    /// This device was asked to take a call.
    func present(_ offer: OfferedCall) {
        guard isSignedIn, offer.expiresAt > Date(), activeCall?.isLive != true || activeCall?.ringid != offer.ringid else { return }
        if linkedCall == offer.ringid {
            // The person opened this call from a link, so there is nothing left to ask.
            takeOffer(offer)
            return
        }
        let known = offeredCall?.ringid == offer.ringid
        offeredCall = offer
        Task {
            try? await Task.sleep(for: .seconds(max(1, offer.expiresAt.timeIntervalSinceNow)))
            if offeredCall == offer { offerEnded(ringid: offer.ringid) }
        }
        guard !known else { return }
        callSystem?.callOffered(offer)
        #if DEBUG
        DevHooks.offered(model: self)
        #endif
    }

    /// "Take call".
    func takeOffer(_ offer: OfferedCall) {
        offerEnded(ringid: offer.ringid)
        takeCall(offer.ringid)
    }

    /// "Not now".
    func declineOffer(_ offer: OfferedCall) {
        offerEnded(ringid: offer.ringid)
        withdrawOffer(offer.ringid)
    }

    /// The offer to this device is over: taken, turned down, taken back or run out.
    func offerEnded(ringid: String) {
        if offeredCall?.ringid == ringid { offeredCall = nil }
        callSystem?.offerEnded(ringid: ringid)
    }

    /// Moves a call here that this account is on elsewhere, from its ringid alone (a notification).
    func takeCall(_ ringid: String) {
        Task {
            guard isSignedIn else { return }
            if let session = activeCall, session.isLive, session.ringid == ringid {
                session.minimized = false
                return
            }
            do {
                let call = try await api.call(ringid)
                callChanged(call)
                if otherDevice(carrying: call) != nil {
                    switchHere(call)
                } else {
                    show(call.state.isLive ? "That call is no longer on another device." : "That call has ended.", style: .error)
                }
            } catch {
                handle(error)
            }
        }
    }

    // MARK: Events

    func handoffOffered(_ offer: HandoffOffer, call: Call) {
        callChanged(call)
        if offer.to.deviceID == myDeviceID {
            present(OfferedCall(call: call, offer: offer, me: myUUID))
            return
        }
        // A new offer replaces the one before, which may have been to this device.
        if offeredCall?.ringid == offer.ringid { offerEnded(ringid: offer.ringid) }
        // Another of this account's devices may have asked for the call that is here.
        if let session = activeCall, session.isLive, session.ringid == offer.ringid { awaitAnswer(to: offer) }
    }

    func handoffWithdrawn(ringid: String, by device: DeviceRef?) {
        if offeredCall?.ringid == ringid { offerEnded(ringid: ringid) }
        guard let offer = sentOffer, offer.ringid == ringid else { return }
        if let device, device.deviceID == myDeviceID {
            sentOffer = nil
        } else {
            offerRefused(offer)
        }
    }

    // MARK: Links

    /// `com.teamofsilicons.ring:/call/<ringid>`, for example from a Silicon Interface: takes the
    /// call at once when it is offered to this device, and otherwise opens it, with the banner to
    /// switch here above it while it is on another device.
    func open(_ url: URL) {
        guard isSignedIn, let ringid = AppInfo.ringid(fromLink: url) else { return }
        if let session = activeCall, session.isLive, session.ringid == ringid {
            session.minimized = false
            return
        }
        if let offer = offeredCall, offer.ringid == ringid {
            takeOffer(offer)
            return
        }
        // An app the link launched, or woke, hears of the offer only once it has connected.
        linkedCall = ringid
        Task {
            try? await Task.sleep(for: .seconds(10))
            if linkedCall == ringid { linkedCall = nil }
        }
        Task {
            do {
                let call = try await api.call(ringid)
                callChanged(call)
                if activeCall?.ringid != ringid { requestedCall = call }
            } catch {
                handle(error)
            }
        }
    }
}
