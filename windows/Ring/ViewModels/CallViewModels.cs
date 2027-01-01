using System.Collections.ObjectModel;
using Microsoft.UI.Xaml;
using Ring.Api;
using Ring.Media;

namespace Ring.ViewModels;

public enum CallPhase
{
    /// <summary>Outgoing: placing the call and joining the room.</summary>
    Calling,
    /// <summary>Outgoing: the callee's devices are ringing.</summary>
    Ringing,
    /// <summary>Answered; audio connected or connecting.</summary>
    Active,
    /// <summary>The caller is leaving a voicemail after the beep.</summary>
    Voicemail,
    Ended,
}

/// <summary>Someone shown on the call screen: a joined participant or a person still being rung.</summary>
public sealed class CallPeer : ObservableObject
{
    private Account _account;
    private bool _isRinging;
    private bool _isSpeaking;
    private VideoFeed? _feed;
    private bool _isScreen;
    private bool _isRemovable;
    private bool _isLeaving;

    public CallPeer(Account account)
    {
        _account = account;
    }

    public string Uuid => _account.Uuid;

    public Account Account
    {
        get => _account;
        set
        {
            if (Set(ref _account, value))
            {
                OnPropertyChanged(nameof(Name));
                OnPropertyChanged(nameof(Handle));
                OnPropertyChanged(nameof(RemoveName));
                OnPropertyChanged(nameof(SiliconBadgeVisibility));
            }
        }
    }

    public string Name => _account.Label;

    /// <summary>The id under the name; empty when the id is already the name (no display name).</summary>
    public string Handle => _account.HasDisplayName ? _account.Id : "";

    public Visibility SiliconBadgeVisibility => _account.IsSilicon ? Visibility.Visible : Visibility.Collapsed;

    public string? MediaIdentity { get; set; }

    public bool IsRinging
    {
        get => _isRinging;
        set
        {
            if (Set(ref _isRinging, value))
            {
                OnPropertyChanged(nameof(StatusText));
                OnPropertyChanged(nameof(PeerOpacity));
                OnPropertyChanged(nameof(RingingVisibility));
                OnPropertyChanged(nameof(RemoveLabel));
                OnPropertyChanged(nameof(RemoveName));
            }
        }
    }

    public Visibility RingingVisibility => _isRinging ? Visibility.Visible : Visibility.Collapsed;

    public bool IsSpeaking
    {
        get => _isSpeaking;
        set
        {
            if (Set(ref _isSpeaking, value))
            {
                OnPropertyChanged(nameof(SpeakingVisibility));
            }
        }
    }

    public Visibility SpeakingVisibility => _isSpeaking ? Visibility.Visible : Visibility.Collapsed;

    /// <summary>What shows of this person is their screen.</summary>
    public bool IsScreen
    {
        get => _isScreen;
        set => Set(ref _isScreen, value);
    }

    /// <summary>This person's camera while it is on, or the screen they share, otherwise null.</summary>
    public VideoFeed? Feed
    {
        get => _feed;
        set
        {
            if (Set(ref _feed, value))
            {
                OnPropertyChanged(nameof(VideoVisibility));
                OnPropertyChanged(nameof(FaceVisibility));
            }
        }
    }

    public Visibility VideoVisibility => _feed is null ? Visibility.Collapsed : Visibility.Visible;

    /// <summary>The avatar in the tile of someone without a camera on.</summary>
    public Visibility FaceVisibility => _feed is null ? Visibility.Visible : Visibility.Collapsed;

    public string StatusText => _isRinging ? "RINGING" : Format.Pixel(_account.Id);

    public double PeerOpacity => _isRinging ? 0.55 : 1.0;

    // ---- taking them off the call -------------------------------------------------------------------

    /// <summary>This person may take them off the call, or stop it ringing for them.</summary>
    public bool IsRemovable
    {
        get => _isRemovable;
        set
        {
            if (Set(ref _isRemovable, value))
            {
                OnPropertyChanged(nameof(RemoveVisibility));
            }
        }
    }

    public Visibility RemoveVisibility => Vis.Of(_isRemovable);

    /// <summary>They are being taken off right now.</summary>
    public bool IsLeaving
    {
        get => _isLeaving;
        set
        {
            if (Set(ref _isLeaving, value))
            {
                OnPropertyChanged(nameof(CanRemove));
            }
        }
    }

