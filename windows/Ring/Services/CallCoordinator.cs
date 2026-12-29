using System.Collections.ObjectModel;
using Microsoft.UI.Dispatching;
using Ring.Api;
using Ring.Media;
using Ring.ViewModels;

namespace Ring.Services;

/// <summary>
/// The call state machine on this device: incoming invitations, the call this device carries
/// (with its LiveKit audio), calls carried by another of this account's devices, and the live
/// transcript. Cameras are in CallCoordinator.Video.cs and moving a call between devices in
/// CallCoordinator.Handoff.cs. Everything runs on the UI thread.
/// </summary>
public sealed partial class CallCoordinator
{
    public static readonly IReadOnlyList<string> DeclineReasons =
        ["Can't talk right now", "In a meeting", "Call you back soon", "Text me instead"];

    private const int TranscriptKeep = 60;
    private const int MaxRejoinAttempts = 3;

    private readonly AppServices _app;
    private readonly Dictionary<string, Call> _open = [];
    // Invitations this device already answered, declined or silenced, so updates do not re-ring them.
    private readonly HashSet<string> _handled = [];
    private readonly DispatcherQueueTimer _tick;
    private ActiveCall? _active;
    private CallMedia? _media;
    private ElsewhereCall? _elsewhere;
    // A rejoin of a call this device carried before the app restarted is in flight.
    private bool _restoring;
    private RecordingNoticeRequest? _notice;

    public CallCoordinator(AppServices app)
    {
        _app = app;
        _tick = app.Dispatcher.CreateTimer();
        _tick.Interval = TimeSpan.FromSeconds(1);
        _tick.IsRepeating = true;
        _tick.Tick += (_, _) => OnTick();
        _tick.Start();
    }

    public ActiveCall? Active => _active;

    public ObservableCollection<IncomingCall> Incoming { get; } = [];

    public ElsewhereCall? Elsewhere => _elsewhere;

    public event Action? ActiveChanged;

    public event Action<IncomingCall>? IncomingAdded;

    public event Action<IncomingCall>? IncomingRemoved;

    public event Action? ElsewhereChanged;

    /// <summary>A call ended or changed in a way the call history should show.</summary>
    public event Action? HistoryChanged;

    /// <summary>The recording notice on screen, and the call action waiting for it; null when none.</summary>
    public RecordingNoticeRequest? Notice => _notice;

    /// <summary>The recording notice appeared, went away, or moved (<see cref="NoticePlacement"/>).</summary>
    public event Action? NoticeChanged;

    private string MyUuid => _app.Me?.Uuid ?? "";

    private string MyDeviceId => _app.DeviceId ?? "";

    // ---- server events ------------------------------------------------------------------------

    public void HandleEvent(RealtimeEvent frame)
    {
        switch (frame.Type)
        {
            case EventTypes.CallIncoming:
                Apply(frame.DataAs<CallIncomingData>().Call);
                break;
            case EventTypes.CallUpdated:
                Apply(frame.DataAs<CallEnvelope>().Call);
                break;
            case EventTypes.CallEnded:
                Apply(frame.DataAs<CallEnvelope>().Call);
                HistoryChanged?.Invoke();
                break;
            case EventTypes.CallRingingStopped:
                OnRingingStopped(frame.DataAs<RingingStoppedData>());
                break;
            case EventTypes.CallHandoff:
                OnHandoff(frame.DataAs<HandoffData>());
                break;
            case EventTypes.CallHandoffOffered:
                var offered = frame.DataAs<OfferedHandoff>();
                PutOffer(offered.Call, offered.Offer);
                break;
            case EventTypes.CallHandoffWithdrawn:
                OnHandoffWithdrawn(frame.DataAs<HandoffWithdrawnData>());
                break;
            case EventTypes.TranscriptEntry:
                var entry = frame.DataAs<TranscriptEntryData>();
                if (_active is { } active && active.Ringid == entry.Ringid)
                {
                    AddEntry(active, entry.Entry);
                }
                break;
            case EventTypes.TranscriptPartial:
                var partial = frame.DataAs<TranscriptPartialData>();
                if (_active is { } current && current.Ringid == partial.Ringid)
                {
                    AddPartial(current, partial);
                }
                break;
        }
    }

    /// <summary>After (re)connecting: catch up on calls that changed while the socket was down.</summary>
    public async Task ReconcileAsync()
    {
        if (!_app.IsSignedIn)
        {
            return;
        }
        List<Call> open;
        try
        {
            open = (await _app.Api.ListCallsAsync(new CallQuery(States: "ringing,active,voicemail", Direction: "all", Limit: 50))).Items;
        }
        catch (ApiException)
        {
            return;
        }

        var stillOpen = open.Select(c => c.Ringid).ToHashSet();
        var vanished = _open.Keys.Where(id => !stillOpen.Contains(id)).ToList();
        if (_active is { } active && !stillOpen.Contains(active.Ringid) && !vanished.Contains(active.Ringid))
        {
            vanished.Add(active.Ringid);
        }
        foreach (var ringid in vanished)
        {
            try
            {
                Apply(await _app.Api.GetCallAsync(ringid));
            }
            catch (ApiException)
            {
                _open.Remove(ringid);
            }
        }
        foreach (var call in open)
        {
            Apply(call);
        }

        // The server says this device still carries a call the app has no session for (a restart
        // or crash mid-call, or audio lost while asleep): rejoin within the server's grace period.
        if (_active is null && !_restoring && MyDeviceId.Length > 0)
        {
            var mine = open.FirstOrDefault(c =>
                c.State is CallStates.Active or CallStates.Voicemail &&
                c.ParticipantFor(MyUuid) is { IsJoined: true } p && p.Device?.DeviceId == MyDeviceId);
            if (mine is not null)
            {
                _restoring = true;
                try
                {
                    LocalLog.Write($"rejoining {mine.Ringid}, which this device carried before a restart");
                    await ClaimAsync(mine.Ringid, rejoin: true);
                }
                finally
                {
                    _restoring = false;
                }
            }
        }
        HistoryChanged?.Invoke();
    }

