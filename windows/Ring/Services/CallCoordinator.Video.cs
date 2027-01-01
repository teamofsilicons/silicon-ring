using Ring.Api;
using Ring.Media;
using Ring.ViewModels;
using Windows.Graphics.Capture;

namespace Ring.Services;

/// <summary>
/// Cameras and shared screens on the call this device carries: everyone else's, and this PC's own.
/// </summary>
public sealed partial class CallCoordinator
{
    // The identities whose camera is on in the current room, this device's not included, and whether
    // it is their screen that shows. A camera can come before the call says who it belongs to, so they
    // are kept apart from the people.
    private readonly Dictionary<string, bool> _cameras = [];
    private bool _syncingVideo;

    // What this PC shares on the call, and whether the room has it.
    private GraphicsCaptureItem? _screen;
    private bool _screenIsOn;

    private const string NotShared = "Ring couldn't share your screen.";

    /// <summary>This Windows can capture a screen.</summary>
    private static readonly Lazy<bool> CanCapture = new(() => ScreenCapture.IsSupported);

    /// <summary>What a person shows of themselves.</summary>
    private enum Shown
    {
        Nothing,
        Camera,
        Screen,
    }

    /// <summary>The server knows video calls.</summary>
    public bool CanVideo => _app.Meta?.Has(Features.Video) == true;

    /// <summary>A video call can be placed to this account: any carbon, and a silicon when silicons see video.</summary>
    public bool OffersVideo(Account account) =>
        CanVideo && (!account.IsSilicon || _app.Meta?.Has(Features.SiliconVideo) == true);

    /// <summary>The server can ask another device to take a call.</summary>
    public bool CanMove => _app.Meta?.Has(Features.Handoff) == true;

    /// <summary>What the server can do became known (<see cref="AppServices.Meta"/>).</summary>
    public void RefreshFeatures()
    {
        if (_active is { } active)
        {
            ApplyFeatures(active);
            RefreshVideo(active);
        }
    }

    private void ApplyFeatures(ActiveCall active)
    {
        active.CanMove = CanMove;
        UpdateRemovable(active);
    }

    /// <summary>
    /// Gives each person on the call their camera or screen, and offers this PC's when someone can
    /// see it.
    /// </summary>
    private void RefreshVideo(ActiveCall active)
    {
        foreach (var peer in active.Peers)
        {
            var screen = false;
            var shows = !active.IsEnded && peer.MediaIdentity is { } identity && _cameras.TryGetValue(identity, out screen);
            peer.IsScreen = shows && screen;
            peer.Feed = shows ? _media?.FeedFor(peer.MediaIdentity!) : null;
        }
        var isSeen = active.Peers.Any(p => !p.Account.IsSilicon || active.SiliconsSee);
        active.OffersCamera = (CanVideo || active.Call.Video) &&
                              active.Phase is CallPhase.Calling or CallPhase.Ringing or CallPhase.Active && isSeen;
        active.OffersSharing = active.Phase == CallPhase.Active && (isSeen || active.IsSharing) &&
                               _app.Meta?.Has(Features.ScreenShare) == true && CanCapture.Value;
        active.RaiseVideoChanged();
    }

    private void OnCamera(ActiveCall active, CallMedia media, string identity, bool on, bool screen = false)
    {
        if (identity == media.LocalIdentity)
        {
            // This PC's own is followed where it is turned on and off.
            return;
        }
        if (on)
        {
            _cameras[identity] = screen;
        }
        else if (_cameras.Remove(identity))
        {
            media.FeedFor(identity).Clear();
        }
        RefreshVideo(active);
    }

    private void EndVideo(ActiveCall active)
    {
        _cameras.Clear();
        active.IsCameraWanted = false;
        active.IsCameraOn = false;
        active.CameraProblem = CameraProblem.None;
        ForgetScreen(active);
        RefreshVideo(active);
    }

    // ---- this PC's camera or screen ---------------------------------------------------------------

    /// <summary>The camera button. A camera takes the place of a shared screen.</summary>
    public void ToggleCamera()
    {
        if (_active is not { IsEnded: false, WaitsForNotice: false } active)
        {
            return;
        }
        active.CameraProblem = CameraProblem.None;
        active.IsCameraWanted = !active.IsCameraWanted;
        if (active.IsCameraWanted)
        {
            ForgetScreen(active);
        }
        _ = SyncVideoAsync();
    }