    public bool CanRemove => !_isLeaving;

    public string RemoveLabel => _isRinging ? "Stop" : "Remove";

    public string RemoveName => _isRinging ? $"Stop ringing {Name}" : $"Remove {Name} from the call";
}

/// <summary>The call this device carries: outgoing, in progress, or leaving a voicemail.</summary>
public sealed class ActiveCall : ObservableObject
{
    private Call _call;
    private CallPhase _phase;
    private string _status = "CALLING…";
    private string _detail = "";
    private string _timer = "";
    private bool _isMuted;
    private bool _waitsForNotice;
    private string? _banner;
    private bool _mediaConnected;
    private bool _offersCamera;
    private bool _isCameraWanted;
    private bool _isCameraOn;
    private CameraProblem _cameraProblem;
    private bool _offersSharing;
    private bool _isSharing;
    private bool _isChoosingScreen;
    private bool _canMove;
    private string? _asking;

    public ActiveCall(Call call, bool isOutgoing, Account primary)
    {
        _call = call;
        IsOutgoing = isOutgoing;
        Primary = new CallPeer(primary);
        _phase = isOutgoing ? CallPhase.Calling : CallPhase.Active;
    }

    public string Ringid => _call.Ringid;

    public Call Call
    {
        get => _call;
        set => Set(ref _call, value);
    }

    public bool IsOutgoing { get; }

    /// <summary>The person the hero screen is about: the callee, or whoever called us.</summary>
    public CallPeer Primary { get; }

    public ObservableCollection<CallPeer> Peers { get; } = [];

    public int RejoinAttempts { get; set; }

    public bool LeftByUser { get; set; }

    public CallPhase Phase
    {
        get => _phase;
        set
        {
            if (Set(ref _phase, value))
            {
                OnPropertyChanged(nameof(HeroVisibility));
                OnPropertyChanged(nameof(ConversationVisibility));
                OnPropertyChanged(nameof(RingsActive));
                OnPropertyChanged(nameof(DoneVisibility));
                OnPropertyChanged(nameof(ControlsVisibility));
                OnPropertyChanged(nameof(IsEnded));
                OnPropertyChanged(nameof(MoveVisibility));
                RaiseVideoChanged();
            }
        }
    }

    public bool IsEnded => _phase == CallPhase.Ended;

    /// <summary>Pixel status line: CALLING…, RINGING, ON CALL, LEAVE A MESSAGE AFTER THE BEEP, CALL ENDED.</summary>
    public string Status
    {
        get => _status;
        set => Set(ref _status, value);
    }

    /// <summary>A second pixel line, e.g. "DECLINED · In a meeting".</summary>
    public string Detail
    {
        get => _detail;
        set
        {
            if (Set(ref _detail, value))
            {
                OnPropertyChanged(nameof(DetailVisibility));
            }
        }
    }

    public Visibility DetailVisibility => string.IsNullOrEmpty(_detail) ? Visibility.Collapsed : Visibility.Visible;

    public string Timer
    {
        get => _timer;
        set => Set(ref _timer, value);
    }

    public bool IsMuted
    {
        get => _isMuted;
        set
        {
            if (Set(ref _isMuted, value))
            {
                OnPropertyChanged(nameof(MuteLabel));
                OnPropertyChanged(nameof(MutedVisibility));
                OnPropertyChanged(nameof(UnmutedVisibility));
            }
        }
    }

    /// <summary>
    /// Connected before this device agreed to the recording notice (answered from the toast, or
    /// rejoined after a restart): the microphone stays muted, and unmute stays off, until it agrees.
    /// </summary>
    public bool WaitsForNotice
    {
        get => _waitsForNotice;
        set
        {
            if (Set(ref _waitsForNotice, value))
            {
                OnPropertyChanged(nameof(CanToggleMute));
                OnPropertyChanged(nameof(CanToggleCamera));
                OnPropertyChanged(nameof(CanToggleSharing));
                OnPropertyChanged(nameof(CameraOnVisibility));
                OnPropertyChanged(nameof(CameraOffVisibility));
            }
        }
    }