    private void Apply(Call call)
    {
        if (call.IsOpen)
        {
            _open[call.Ringid] = call;
        }
        else
        {
            _open.Remove(call.Ringid);
        }

        UpdateIncoming(call);
        if (_active is { } active && active.Ringid == call.Ringid)
        {
            UpdateActive(active, call);
        }
        UpdateOffers(call);
        UpdateElsewhere();
    }

    // ---- incoming ---------------------------------------------------------------------------------

    private void UpdateIncoming(Call call)
    {
        var ringing = call.IsOpen ? call.RingingInvitationFor(MyUuid) : null;

        foreach (var existing in Incoming.Where(i => i.Ringid == call.Ringid).ToList())
        {
            if (ringing is null || ringing.InvitationId != existing.InvitationId || ringing.Silenced)
            {
                Dismiss(existing);
            }
            else
            {
                existing.UpdateInvitation(ringing);
                existing.Call = call;
            }
        }

        if (ringing is null || ringing.Silenced || !_app.RingEnabled || _handled.Contains(ringing.InvitationId) ||
            ringing.ExpiresAt <= _app.ServerNow || _active?.Ringid == call.Ringid ||
            Incoming.Any(i => i.InvitationId == ringing.InvitationId))
        {
            return;
        }

        var incoming = new IncomingCall(call, ringing, MyUuid);
        Incoming.Add(incoming);
        _app.Notifications.ShowIncoming(call, ringing, incoming.AlsoOnCall);
        _ = _app.Sounds.PlayLoopAsync(Sound.Ringtone);
        _ = PrepareStandbyAsync(incoming);
        IncomingAdded?.Invoke(incoming);
    }

    private async Task PrepareStandbyAsync(IncomingCall incoming)
    {
        if (_active is { IsEnded: false } || NeedsRecordingNotice)
        {
            return;
        }
        if (_app.Meta?.Features is { } features && !features.Contains("standby"))
        {
            return;
        }
        try
        {
            var result = await _app.Api.StandbyAsync(incoming.Ringid, incoming.InvitationId);
            if (result.Media is not null && Incoming.Contains(incoming) && _active is not { IsEnded: false })
            {
                CallMedia.PrepareStandby(result.Media);
            }
        }
        catch (ApiException)
        {
            // Older server or ring ended; Answer connects normally.
        }
    }

    private void Dismiss(IncomingCall incoming, bool keepStandby = false)
    {
        if (!Incoming.Remove(incoming))
        {
            return;
        }
        if (!keepStandby)
        {
            CallMedia.DropStandby(incoming.Ringid);
        }
        _app.Notifications.RemoveIncoming(incoming.InvitationId);
        if (Incoming.Count == 0 && _app.Sounds.IsLooping(Sound.Ringtone))
        {
            _app.Sounds.StopLoop();
        }
        // A notice waiting to answer this ring goes away with it: the caller hung up, another
        // device answered or declined, or it stopped ringing.
        if (_notice is { Action: RecordingNoticeAction.Answer } notice && notice.Incoming?.InvitationId == incoming.InvitationId)
        {
            CloseRecordingNotice();
        }
        IncomingRemoved?.Invoke(incoming);
    }

    private void OnRingingStopped(RingingStoppedData data)
    {
        _handled.Add(data.InvitationId);
        var incoming = Incoming.FirstOrDefault(i => i.InvitationId == data.InvitationId);
        var caller = incoming?.Caller ?? data.From;
        if (caller is null && _open.TryGetValue(data.Ringid, out var call))
        {
            caller = call.Invitations.FirstOrDefault(i => i.InvitationId == data.InvitationId)?.From;
        }
        if (incoming is not null)
        {
            Dismiss(incoming);
        }
        // A caller who hangs up before anyone answers is a missed call too, as on a phone.
        var missed = data.Reason == "missed" || (data.Reason == "cancelled" && incoming is not null);
        if (missed && caller is not null)
        {
            _app.Notifications.ShowMissed(caller, data.Ringid);
            HistoryChanged?.Invoke();
        }
    }

    public IncomingCall? FindIncoming(string? ringid, string? invitationId) =>
        Incoming.FirstOrDefault(i => (invitationId is not null && i.InvitationId == invitationId) || (invitationId is null && i.Ringid == ringid));

    /// <summary>
    /// Answers in the app (the ringing window), with this PC's camera on when
    /// <paramref name="camera"/> asks for it. Until this device agrees to the recording notice,
    /// the notice comes first and the call keeps ringing. Returns whether the call was answered.
    /// </summary>
    public async Task<bool> AcceptAsync(IncomingCall incoming, bool camera)
    {
        if (HoldForRecordingNotice(RecordingNoticeRequest.Answer(incoming, camera)))
        {
            return false;
        }
        return await AcceptNowAsync(incoming, camera);
    }

    /// <summary>
    /// Accepts on the server and joins the room. A call answered before this device agreed to the
    /// recording notice (from the toast) joins with the microphone muted (<see cref="Begin"/>).
    /// </summary>
    private async Task<bool> AcceptNowAsync(IncomingCall incoming, bool camera)
    {
        _handled.Add(incoming.InvitationId);
        Dismiss(incoming, keepStandby: true);
        if (_active is { IsEnded: false })
        {
            await HangUpAsync();
        }
        try
        {
            var result = await _app.Api.AcceptAsync(incoming.Ringid, incoming.InvitationId);
            _open[result.Call.Ringid] = result.Call;
            Begin(result.Call, result.Media, isOutgoing: false, primary: incoming.Caller, camera: camera);
            return true;
        }
        catch (ApiException ex)
        {
            CallMedia.DropStandby(incoming.Ringid);
            _app.ShowNotice(ex.Code switch
            {
                "invitation_not_ringing" => "That call was already answered or ended.",
                "invitation_expired" => "That call stopped ringing.",
                _ => ex.UserMessage,
            });
            return false;
        }
    }

