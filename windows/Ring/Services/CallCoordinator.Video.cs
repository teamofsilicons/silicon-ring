using Ring.Api;
using Ring.Media;
using Ring.ViewModels;

namespace Ring.Services;

/// <summary>Cameras on the call this device carries: everyone else's, and this PC's own.</summary>
public sealed partial class CallCoordinator
{
    // The identities whose camera is on in the current room, this device's not included, and whether
    // it is their screen that shows. A camera can come before the call says who it belongs to, so they
    // are kept apart from the people.
    private readonly Dictionary<string, bool> _cameras = [];
    private bool _syncingCamera;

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

    private void ApplyFeatures(ActiveCall active) => active.CanMove = CanMove;

    /// <summary>Gives each person on the call their camera, and offers this PC's when someone can see it.</summary>
    private void RefreshVideo(ActiveCall active)
    {
        foreach (var peer in active.Peers)
        {
            var screen = false;
            var shows = !active.IsEnded && peer.MediaIdentity is { } identity && _cameras.TryGetValue(identity, out screen);
            peer.IsScreen = shows && screen;
            peer.Feed = shows ? _media?.FeedFor(peer.MediaIdentity!) : null;
        }
        active.OffersCamera = (CanVideo || active.Call.Video) &&
                              active.Phase is CallPhase.Calling or CallPhase.Ringing or CallPhase.Active &&
                              active.Peers.Any(p => !p.Account.IsSilicon || active.SiliconsSee);
        active.RaiseVideoChanged();
    }

    private void OnCamera(ActiveCall active, CallMedia media, string identity, bool on, bool screen = false)
    {
        if (identity == media.LocalIdentity)
        {
            // This PC's own camera is followed where it is turned on and off.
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
        RefreshVideo(active);
    }

    // ---- this PC's camera -------------------------------------------------------------------------

    public void ToggleCamera()
    {
        if (_active is not { IsEnded: false, WaitsForNotice: false } active)
        {
            return;
        }
        active.CameraProblem = CameraProblem.None;
        active.IsCameraWanted = !active.IsCameraWanted;
        _ = SyncCameraAsync();
    }

    /// <summary>
    /// Turns the camera on or off until it is what the person wants. Both take a moment and the
    /// person, the room or the call may change meanwhile, so each step looks at them afresh.
    /// </summary>
    private async Task SyncCameraAsync()
    {
        if (_syncingCamera)
        {
            return;
        }
        _syncingCamera = true;
        try
        {
            while (_active is { IsEnded: false, MediaConnected: true } active && _media is { } media)
            {
                var wanted = active.IsCameraWanted && !active.WaitsForNotice;
                if (wanted == active.IsCameraOn)
                {
                    return;
                }
                if (!wanted)
                {
                    active.IsCameraOn = false;
                    await media.StopCameraAsync();
                    continue;
                }

                var problem = await media.StartCameraAsync(active.Self, stopped => _app.Post(() => OnCameraStopped(media, stopped)));
                if (!ReferenceEquals(_media, media))
                {
                    // The room was left or replaced, and that turned its camera off.
                    continue;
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
        }
        finally
        {
            _syncingCamera = false;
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
        _ = SyncCameraAsync();
    }
}