    /// <summary>Muted by the app while the call waits for the recording notice, not by the person.</summary>
    public bool MutedForNotice { get; set; }

    public bool CanToggleMute => !_waitsForNotice;

    public string MuteLabel => _isMuted ? "UNMUTE" : "MUTE";

    public Visibility MutedVisibility => _isMuted ? Visibility.Visible : Visibility.Collapsed;

    public Visibility UnmutedVisibility => _isMuted ? Visibility.Collapsed : Visibility.Visible;

    public bool MediaConnected
    {
        get => _mediaConnected;
        set => Set(ref _mediaConnected, value);
    }

    // ---- cameras ------------------------------------------------------------------------------------

    /// <summary>This PC's own camera while it is on.</summary>
    public VideoFeed Self { get; } = new();

    /// <summary>The camera button shows: another carbon is on the call or ringing, and it isn't in voicemail.</summary>
    public bool OffersCamera
    {
        get => _offersCamera;
        set
        {
            if (Set(ref _offersCamera, value))
            {
                OnPropertyChanged(nameof(CameraVisibility));
            }
        }
    }

    public Visibility CameraVisibility => _offersCamera ? Visibility.Visible : Visibility.Collapsed;

    /// <summary>
    /// The person wants their camera on. It comes on as soon as the call can carry it, and comes
    /// back when the call reconnects.
    /// </summary>
    public bool IsCameraWanted
    {
        get => _isCameraWanted;
        set
        {
            if (Set(ref _isCameraWanted, value))
            {
                OnPropertyChanged(nameof(CameraOnVisibility));
                OnPropertyChanged(nameof(CameraOffVisibility));
            }
        }
    }

    /// <summary>The camera runs and the self view shows.</summary>
    public bool IsCameraOn
    {
        get => _isCameraOn;
        set
        {
            if (Set(ref _isCameraOn, value))
            {
                RaiseVideoChanged();
            }
        }
    }

    public bool CanToggleCamera => !_waitsForNotice;

    public Visibility CameraOnVisibility => _isCameraWanted && !_waitsForNotice ? Visibility.Visible : Visibility.Collapsed;

    public Visibility CameraOffVisibility => _isCameraWanted && !_waitsForNotice ? Visibility.Collapsed : Visibility.Visible;

    /// <summary>Why the camera isn't on although the person asked for it.</summary>
    public CameraProblem CameraProblem
    {
        get => _cameraProblem;
        set
        {
            if (Set(ref _cameraProblem, value))
            {
                OnPropertyChanged(nameof(HasCameraProblem));
                OnPropertyChanged(nameof(CameraProblemText));
                OnPropertyChanged(nameof(CameraSettingsVisibility));
            }
        }
    }

    public bool HasCameraProblem => _cameraProblem != CameraProblem.None;

    public string CameraProblemText => _cameraProblem switch
    {
        CameraProblem.None => "",
        CameraProblem.Denied => "Ring can't use your camera, so the call goes on without your video. Let desktop apps use the camera in Windows settings, then turn it on here.",
        CameraProblem.NotFound => "No camera was found, so the call goes on without your video.",
        CameraProblem.InUse => "Your camera is in use by another app. Close it there, then turn the camera on here.",
        CameraProblem.Stopped => "Your camera stopped. Turn it on again to go on with video.",
        _ => "Your camera could not be started.",
    };

    public Visibility CameraSettingsVisibility => _cameraProblem == CameraProblem.Denied ? Visibility.Visible : Visibility.Collapsed;

    // ---- this PC's screen ---------------------------------------------------------------------------

    /// <summary>The Share button shows: someone on the call can see a screen, and this Windows can capture one.</summary>
    public bool OffersSharing
    {
        get => _offersSharing;
        set
        {
            if (Set(ref _offersSharing, value))
            {
                OnPropertyChanged(nameof(ShareVisibility));
            }
        }
    }

    public Visibility ShareVisibility => Vis.Of(_offersSharing);

    /// <summary>The person shares their screen, in place of their camera.</summary>
    public bool IsSharing
    {
        get => _isSharing;
        set
        {
            if (Set(ref _isSharing, value))
            {
                OnPropertyChanged(nameof(SharingVisibility));
                OnPropertyChanged(nameof(NotSharingVisibility));
                RaiseVideoChanged();
            }
        }
    }

