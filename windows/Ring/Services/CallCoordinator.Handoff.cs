using Ring.Api;
using Ring.ViewModels;

namespace Ring.Services;

/// <summary>
/// Moving a call between this account's devices: asking another one to take the call this device
/// carries, being asked, and links to a call. The device that takes it claims the call's media,
/// as with "Switch to this PC".
/// </summary>
public sealed partial class CallCoordinator
{
    // How long a link to a call waits for the offer that comes with it, for example while Ring starts.
    private static readonly TimeSpan LinkWait = TimeSpan.FromSeconds(15);

    private OfferedCall? _offered;
    private PendingMove? _move;
    private (string Ringid, DateTimeOffset Until)? _link;

    /// <summary>The device this one asked to take a call.</summary>
    private sealed record PendingMove(string Ringid, DeviceRef To, DateTimeOffset ExpiresAt);

    /// <summary>
    /// The call another device asks this one to take, while the question shows. The recording
    /// notice comes first; the question is back after "Not now" there.
    /// </summary>
    public OfferedCall? Offered => _notice is null ? _offered : null;

    /// <summary>The question appeared or went away. It also hides while <see cref="Notice"/> shows.</summary>
    public event Action? OfferedChanged;

    /// <summary>Another device just asked this one to take a call.</summary>
    public event Action<OfferedCall>? OfferReceived;

    // ---- offers -----------------------------------------------------------------------------------

    private void PutOffer(Call call, HandoffOffer offer)
    {
        Apply(call);
        if (offer.ExpiresAt <= _app.ServerNow || CarrierOf(offer.Ringid) == offer.To.DeviceId)
        {
            // Over, or taken already: the event that says so can overtake this one.
            return;
        }
        if (offer.To.DeviceId != MyDeviceId)
        {
            // A new offer replaces the one before it.
            EndOffered(offer.Ringid);
            EndMove(offer.Ringid);
            if (offer.From?.DeviceId == MyDeviceId && _active is { IsEnded: false } active && active.Ringid == offer.Ringid)
            {
                SetMove(new PendingMove(offer.Ringid, offer.To, offer.ExpiresAt));
            }
            return;
        }

        EndMove(offer.Ringid);
        var received = new OfferedCall(call, offer, MyUuid);
        _offered = received;
        OfferedChanged?.Invoke();
        if (_link is { } link && link.Ringid == offer.Ringid && link.Until > _app.ServerNow)
        {
            // Opened from a link before the offer was here.
            _link = null;
            _ = TakeOfferAsync();
            return;
        }
        OfferReceived?.Invoke(received);
    }

    /// <summary>The device of this account that a call is on now.</summary>
    private string? CarrierOf(string ringid) =>
        _open.TryGetValue(ringid, out var call) && call.ParticipantFor(MyUuid) is { IsJoined: true } mine ? mine.Device?.DeviceId : null;

    /// <summary>The asked device turned the call down, or the asking one took the question back.</summary>
    private void OnHandoffWithdrawn(HandoffWithdrawnData data)
    {
        EndOffered(data.Ringid);
        if (_move is not { } move || move.Ringid != data.Ringid)
        {
            return;
        }
        SetMove(null);
        if (data.By?.DeviceId != MyDeviceId)
        {
            TellNotTaken(move);
        }
    }

    /// <summary>An offer is over once the call ended, this person left it, or the asked device has it.</summary>
    private void UpdateOffers(Call call)
    {
        var on = call.IsOpen && call.ParticipantFor(MyUuid) is { IsJoined: true };
        var carrier = on ? call.ParticipantFor(MyUuid)?.Device?.DeviceId : null;
        if (_offered is { } offered && offered.Ringid == call.Ringid && (!on || carrier == MyDeviceId))
        {
            EndOffered(call.Ringid);
        }
        if (_move is { } move && move.Ringid == call.Ringid && (!on || carrier == move.To.DeviceId))
        {
            SetMove(null);
        }
    }

    private void ExpireOffers(DateTimeOffset now)
    {
        if (_offered is { } offered && offered.Offer.ExpiresAt <= now)
        {
            EndOffered(offered.Ringid);
        }
        if (_move is { } move && move.ExpiresAt <= now)
        {
            SetMove(null);
            TellNotTaken(move);
        }
    }

    private void EndOffered(string ringid)
    {
        if (_offered?.Ringid != ringid)
        {
            return;
        }
        _offered = null;
        _app.Notifications.RemoveOffered(ringid);
        OfferedChanged?.Invoke();
    }