    /// <summary>
    /// Answers from a notification button, where only the ids are known. This answer happens
    /// outside Ring's windows, so it goes ahead before the recording notice is agreed: the call
    /// joins with the microphone muted and the camera off, and the notice shows over it. A video
    /// call turns the camera on, unless <paramref name="withoutVideo"/>.
    /// </summary>
    public async Task AcceptByIdAsync(string ringid, string? invitationId, bool withoutVideo)
    {
        var incoming = FindIncoming(ringid, invitationId);
        if (incoming is not null)
        {
            await AcceptNowAsync(incoming, incoming.IsVideo && !withoutVideo);
            return;
        }
        try
        {
            var call = await _app.Api.GetCallAsync(ringid);
            var invitation = invitationId is null
                ? call.RingingInvitationFor(MyUuid)
                : call.Invitations.FirstOrDefault(i => i.InvitationId == invitationId && i.State == InvitationStates.Ringing);
            if (invitation is null)
            {
                _app.ShowNotice("That call is no longer ringing.");
                return;
            }
            await AcceptNowAsync(new IncomingCall(call, invitation, MyUuid), call.Video && !withoutVideo);
        }
        catch (ApiException ex)
        {
            _app.ShowNotice(ex.UserMessage);
        }
    }

    /// <summary>Declines; <paramref name="reason"/> null declines without one.</summary>
    public async Task DeclineAsync(IncomingCall incoming, string? reason)
    {
        _handled.Add(incoming.InvitationId);
        Dismiss(incoming);
        try
        {
            await _app.Api.DeclineAsync(incoming.Ringid, incoming.InvitationId, reason);
            HistoryChanged?.Invoke();
        }
        catch (ApiException ex) when (ex.Code is "invitation_not_ringing" or "invitation_expired" or "call_ended")
        {
            // It stopped ringing on its own.
        }
        catch (ApiException ex)
        {
            _app.ShowNotice(ex.UserMessage);
        }
    }

    public async Task DeclineByIdAsync(string ringid, string? invitationId)
    {
        var incoming = FindIncoming(ringid, invitationId);
        if (incoming is not null)
        {
            await DeclineAsync(incoming, null);
            return;
        }
        try
        {
            await _app.Api.DeclineAsync(ringid, invitationId, null);
        }
        catch (ApiException)
        {
            // Already over.
        }
    }

    /// <summary>Stops the ringing on every device of this account without declining.</summary>
    public async Task SilenceAsync(IncomingCall incoming)
    {
        _handled.Add(incoming.InvitationId);
        Dismiss(incoming);
        try
        {
            await _app.Api.SilenceAsync(incoming.Ringid, incoming.InvitationId);
        }
        catch (ApiException)
        {
            // Already over; nothing to silence.
        }
    }

    // ---- placing and carrying calls ---------------------------------------------------------------

    /// <summary>Calls <paramref name="to"/>; a video call rings as one and turns this PC's camera on.</summary>
    public async Task<bool> StartCallAsync(string to, bool video = false)
    {
        if (_active is { IsEnded: false })
        {
            _app.ShowNotice("You're already on a call.");
            return false;
        }
        if (HoldForRecordingNotice(RecordingNoticeRequest.Place(to, video)))
        {
            return false;
        }
        try
        {
            var created = await _app.Api.CreateCallAsync(to, video);
            _open[created.Call.Ringid] = created.Call;
            Begin(created.Call, created.Media, isOutgoing: true, primary: created.Invitation.To, camera: video);
            return true;
        }
        catch (ApiException ex)
        {
            _app.ShowNotice(ex.Code switch
            {
                "account_not_found" => "Nobody on Silicon Accounts has that id.",
                "already_in_call" => "You're already on a call.",
                _ => ex.UserMessage,
            });
            return false;
        }
    }

    public async Task<bool> InviteAsync(string to)
    {
        if (_active is not { } active)
        {
            return false;
        }
        try
        {
            var invited = await _app.Api.InviteAsync(active.Ringid, to);
            Apply(invited.Call);
            return true;
        }
        catch (ApiException ex)
        {
            _app.ShowNotice(ex.Code == "account_not_found" ? "Nobody on Silicon Accounts has that id." : ex.UserMessage);
            return false;
        }
    }

    /// <summary>
    /// Moves a call carried by another of this account's devices to this one, after the recording
    /// notice until this device has agreed to it.
    /// </summary>
    public Task SwitchHereAsync(string ringid) =>
        HoldForRecordingNotice(RecordingNoticeRequest.SwitchHere(ringid)) ? Task.CompletedTask : ClaimAsync(ringid, rejoin: false);

    /// <summary>Claims the call's audio for this device; false when the server refused or was unreachable.</summary>
    private async Task<bool> ClaimAsync(string ringid, bool rejoin)
    {
        if (_active is { IsEnded: false } current && current.Ringid != ringid)
        {
            _app.ShowNotice("Hang up your current call first.");
            return false;
        }
        var before = _active;
        try
        {
            var result = await _app.Api.ClaimMediaAsync(ringid);
            _open[ringid] = result.Call;
            UpdateOffers(result.Call);
            if (_active is { IsEnded: false, LeftByUser: false } active && active.Ringid == ringid)
            {
                ConnectMedia(active, result.Media);
                return true;
            }
            if (rejoin && before?.Ringid == ringid)
            {
                // Hung up or ended while the claim was in flight; don't bring it back.
                return false;
            }
            var isOutgoing = result.Call.CreatedBy.Uuid == MyUuid;
            // It goes on here as it was on the other device: muted, and with the camera on.
            Begin(result.Call, result.Media, isOutgoing, PrimaryFor(result.Call, isOutgoing),
                camera: result.Handoff?.Camera == true, muted: result.Handoff?.Muted == true);
            _ = LoadTranscriptAsync(_active!);
            return true;
        }
        catch (ApiException ex)
        {
            if (!rejoin)
            {
                _app.ShowNotice(ex.UserMessage);
            }
            return false;
        }
    }