    public Visibility SharingVisibility => Vis.Of(_isSharing);

    public Visibility NotSharingVisibility => Vis.Of(!_isSharing);

    /// <summary>Windows asks the person what to share.</summary>
    public bool IsChoosingScreen
    {
        get => _isChoosingScreen;
        set
        {
            if (Set(ref _isChoosingScreen, value))
            {
                OnPropertyChanged(nameof(CanToggleSharing));
            }
        }
    }

    public bool CanToggleSharing => !_waitsForNotice && !_isChoosingScreen;

    // ---- what shows ---------------------------------------------------------------------------------

    /// <summary>A camera is on or a screen is shared with this person: the video takes the place of the avatars.</summary>
    public bool HasVideo => _phase == CallPhase.Active && (_isCameraOn || Peers.Any(p => p.Feed is not null));

    /// <summary>
    /// Something moves on screen, your own camera before the call is answered included; or the
    /// others look at this PC's screen.
    /// </summary>
    public bool ShowsVideo => HasVideo || _isSharing || HeroSelf is not null;

    public Visibility StageVisibility => HasVideo ? Visibility.Visible : Visibility.Collapsed;

    public Visibility RosterVisibility => HasVideo ? Visibility.Collapsed : Visibility.Visible;

    /// <summary>Silicons on the call see this PC's camera or screen.</summary>
    public bool SiliconsSee { get; set; }

    /// <summary>What a silicon on a call with video sees of it.</summary>
    public string SiliconNote =>
        !SiliconsSee ? "Silicons hear this call but don't see video."
        : _isSharing ? "Silicons on this call can see your screen."
        : "Silicons on this call can see your video.";

    public Visibility SiliconNoteVisibility =>
        Vis.Of((HasVideo || _isSharing) && Peers.Any(p => p.Account.IsSilicon && !p.IsRinging));

    public Visibility WaitingVisibility => HasVideo && Peers.Count == 0 ? Visibility.Visible : Visibility.Collapsed;

    /// <summary>The self view over the tiles.</summary>
    public VideoFeed? StageSelf => _isCameraOn && HasVideo ? Self : null;

    public Visibility StageSelfVisibility => StageSelf is null ? Visibility.Collapsed : Visibility.Visible;

    /// <summary>The self view while the call is still ringing out.</summary>
    public VideoFeed? HeroSelf => _isCameraOn && _phase is CallPhase.Calling or CallPhase.Ringing ? Self : null;

    public Visibility HeroSelfVisibility => HeroSelf is null ? Visibility.Collapsed : Visibility.Visible;

    /// <summary>A camera or a screen went on or off, or someone came or went.</summary>
    public void RaiseVideoChanged()
    {
        OnPropertyChanged(nameof(HasVideo));
        OnPropertyChanged(nameof(ShowsVideo));
        OnPropertyChanged(nameof(StageVisibility));
        OnPropertyChanged(nameof(RosterVisibility));
        OnPropertyChanged(nameof(SiliconNote));
        OnPropertyChanged(nameof(SiliconNoteVisibility));
        OnPropertyChanged(nameof(WaitingVisibility));
        OnPropertyChanged(nameof(StageSelf));
        OnPropertyChanged(nameof(StageSelfVisibility));
        OnPropertyChanged(nameof(HeroSelf));
        OnPropertyChanged(nameof(HeroSelfVisibility));
    }

    // ---- moving to another device -------------------------------------------------------------------

    /// <summary>The server can ask another device to take the call.</summary>
    public bool CanMove
    {
        get => _canMove;
        set
        {
            if (Set(ref _canMove, value))
            {
                OnPropertyChanged(nameof(MoveVisibility));
            }
        }
    }

    public Visibility MoveVisibility => _canMove && _phase == CallPhase.Active ? Visibility.Visible : Visibility.Collapsed;

    /// <summary>The device asked to take the call, while it has not answered: "Asking iPhone…".</summary>
    public string? Asking
    {
        get => _asking;
        set
        {
            if (Set(ref _asking, value))
            {
                OnPropertyChanged(nameof(AskingVisibility));
            }
        }
    }

    public Visibility AskingVisibility => string.IsNullOrEmpty(_asking) ? Visibility.Collapsed : Visibility.Visible;