    /// <summary>
    /// The Share button: what is shared ends, or Windows asks over <paramref name="window"/> what
    /// to share in place of the camera.
    /// </summary>
    public async Task ToggleSharingAsync(nint window)
    {
        if (_active is not { Phase: CallPhase.Active, WaitsForNotice: false, IsChoosingScreen: false } active)
        {
            return;
        }
        if (active.IsSharing)
        {
            StopSharing();
            return;
        }
        GraphicsCaptureItem? chosen = null;
        active.IsChoosingScreen = true;
        try
        {
            chosen = await ScreenCapture.PickAsync(window);
        }
        catch (Exception ex) when (ScreenCapture.IsFromWindows(ex))
        {
            LocalLog.Write($"Windows did not ask what to share: 0x{ex.HResult:X8} {ex.Message}");
            _app.ShowNotice(NotShared);
        }
        finally
        {
            active.IsChoosingScreen = false;
        }
        // The call may be over by the time something was chosen.
        if (chosen is not null && IsCurrent(active) && active.Phase == CallPhase.Active)
        {
            Share(active, chosen);
        }
    }

    private void Share(ActiveCall active, GraphicsCaptureItem item)
    {
        _screen = item;
        active.IsSharing = true;
        active.IsCameraWanted = false;
        active.CameraProblem = CameraProblem.None;
        _ = SyncVideoAsync();
    }

    public void StopSharing()
    {
        if (_active is { } active)
        {
            ForgetScreen(active);
            RefreshVideo(active);
            _ = SyncVideoAsync();
        }
    }

    private void ForgetScreen(ActiveCall active)
    {
        _screen = null;
        active.IsSharing = false;
    }

    private Shown Wanted(ActiveCall active) => active switch
    {
        { WaitsForNotice: true } => Shown.Nothing,
        { Phase: CallPhase.Active } when _screen is not null => Shown.Screen,
        { IsCameraWanted: true } => Shown.Camera,
        _ => Shown.Nothing,
    };

    /// <summary>
    /// Turns the camera or the screen on or off until the call has what the person wants. Both take
    /// a moment and the person, the room or the call may change meanwhile, so each step looks at
    /// them afresh.
    /// </summary>
    private async Task SyncVideoAsync()
    {
        if (_syncingVideo)
        {
            return;
        }
        _syncingVideo = true;
        try
        {
            while (_active is { IsEnded: false, MediaConnected: true } active && _media is { } media)
            {
                var wanted = Wanted(active);
                var shown = active.IsCameraOn ? Shown.Camera : _screenIsOn ? Shown.Screen : Shown.Nothing;
                if (wanted == shown)
                {
                    return;
                }
                if (shown != Shown.Nothing)
                {
                    active.IsCameraOn = false;
                    _screenIsOn = false;
                    await media.StopVideoAsync();
                }
                else if (wanted == Shown.Camera)
                {
                    await TurnCameraOnAsync(active, media);
                }
                else if (_screen is { } screen)
                {
                    await TurnScreenOnAsync(active, media, screen);
                }
            }
        }
        finally
        {
            _syncingVideo = false;
        }
    }

    private async Task TurnCameraOnAsync(ActiveCall active, CallMedia media)
    {
        var problem = await media.StartCameraAsync(active.Self, stopped => _app.Post(() => OnCameraStopped(media, stopped)));
        if (!ReferenceEquals(_media, media))
        {
            // The room was left or replaced, and that turned its camera off.
            return;
        }
        if (problem == CameraProblem.None)
        {
            active.IsCameraOn = true;
        }
        else
        {
            // The call goes on without it.
            active.IsCameraWanted = false;
            active.CameraProblem = problem;
        }
    }

    private async Task TurnScreenOnAsync(ActiveCall active, CallMedia media, GraphicsCaptureItem screen)
    {
        var isOn = await media.StartScreenAsync(screen, () => _app.Post(() => OnScreenEnded(screen)));
        if (!ReferenceEquals(_media, media))
        {
            return;
        }
        if (isOn)
        {
            _screenIsOn = true;
        }
        else if (ReferenceEquals(_screen, screen))
        {
            ForgetScreen(active);
            RefreshVideo(active);
            _app.ShowNotice(NotShared);
        }
    }

    /// <summary>The camera went away on its own: unplugged, or taken by another app.</summary>
    private void OnCameraStopped(CallMedia media, CameraProblem problem)
    {
        if (_active is not { IsEnded: false } active || !ReferenceEquals(_media, media))
        {
            return;
        }
        active.IsCameraWanted = false;
        active.CameraProblem = problem;
        _ = SyncVideoAsync();
    }

    /// <summary>The window that was shared was closed, or the display unplugged.</summary>
    private void OnScreenEnded(GraphicsCaptureItem screen)
    {
        if (ReferenceEquals(_screen, screen))
        {
            StopSharing();
            _app.ShowNotice("Your screen is no longer shared.", isError: false);
        }
    }
}