    public async Task HangUpAsync()
    {
        if (_active is not { IsEnded: false } active)
        {
            return;
        }
        active.LeftByUser = true;
        try
        {
            var call = await _app.Api.LeaveAsync(active.Ringid);
            _open[call.Ringid] = call;
        }
        catch (ApiException ex) when (ex.Code is "call_ended" or "not_participant" or "not_found" or "conflict")
        {
            // Already gone on the server.
        }
        catch (ApiException ex)
        {
            _app.ShowNotice(ex.UserMessage);
        }
        if (ReferenceEquals(_active, active))
        {
            Finish(active, active.Phase == CallPhase.Voicemail && active.IsOutgoing ? "MESSAGE SENT" : "CALL ENDED", null);
        }
        HistoryChanged?.Invoke();
    }

    public void ToggleMute()
    {
        if (_active is not { } active)
        {
            return;
        }
        if (active.WaitsForNotice)
        {
            // The microphone stays muted until this device agrees: the notice comes back instead
            // (the mute button is off meanwhile, so this is only a safeguard).
            if (!active.IsEnded)
            {
                ShowRecordingNoticeOverCall();
            }
            return;
        }
        active.IsMuted = !active.IsMuted;
        _media?.SetMuted(active.IsMuted);
    }

    public void SetInputDevice(string? id)
    {
        _app.Preferences.InputDeviceId = id;
        _app.Preferences.Save();
        _media?.SetInputDevice(id);
    }

    public void SetOutputDevice(string? id)
    {
        _app.Preferences.OutputDeviceId = id;
        _app.Preferences.Save();
        _media?.SetOutputDevice(id);
    }

    private Account PrimaryFor(Call call, bool isOutgoing)
    {
        if (!isOutgoing && call.CreatedBy.Uuid != MyUuid)
        {
            return call.CreatedBy;
        }
        var other = call.Invitations.FirstOrDefault(i => i.To.Uuid != MyUuid)?.To
                    ?? call.Participants.FirstOrDefault(p => p.Account.Uuid != MyUuid)?.Account;
        return other ?? call.CreatedBy;
    }

    private void Begin(Call call, MediaGrant? grant, bool isOutgoing, Account primary, bool camera = false, bool muted = false)
    {
        var active = new ActiveCall(call, isOutgoing, primary) { IsMuted = muted, IsCameraWanted = camera };
        // Connected before this device agreed to the recording notice (answered from the toast, or
        // rejoined after a restart): it joins muted, so none of this person's audio reaches the
        // room, the recording, the transcription or a representative until they agree. The camera
        // waits as well.
        if (NeedsRecordingNotice)
        {
            active.WaitsForNotice = true;
            active.MutedForNotice = !muted;
            active.IsMuted = true;
        }
        _active = active;
        ApplyFeatures(active);
        UpdateActive(active, call);
        ActiveChanged?.Invoke();
        UpdateElsewhere();
        if (grant is not null)
        {
            ConnectMedia(active, grant);
        }
        if (active.Phase == CallPhase.Active)
        {
            _ = LoadTranscriptAsync(active);
        }
        if (active.WaitsForNotice && !active.IsEnded)
        {
            ShowRecordingNoticeOverCall();
        }
    }

    private void UpdateActive(ActiveCall active, Call call)
    {
        var previous = active.Phase;
        active.Call = call;
        var mine = call.ParticipantFor(MyUuid);

        if (!call.IsOpen || mine is null || !mine.IsJoined)
        {
            if (!active.IsEnded)
            {
                Finish(active, EndStatus(active, call), EndDetail(active, call));
            }
            return;
        }
        if (active.IsEnded)
        {
            // Hung up or moved away here while the call goes on; the outcome stays on screen.
            return;
        }

        if (_media is not null && mine.Device?.DeviceId is { Length: > 0 } carrier && carrier != MyDeviceId)
        {
            // Another of our devices took the call (the handoff event may arrive after this).
            MovedAway(active, mine.Device);
            return;
        }

        UpdatePeers(active, call);
        switch (call.State)
        {
            case CallStates.Ringing:
                active.Phase = active.MediaConnected || !active.IsOutgoing ? CallPhase.Ringing : CallPhase.Calling;
                active.Status = active.Phase == CallPhase.Ringing ? "RINGING" : "CALLING…";
                active.Detail = "";
                if (active.IsOutgoing)
                {
                    _ = _app.Sounds.PlayLoopAsync(Sound.Ringback);
                }
                break;
            case CallStates.Active:
                active.Phase = CallPhase.Active;
                active.Detail = "";
                if (previous != CallPhase.Active)
                {
                    StopRingback();
                    _ = _app.Sounds.PlayOnceAsync(Sound.Connected);
                    _ = LoadTranscriptAsync(active);
                }
                UpdateClock(active);
                break;
            case CallStates.Voicemail:
                active.Phase = CallPhase.Voicemail;
                StopRingback();
                active.Status = "LEAVE A MESSAGE AFTER THE BEEP";
                active.Detail = VoicemailDetail(active, call);
                // A voicemail is sound only.
                active.IsCameraWanted = false;
                _ = SyncCameraAsync();
                break;
        }
        RefreshVideo(active);
    }