    /// <summary>A beige banner over the controls, e.g. "Moved to iPhone".</summary>
    public string? Banner
    {
        get => _banner;
        set
        {
            if (Set(ref _banner, value))
            {
                OnPropertyChanged(nameof(BannerVisibility));
            }
        }
    }

    public Visibility BannerVisibility => string.IsNullOrEmpty(_banner) ? Visibility.Collapsed : Visibility.Visible;

    /// <summary>The big centred avatar while calling, ringing, in voicemail and at the end.</summary>
    public Visibility HeroVisibility => _phase == CallPhase.Active ? Visibility.Collapsed : Visibility.Visible;

    /// <summary>The people on the call, or their video, once it is answered.</summary>
    public Visibility ConversationVisibility => _phase == CallPhase.Active ? Visibility.Visible : Visibility.Collapsed;

    public Visibility DoneVisibility => _phase == CallPhase.Voicemail ? Visibility.Visible : Visibility.Collapsed;

    public Visibility ControlsVisibility => _phase == CallPhase.Ended ? Visibility.Collapsed : Visibility.Visible;

    public bool RingsActive => _phase is CallPhase.Calling or CallPhase.Ringing or CallPhase.Voicemail;

    public string Title => Peers.Count switch
    {
        0 => Primary.Name,
        1 => Peers[0].Name,
        2 => $"{Peers[0].Name} and {Peers[1].Name}",
        _ => $"{Peers[0].Name} and {Peers.Count - 1} others",
    };

    public void RaiseTitleChanged() => OnPropertyChanged(nameof(Title));
}

/// <summary>A call ringing for this account (shown in the ringing window and as a toast).</summary>
public sealed class IncomingCall : ObservableObject
{
    private Call _call;

    public IncomingCall(Call call, Invitation invitation, string myUuid)
    {
        _call = call;
        Invitation = invitation;
        MyUuid = myUuid;
    }

    public string Ringid => _call.Ringid;

    public string InvitationId => Invitation.InvitationId;

    public Invitation Invitation { get; private set; }

    public string MyUuid { get; }

    public Account Caller => Invitation.From;

    /// <summary>A video call: answering turns this PC's camera on, unless it is answered without.</summary>
    public bool IsVideo => _call.Video;

    public string LeadText => IsVideo ? "IS VIDEO CALLING" : "IS CALLING";

    public Visibility VideoVisibility => IsVideo ? Visibility.Visible : Visibility.Collapsed;

    public Call Call
    {
        get => _call;
        set
        {
            if (Set(ref _call, value))
            {
                OnPropertyChanged(nameof(AlsoOnCall));
                OnPropertyChanged(nameof(AlsoOnCallVisibility));
            }
        }
    }

    public void UpdateInvitation(Invitation invitation) => Invitation = invitation;

    /// <summary>"WITH ALICE, BOB" when others besides the caller are already on the call.</summary>
    public string? AlsoOnCall
    {
        get
        {
            var others = _call.JoinedParticipants
                .Where(p => p.Account.Uuid != Caller.Uuid && p.Account.Uuid != MyUuid)
                .Select(p => p.Account.Label)
                .ToList();
            return others.Count == 0 ? null : string.Join(", ", others);
        }
    }

    public Visibility AlsoOnCallVisibility => AlsoOnCall is null ? Visibility.Collapsed : Visibility.Visible;
}

/// <summary>A call another of this account's devices asks this one to take over.</summary>
public sealed class OfferedCall(Call call, HandoffOffer offer, string myUuid)
{
    public Call Call { get; } = call;

    public HandoffOffer Offer { get; } = offer;

    public string Ringid => Offer.Ringid;

    public string Question { get; } = $"Continue your call with {Format.Names(Format.PeopleOn(call, myUuid).Select(a => a.Label).ToList())} here?";

    /// <summary>"It's on iPhone now."</summary>
    public string Where { get; } = $"It's on {Format.DeviceLabel(offer.From)} now.";

    public Account? Person { get; } = Format.PeopleOn(call, myUuid).FirstOrDefault();
}

/// <summary>An active call this account is on from another device ("Switch to this PC").</summary>
public sealed record ElsewhereCall(string Ringid, string Message);