    private void EndMove(string ringid)
    {
        if (_move?.Ringid == ringid)
        {
            SetMove(null);
        }
    }

    private void SetMove(PendingMove? move)
    {
        _move = move;
        if (_active is { } active)
        {
            active.Asking = move is null ? null : $"Asking {Format.DeviceLabel(move.To)}…";
        }
    }

    private void TellNotTaken(PendingMove move) =>
        _app.ShowNotice($"{Format.DeviceLabelFirst(move.To)} didn't take the call.", isError: false);

    private void ResetOffers()
    {
        if (_offered is { } offered)
        {
            EndOffered(offered.Ringid);
        }
        SetMove(null);
        _link = null;
    }

    // ---- moving this device's call away -------------------------------------------------------------

    /// <summary>The device this call is on, which can't be asked to take it.</summary>
    public string? CarrierOfActive => _active is { } active ? CarrierOf(active.Ringid) : null;

    /// <summary>Asks another device to take this call. It stays here until that device does.</summary>
    public async Task<bool> OfferMoveAsync(DeviceRef device)
    {
        if (_active is not { IsEnded: false } active)
        {
            return false;
        }
        try
        {
            var offered = await _app.Api.OfferHandoffAsync(active.Ringid, device.DeviceId);
            if (IsCurrent(active))
            {
                PutOffer(offered.Call, offered.Offer);
            }
            return true;
        }
        catch (ApiException ex)
        {
            _app.ShowNotice(ex.Code == "device_offline"
                ? $"{Format.DeviceLabelFirst(device)} isn't connected to Ring. Open the app there and try again."
                : ex.UserMessage);
            return false;
        }
    }

    public async Task CancelMoveAsync()
    {
        if (_move is not { } move)
        {
            return;
        }
        SetMove(null);
        try
        {
            await _app.Api.WithdrawHandoffAsync(move.Ringid);
        }
        catch (ApiException ex) when (ex.Status is 403 or 404 or 409 or 410)
        {
            // The call is over, or it moved: there is nothing left to take back.
        }
        catch (ApiException ex)
        {
            _app.ShowNotice(ex.UserMessage);
        }
    }

    // ---- taking a call here -------------------------------------------------------------------------

    /// <summary>"Take call": the question goes away once the call is here.</summary>
    public Task TakeOfferAsync() => _offered is { } offered ? SwitchHereAsync(offered.Ringid) : Task.CompletedTask;

    /// <summary>"Not now": the call stays where it is.</summary>
    public async Task DeclineOfferAsync(string ringid)
    {
        EndOffered(ringid);
        try
        {
            await _app.Api.WithdrawHandoffAsync(ringid);
        }
        catch (ApiException)
        {
            // It ends by itself within a minute.
        }
    }

    /// <summary>"Take call" on a notification, where only the call's id is known.</summary>
    public async Task TakeByIdAsync(string ringid)
    {
        if (_active is { IsEnded: false } active && active.Ringid == ringid)
        {
            return;
        }
        if (!await EnsureKnownAsync(ringid))
        {
            return;
        }
        if (!IsCarriedElsewhere(ringid))
        {
            _app.ShowNotice("That call can't be continued here anymore.", isError: false);
            return;
        }
        await SwitchHereAsync(ringid);
    }

    /// <summary>
    /// A link to a call was opened. A call that another device offers this one is taken at once;
    /// one that is on another device shows with "Switch to this PC". False when neither is the
    /// case, so that its details can show.
    /// </summary>
    public async Task<bool> OpenLinkAsync(string ringid)
    {
        if (_active is { IsEnded: false } active && active.Ringid == ringid)
        {
            return true;
        }
        if (_offered?.Ringid == ringid)
        {
            await TakeOfferAsync();
            return true;
        }
        _link = (ringid, _app.ServerNow + LinkWait);
        return await EnsureKnownAsync(ringid, quietly: true) && IsCarriedElsewhere(ringid);
    }

    private async Task<bool> EnsureKnownAsync(string ringid, bool quietly = false)
    {
        if (_open.ContainsKey(ringid))
        {
            return true;
        }
        try
        {
            Apply(await _app.Api.GetCallAsync(ringid));
            return true;
        }
        catch (ApiException ex)
        {
            if (!quietly)
            {
                _app.ShowNotice(ex.UserMessage);
            }
            return false;
        }
    }
}