    private void UpdatePeers(ActiveCall active, Call call)
    {
        var wanted = new List<(Account Account, bool Ringing, string? Identity)>();
        foreach (var participant in call.JoinedParticipants.Where(p => p.Account.Uuid != MyUuid))
        {
            wanted.Add((participant.Account, false, participant.MediaIdentity));
        }
        foreach (var invitation in call.Invitations.Where(i => i.State == InvitationStates.Ringing && i.To.Uuid != MyUuid))
        {
            if (wanted.All(w => w.Account.Uuid != invitation.To.Uuid))
            {
                wanted.Add((invitation.To, true, null));
            }
        }

        for (var index = active.Peers.Count - 1; index >= 0; index--)
        {
            if (wanted.All(w => w.Account.Uuid != active.Peers[index].Uuid))
            {
                active.Peers.RemoveAt(index);
            }
        }
        foreach (var (account, ringing, identity) in wanted)
        {
            var peer = active.Peers.FirstOrDefault(p => p.Uuid == account.Uuid);
            if (peer is null)
            {
                peer = new CallPeer(account);
                active.Peers.Add(peer);
            }
            peer.Account = account;
            peer.IsRinging = ringing;
            peer.MediaIdentity = identity;
            if (account.Uuid == active.Primary.Uuid)
            {
                active.Primary.Account = account;
            }
        }
        active.RaiseTitleChanged();
    }

    private static string VoicemailDetail(ActiveCall active, Call call)
    {
        var invitation = call.Invitations.FirstOrDefault(i => i.To.Uuid == active.Primary.Uuid) ?? call.Invitations.FirstOrDefault();
        return invitation?.State switch
        {
            InvitationStates.Declined => string.IsNullOrWhiteSpace(invitation.Reason) ? "DECLINED" : $"DECLINED · {invitation.Reason}",
            InvitationStates.Busy => "BUSY",
            InvitationStates.Missed => "NO ANSWER",
            _ => "",
        };
    }

    private static string EndStatus(ActiveCall active, Call call)
    {
        if (active.Phase == CallPhase.Voicemail && active.IsOutgoing)
        {
            return "MESSAGE SENT";
        }
        return call.EndReason switch
        {
            EndReasons.Cancelled => "CANCELLED",
            EndReasons.Declined => "DECLINED",
            EndReasons.Missed => "NO ANSWER",
            EndReasons.Busy => "BUSY",
            EndReasons.Failed => "CALL FAILED",
            EndReasons.ServerRestart => "CALL DROPPED",
            _ => "CALL ENDED",
        };
    }

    private static string? EndDetail(ActiveCall active, Call call)
    {
        if (call.EndReason == EndReasons.Declined)
        {
            var reason = call.Invitations.FirstOrDefault(i => i.State == InvitationStates.Declined)?.Reason;
            return string.IsNullOrWhiteSpace(reason) ? null : reason;
        }
        return null;
    }

    private void Finish(ActiveCall active, string status, string? detail)
    {
        if (active.IsEnded)
        {
            return;
        }
        active.Phase = CallPhase.Ended;
        active.Status = status;
        active.Detail = detail ?? "";
        foreach (var peer in active.Peers)
        {
            peer.IsSpeaking = false;
        }
        EndVideo(active);
        EndMove(active.Ringid);
        StopRingback();
        _ = _app.Sounds.PlayOnceAsync(Sound.Ended);
        var media = _media;
        _media = null;
        if (media is not null)
        {
            _ = media.DisconnectAsync();
        }
        if (_notice is { IsAnswered: true })
        {
            // The notice over this call stays until it is answered, over the window now.
            NoticeChanged?.Invoke();
        }

        // Leave the outcome on screen for a moment, then return to the app.
        var close = _app.Dispatcher.CreateTimer();
        close.Interval = TimeSpan.FromSeconds(2.2);
        close.IsRepeating = false;
        close.Tick += (timer, _) =>
        {
            timer.Stop();
            if (ReferenceEquals(_active, active))
            {
                _active = null;
                ActiveChanged?.Invoke();
                UpdateElsewhere();
            }
        };
        close.Start();
        HistoryChanged?.Invoke();
    }

    /// <summary>Another of this account's devices took the call: drop our audio and say where it went.</summary>
    private void MovedAway(ActiveCall active, DeviceRef? device)
    {
        Finish(active, "MOVED", null);
        active.Banner = $"Moved to {Format.DeviceLabel(device)}";
    }

    private void StopRingback()
    {
        if (_app.Sounds.IsLooping(Sound.Ringback))
        {
            _app.Sounds.StopLoop();
        }
    }

    // ---- media ----------------------------------------------------------------------------------

    private void ConnectMedia(ActiveCall active, MediaGrant? grant)
    {
        if (grant is null)
        {
            return;
        }
        var previous = _media;
        _media = null;
        if (previous is not null)
        {
            _ = previous.DisconnectAsync();
        }
        // The new room says again whose camera is on; ours comes back once it is connected.
        _cameras.Clear();
        active.IsCameraOn = false;
        active.SiliconsSee = grant.SiliconVideo;
        RefreshVideo(active);
        try
        {
            // A rejoin while the call still waits for the recording notice stays muted too.
            var muted = active.IsMuted || active.WaitsForNotice;
            _media = CallMedia.Connect(grant, _app.Preferences.InputDeviceId, _app.Preferences.OutputDeviceId, muted, (media, e) =>
            {
                // The microphone level (10 Hz) has no consumer on this screen.
                if (e.Type != MediaEventTypes.LocalLevel)
                {
                    _app.Post(() => OnMediaEvent(active, media, e));
                }
            });
        }
        catch (MediaUnavailableException ex)
        {
            _app.ShowNotice(ex.Message);
        }
    }

    private void OnMediaEvent(ActiveCall active, CallMedia media, MediaEvent e)
    {
        if (!ReferenceEquals(_media, media) || !ReferenceEquals(_active, active))
        {
            return;
        }
        switch (e.Type)
        {
            case MediaEventTypes.State:
                OnMediaState(active, e.State, e.Reason);
                break;
            case MediaEventTypes.ActiveSpeakers:
                var speaking = e.Identities.ToHashSet();
                foreach (var peer in active.Peers)
                {
                    peer.IsSpeaking = peer.MediaIdentity is not null && speaking.Contains(peer.MediaIdentity);
                }
                break;
            case MediaEventTypes.Camera when e.Identity is { } identity:
                OnCamera(active, media, identity, e.On);
                break;
            case MediaEventTypes.ParticipantLeft when e.Identity is { } identity:
                OnCamera(active, media, identity, on: false);
                break;
        }
    }

    private void OnMediaState(ActiveCall active, string? state, string? reason)
    {
        switch (state)
        {
            case "connected":
                active.MediaConnected = true;
                active.RejoinAttempts = 0;
                if (active.Phase == CallPhase.Calling)
                {
                    active.Phase = CallPhase.Ringing;
                    active.Status = "RINGING";
                }
                else if (active.Phase == CallPhase.Active)
                {
                    UpdateClock(active);
                }
                _ = SyncCameraAsync();
                break;
            case "reconnecting":
                if (active.Phase == CallPhase.Active)
                {
                    active.Status = "RECONNECTING…";
                }
                break;
            case "disconnected":
                active.MediaConnected = false;
                if (active.IsEnded || active.LeftByUser)
                {
                    return;
                }
                if (active.RejoinAttempts >= MaxRejoinAttempts)
                {
                    _app.ShowNotice(string.IsNullOrWhiteSpace(reason) ? "Call audio was lost." : $"Call audio was lost: {reason}");
                    _ = HangUpAsync();
                    return;
                }
                active.RejoinAttempts++;
                if (active.Phase == CallPhase.Active)
                {
                    active.Status = "RECONNECTING…";
                }
                _ = RejoinAfterDelayAsync(active);
                break;
        }
    }

    private async Task RejoinAfterDelayAsync(ActiveCall active)
    {
        while (true)
        {
            await Task.Delay(TimeSpan.FromSeconds(2 * active.RejoinAttempts));
            if (!IsCurrent(active) || await ClaimAsync(active.Ringid, rejoin: true))
            {
                return;
            }

            // The claim was refused or the server was unreachable. The call may simply be over
            // (its room closes when it ends, which also drops the audio), so ask the server.
            try
            {
                Apply(await _app.Api.GetCallAsync(active.Ringid));
            }
            catch (ApiException ex) when (ex.Status is 403 or 404 or 410)
            {
                if (IsCurrent(active))
                {
                    Finish(active, "CALL ENDED", null);
                }
            }
            catch (ApiException)
            {
                // Offline; try again below while attempts remain.
            }
            if (!IsCurrent(active))
            {
                return;
            }
            if (active.RejoinAttempts >= MaxRejoinAttempts)
            {
                _app.ShowNotice("Call audio was lost.");
                await HangUpAsync();
                return;
            }
            active.RejoinAttempts++;
        }
    }

    private bool IsCurrent(ActiveCall active) => ReferenceEquals(_active, active) && !active.IsEnded && !active.LeftByUser;

    // ---- handoff ----------------------------------------------------------------------------------

    private void OnHandoff(HandoffData data)
    {
        // Some device took the call: nobody is asked for it anymore.
        EndOffered(data.Ringid);
        EndMove(data.Ringid);
        if (data.DeviceId == MyDeviceId)
        {
            return;
        }
        if (_active is { } active && active.Ringid == data.Ringid && !active.IsEnded)
        {
            var device = data.Device ?? DeviceIn(_open.GetValueOrDefault(data.Ringid), data.DeviceId);
            MovedAway(active, device);
            if (device is null)
            {
                _ = NameMovedDeviceAsync(active, data.DeviceId);
            }
        }
        UpdateElsewhere();
    }

    private static DeviceRef? DeviceIn(Call? call, string deviceId) =>
        call?.Participants.Select(p => p.Device).FirstOrDefault(d => d?.DeviceId == deviceId);

    /// <summary>An older server's handoff names no device: read it from the call instead.</summary>
    private async Task NameMovedDeviceAsync(ActiveCall active, string deviceId)
    {
        try
        {
            var call = await _app.Api.GetCallAsync(active.Ringid);
            if (DeviceIn(call, deviceId) is { } device && ReferenceEquals(_active, active))
            {
                active.Banner = $"Moved to {Format.DeviceLabel(device)}";
            }
            Apply(call);
        }
        catch (ApiException)
        {
            // "Moved to another device" stays.
        }
    }

    private void UpdateElsewhere()
    {
        ElsewhereCall? next = null;
        foreach (var call in _open.Values)
        {
            if (OtherDeviceCarrying(call) is not { } device)
            {
                continue;
            }
            var others = call.JoinedParticipants.Where(p => p.Account.Uuid != MyUuid).Select(p => p.Account.Label).ToList();
            var with = others.Count == 0 ? "a call" : $"a call with {string.Join(", ", others)}";
            next = new ElsewhereCall(call.Ringid, $"On {with} on {Format.DeviceLabel(device)}");
            break;
        }
        if (next != _elsewhere)
        {
            _elsewhere = next;
            ElsewhereChanged?.Invoke();
        }
        // A notice waiting to move a call here goes away once that call ended or moved.
        if (_notice is { Action: RecordingNoticeAction.SwitchHere, Ringid: { } waiting } && !IsCarriedElsewhere(waiting))
        {
            CloseRecordingNotice();
        }
    }

    /// <summary>The other device of this account that carries <paramref name="call"/>, while it is on and not here.</summary>
    private DeviceRef? OtherDeviceCarrying(Call call)
    {
        if (call.State != CallStates.Active || _active?.Ringid == call.Ringid)
        {
            return null;
        }
        var mine = call.ParticipantFor(MyUuid);
        if (mine is not { IsJoined: true } || mine.Device is null || mine.Device.DeviceId == MyDeviceId)
        {
            return null;
        }
        return mine.Device;
    }

    private bool IsCarriedElsewhere(string ringid) => _open.TryGetValue(ringid, out var call) && OtherDeviceCarrying(call) is not null;

    // ---- transcript -------------------------------------------------------------------------------

    private async Task LoadTranscriptAsync(ActiveCall active)
    {
        if (active.TranscriptRequested)
        {
            return;
        }
        active.TranscriptRequested = true;
        try
        {
            // Pages run oldest first; only the latest lines matter on the live screen.
            var latest = new List<TranscriptEntry>();
            long after = 0;
            for (var pages = 0; pages < 20; pages++)
            {
                var page = await _app.Api.GetTranscriptAsync(active.Ringid, after);
                latest.AddRange(page.Items);
                if (latest.Count > 30)
                {
                    latest.RemoveRange(0, latest.Count - 30);
                }
                if (page.Items.Count == 0 || page.NextAfterSeq <= after)
                {
                    break;
                }
                after = page.NextAfterSeq;
            }
            foreach (var entry in latest)
            {
                AddEntry(active, entry);
            }
        }
        catch (ApiException)
        {
            // Live entries still arrive over the socket; a later trigger may try again.
            active.TranscriptRequested = false;
        }
    }

    private void AddEntry(ActiveCall active, TranscriptEntry entry)
    {
        if (!active.SeenSeqs.Add(entry.Seq))
        {
            return;
        }
        var actor = entry.Actor;
        var who = actor is null ? "" : actor.Uuid == MyUuid ? "YOU" : Format.Pixel(actor.Label);
        TranscriptLine? line = entry.Kind switch
        {
            EntryKinds.Speech when !string.IsNullOrWhiteSpace(entry.Text) =>
                new TranscriptLine($"s:{entry.Seq}", who, entry.Text!.Trim(), false, false, actor?.Uuid) { Seq = entry.Seq },
            EntryKinds.Joined => SystemLine(entry, $"{who} JOINED"),
            EntryKinds.Left => SystemLine(entry, $"{who} LEFT"),
            EntryKinds.Invited => SystemLine(entry, $"{who} INVITED {Format.Pixel(entry.DataAccount("invitee")?.Label ?? "SOMEONE")}"),
            EntryKinds.Declined => SystemLine(entry, string.IsNullOrWhiteSpace(entry.DataString("reason"))
                ? $"{who} DECLINED"
                : $"{who} DECLINED · {entry.DataString("reason")}"),
            EntryKinds.Missed => SystemLine(entry, $"{who} DIDN'T ANSWER"),
            EntryKinds.Busy => SystemLine(entry, $"{who} WAS BUSY"),
            EntryKinds.Answered => SystemLine(entry, "ANSWERED"),
            EntryKinds.Note when !string.IsNullOrWhiteSpace(entry.Text) => SystemLine(entry, Format.Pixel(entry.Text!)),
            _ => null,
        };
        if (line is null)
        {
            return;
        }
        if (entry.Kind == EntryKinds.Speech && actor is not null)
        {
            FinishInterim(active, entry.SegmentId, actor.Uuid);
        }
        // Final lines run in seq order (the stored transcript can land after live entries, as on
        // a rejoin mid-call); live interim lines stay below them.
        var index = active.Transcript.Count;
        for (var i = 0; i < active.Transcript.Count; i++)
        {
            if (active.Transcript[i].IsInterim || active.Transcript[i].Seq > entry.Seq)
            {
                index = i;
                break;
            }
        }
        active.Transcript.Insert(index, line);
        TrimTranscript(active);
    }

    /// <summary>
    /// Removes the interim line a final speech entry replaces: the one for its segment, or the
    /// speaker's newest when the entry names none. That speaker's older interim lines go too,
    /// since their segments can no longer be finalised out of order.
    /// </summary>
    private static void FinishInterim(ActiveCall active, string? segmentId, string speakerUuid)
    {
        if (segmentId is not null)
        {
            if (active.FinishedSegments.Count >= 1024)
            {
                active.FinishedSegments.Clear();
            }
            active.FinishedSegments.Add(segmentId);
        }
        var transcript = active.Transcript;
        var index = -1;
        for (var i = transcript.Count - 1; i >= 0; i--)
        {
            var candidate = transcript[i];
            if (candidate.IsInterim && (segmentId is null ? candidate.SpeakerUuid == speakerUuid : candidate.Key == $"p:{segmentId}"))
            {
                index = i;
                break;
            }
        }
        if (index < 0)
        {
            return;
        }
        var speaker = transcript[index].SpeakerUuid;
        for (var i = index; i >= 0; i--)
        {
            if (transcript[i].IsInterim && transcript[i].SpeakerUuid == speaker)
            {
                transcript.RemoveAt(i);
            }
        }
    }

    private static TranscriptLine SystemLine(TranscriptEntry entry, string text) =>
        new($"e:{entry.Seq}", "", text.Trim(), false, true, null) { Seq = entry.Seq };

    private void AddPartial(ActiveCall active, TranscriptPartialData partial)
    {
        var segment = partial.SegmentId is { Length: > 0 } id ? id : null;
        if (string.IsNullOrWhiteSpace(partial.Text) || (segment is not null && active.FinishedSegments.Contains(segment)))
        {
            return;
        }
        // Without a segment id, one interim line per speaker.
        var key = segment is not null ? $"p:{segment}" : $"p:speaker:{partial.Speaker.Uuid}";
        var existing = active.Transcript.FirstOrDefault(l => l.Key == key);
        if (existing is not null)
        {
            existing.Text = partial.Text.Trim();
            return;
        }
        var who = partial.Speaker.Uuid == MyUuid ? "YOU" : Format.Pixel(partial.Speaker.Label);
        active.Transcript.Add(new TranscriptLine(key, who, partial.Text.Trim(), true, false, partial.Speaker.Uuid));
        TrimTranscript(active);
    }

    private static void TrimTranscript(ActiveCall active)
    {
        while (active.Transcript.Count > TranscriptKeep)
        {
            active.Transcript.RemoveAt(0);
        }
        var count = active.Transcript.Count;
        for (var i = 0; i < count; i++)
        {
            var age = count - 1 - i;
            active.Transcript[i].Opacity = Math.Max(0.18, 1.0 - age * 0.14);
        }
    }

    // ---- housekeeping -----------------------------------------------------------------------------

    private void OnTick()
    {
        if (_active is { Phase: CallPhase.Active } active)
        {
            UpdateClock(active);
        }
        var now = _app.ServerNow;
        foreach (var expired in Incoming.Where(i => i.Invitation.ExpiresAt.AddSeconds(3) < now).ToList())
        {
            Dismiss(expired);
        }
        ExpireOffers(now);
    }

    private void UpdateClock(ActiveCall active)
    {
        if (active.Call.AnsweredAt is { } answered)
        {
            active.Timer = Format.Clock(_app.ServerNow - answered);
        }
        if (active.Status != "RECONNECTING…" || active.MediaConnected)
        {
            active.Status = active.MediaConnected ? "ON CALL" : "CONNECTING…";
        }
    }

    /// <summary>Signs out or shuts down: drops audio and every ringing UI without touching the server.</summary>
    public async Task ResetAsync()
    {
        foreach (var incoming in Incoming.ToList())
        {
            Dismiss(incoming);
        }
        _app.Sounds.StopLoop();
        var media = _media;
        _media = null;
        if (media is not null)
        {
            await media.DisconnectAsync();
        }
        _open.Clear();
        _handled.Clear();
        _cameras.Clear();
        ResetOffers();
        if (_active is { } active)
        {
            active.IsCameraWanted = false;
            _active = null;
            ActiveChanged?.Invoke();
        }
        if (_elsewhere is not null)
        {
            _elsewhere = null;
            ElsewhereChanged?.Invoke();
        }
        if (_notice is not null)
        {
            _notice = null;
            NoticeChanged?.Invoke();
        }
    }

    // ---- recording notice -------------------------------------------------------------------------

    /// <summary>This device has not agreed to the current recording notice yet.</summary>
    public bool NeedsRecordingNotice => !RecordingNotice.IsAccepted(_app.Preferences);

    /// <summary>
    /// Where the notice shows now: one about this device's live call shows over that call's
    /// screen; every other one, and one whose call has ended, over the whole window.
    /// </summary>
    public RecordingNoticePlacement? NoticePlacement
    {
        get
        {
            if (_notice is not { } notice || !_app.IsSignedIn)
            {
                return null;
            }
            return notice.IsAnswered && _active is { IsEnded: false }
                ? RecordingNoticePlacement.CallScreen
                : RecordingNoticePlacement.Window;
        }
    }

    /// <summary>
    /// Right after sign-in, and on each launch signed in until this sign-in has answered it: the
    /// notice once, so that this device has normally agreed before a call can be answered from a
    /// toast.
    /// </summary>
    public void OfferRecordingNotice()
    {
        if (!NeedsRecordingNotice || RecordingNotice.WasOffered(_app.Preferences) || _notice is not null)
        {
            return;
        }
        SetNotice(RecordingNoticeRequest.Welcome());
    }

    /// <summary>
    /// Holds a call action until the person has agreed to the recording notice. Returns true when
    /// the action waits for the notice.
    /// </summary>
    private bool HoldForRecordingNotice(RecordingNoticeRequest request)
    {
        if (!NeedsRecordingNotice)
        {
            return false;
        }
        SetNotice(request);
        return true;
    }

    /// <summary>
    /// The notice over the live call that waits for it, in place of whatever call action was
    /// waiting for it, since this call now comes first.
    /// </summary>
    private void ShowRecordingNoticeOverCall()
    {
        if (!NeedsRecordingNotice || _notice is { IsAnswered: true })
        {
            return;
        }
        SetNotice(RecordingNoticeRequest.Answered());
    }

    /// <summary>"Agree and continue": remembers the agreement on this device and carries on with the call.</summary>
    public void AgreeToRecordingNotice()
    {
        if (_notice is not { } request)
        {
            return;
        }
        RecordingNotice.Accept(_app.Preferences);
        // The call that waited goes on with the microphone, unless the person muted it themselves.
        if (_active is { WaitsForNotice: true } active)
        {
            active.WaitsForNotice = false;
            if (active.MutedForNotice)
            {
                active.MutedForNotice = false;
                active.IsMuted = false;
                _media?.SetMuted(false);
            }
            _ = SyncCameraAsync();
        }
        CloseRecordingNotice();
        switch (request.Action)
        {
            case RecordingNoticeAction.Place when request.To is { } to:
                _ = StartCallAsync(to, request.Camera);
                break;
            case RecordingNoticeAction.Answer when request.Incoming is { } waiting:
                // Only while it still rings.
                if (Incoming.FirstOrDefault(i => i.InvitationId == waiting.InvitationId) is { } ringing)
                {
                    _ = AcceptNowAsync(ringing, request.Camera);
                }
                break;
            case RecordingNoticeAction.SwitchHere when request.Ringid is { } ringid:
                if (IsCarriedElsewhere(ringid))
                {
                    _ = ClaimAsync(ringid, rejoin: false);
                }
                break;
        }
    }

    /// <summary>
    /// "Not now": drops the call action that waited, and over a call that waits with the
    /// microphone muted, ends that call. The notice comes back before the next call, and the one
    /// after sign-in only after the next sign-in.
    /// </summary>
    public void DismissRecordingNotice()
    {
        if (_notice is not { } request)
        {
            return;
        }
        RecordingNotice.MarkOffered(_app.Preferences);
        CloseRecordingNotice();
        if (request.IsAnswered && _active is { IsEnded: false, WaitsForNotice: true })
        {
            _ = HangUpAsync();
        }
    }

    private void SetNotice(RecordingNoticeRequest request)
    {
        _notice = request;
        NoticeChanged?.Invoke();
    }

    private void CloseRecordingNotice()
    {
        var closed = _notice;
        _notice = null;
        // A notice about another call took the place of the one over this device's live call:
        // that call still has no agreement, so its notice comes back.
        if (closed is { IsAnswered: false } && _active is { IsEnded: false, WaitsForNotice: true } && NeedsRecordingNotice)
        {
            _notice = RecordingNoticeRequest.Answered();
        }
        NoticeChanged?.Invoke();
    }
}
