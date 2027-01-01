using System.Collections.Concurrent;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using System.Text.Json;
using System.Text.Json.Nodes;
using Ring.Api;
using Ring.Services;
using Windows.Graphics.Capture;

namespace Ring.Media;

public sealed record AudioDevice(string Id, string Name, bool IsDefault);

/// <summary>One event from ring_ffi (see the event list in ring_ffi.h).</summary>
public sealed class MediaEvent
{
    public string Type { get; init; } = "";
    public string? State { get; init; }
    public string? Reason { get; init; }
    public string? Identity { get; init; }
    public List<string> Identities { get; init; } = [];
    public double Level { get; init; }
    public bool Muted { get; init; }
    public bool On { get; init; }

    /// <summary>What the camera event is about is a shared screen.</summary>
    public bool Screen { get; init; }
}

public static class MediaEventTypes
{
    public const string State = "state";
    public const string ParticipantJoined = "participant_joined";
    public const string ParticipantLeft = "participant_left";
    public const string ActiveSpeakers = "active_speakers";
    public const string LocalLevel = "local_level";
    public const string RemoteMuted = "remote_muted";
    public const string Camera = "camera";
}

/// <summary>
/// Call media for one LiveKit room through ring_ffi.dll: one microphone track published, every
/// remote track played, with WebRTC echo cancellation; this PC's camera or its screen when one is
/// on, and the pictures of everyone else's. Events are raised on a background thread.
/// </summary>
public sealed class CallMedia
{
    private readonly object _gate = new();
    private readonly ConcurrentDictionary<string, VideoFeed> _feeds = new();
    private readonly SemaphoreSlim _videoTurn = new(1, 1);
    private nint _handle;
    // Native calls under way: pictures come from another thread, and turning the camera on takes
    // seconds. The handle is only freed when none is left, and none starts after _closing.
    private int _calls;
    private bool _closing;
    private GCHandle _self;
    // The camera or the screen this PC sends: one of them at a time.
    private IVideoSource? _video;
    private bool _videoStarted;

    private readonly Action<CallMedia, MediaEvent> _onEvent;

    private CallMedia(MediaGrant grant, Action<CallMedia, MediaEvent> onEvent)
    {
        Grant = grant;
        _onEvent = onEvent;
    }

    public MediaGrant Grant { get; }

    /// <summary>The local participant's LiveKit identity.</summary>
    public string LocalIdentity => Grant.Identity;

    /// <summary>Whether ring_ffi.dll can be loaded at all.</summary>
    public static bool IsAvailable
    {
        get
        {
            try
            {
                return RingFfi.Version() != 0;
            }
            catch (Exception ex) when (ex is DllNotFoundException or EntryPointNotFoundException or BadImageFormatException)
            {
                return false;
            }
        }
    }

    public static string? NativeVersion
    {
        get
        {
            try
            {
                var ptr = RingFfi.Version();
                return ptr == 0 ? null : Marshal.PtrToStringUTF8(ptr);
            }
            catch (Exception ex) when (ex is DllNotFoundException or EntryPointNotFoundException or BadImageFormatException)
            {
                return null;
            }
        }
    }

    /// <summary>Pre-connects silently while a call rings; <see cref="Connect"/> promotes it on accept.</summary>
    public static void PrepareStandby(MediaGrant grant)
    {
        try
        {
            RingFfi.Standby(grant.Url, grant.Token, grant.Room, grant.Identity);
        }
        catch (Exception ex) when (ex is DllNotFoundException or EntryPointNotFoundException or BadImageFormatException)
        {
            // Fall back to connecting on accept.
        }
    }

    /// <summary>Drops a ringing standby connection (or all of them when <paramref name="room"/> is null).</summary>
    public static void DropStandby(string? room = null)
    {
        try
        {
            RingFfi.StandbyDrop(room);
        }
        catch (Exception ex) when (ex is DllNotFoundException or EntryPointNotFoundException or BadImageFormatException)
        {
            // Ignore when native library is absent.
        }
    }

    /// <summary>
    /// Starts joining the room and returns at once; progress arrives as <c>state</c> events on
    /// <paramref name="onEvent"/>, on a background thread. The handler is in place before the
    /// native side starts, so an early failure is never missed.
    /// Throws <see cref="MediaUnavailableException"/> when the native library is missing or refuses.
    /// </summary>
    public static unsafe CallMedia Connect(MediaGrant grant, string? inputDeviceId, string? outputDeviceId, bool muted, Action<CallMedia, MediaEvent> onEvent)
    {
        var media = new CallMedia(grant, onEvent);
        var options = new JsonObject
        {
            ["input_device"] = inputDeviceId,
            ["output_device"] = outputDeviceId,
            ["muted"] = muted,
            ["room"] = grant.Room,
            ["identity"] = grant.Identity,
        };
        media._self = GCHandle.Alloc(media);
        try
        {
            delegate* unmanaged[Cdecl]<nint, byte*, void> callback = &OnNativeEvent;
            var handle = RingFfi.Connect(grant.Url, grant.Token, options.ToJsonString(), (nint)callback, GCHandle.ToIntPtr(media._self));
            if (handle == 0)
            {
                throw new MediaUnavailableException(RingFfi.LastErrorMessage());
            }
            lock (media._gate)
            {
                media._handle = handle;
            }
            delegate* unmanaged[Cdecl]<nint, byte*, byte*, int, int, int, void> onFrame = &OnNativeFrame;
            RingFfi.SetFrameCallback(handle, (nint)onFrame, GCHandle.ToIntPtr(media._self));
            return media;
        }
        catch (Exception ex) when (ex is DllNotFoundException or EntryPointNotFoundException or BadImageFormatException)
        {
            media._self.Free();
            throw new MediaUnavailableException("Call audio is unavailable because ring_ffi.dll could not be loaded.", ex);
        }
        catch
        {
            if (media._self.IsAllocated)
            {
                media._self.Free();
            }
            throw;
        }
    }

    public bool IsMuted => Call(RingFfi.IsMuted) == 1;

    public void SetMuted(bool muted) => Call(handle => RingFfi.SetMuted(handle, muted ? 1 : 0));

    /// <summary>Switches the microphone; null selects the system default.</summary>
    public bool SetInputDevice(string? id) => Call(handle => RingFfi.SetInputDevice(handle, id)) == RingFfi.Ok;

    /// <summary>Switches the speaker or headset; null selects the system default.</summary>
    public bool SetOutputDevice(string? id) => Call(handle => RingFfi.SetOutputDevice(handle, id)) == RingFfi.Ok;

    /// <summary>
    /// Runs one native call while the handle is live, on the caller's thread and beside any other;
    /// <see cref="RingFfi.ErrInvalidArgument"/> once the room is being left.
    /// </summary>
    private int Call(Func<nint, int> call)
    {
        if (!TryEnter(out var handle))
        {
            return RingFfi.ErrInvalidArgument;
        }
        try
        {
            return call(handle);
        }
        finally
        {
            Exit();
        }
    }

    private bool TryEnter(out nint handle)
    {
        lock (_gate)
        {
            handle = _closing ? 0 : _handle;
            if (handle == 0)
            {
                return false;
            }
            _calls++;
            return true;
        }
    }

    private void Exit()
    {
        lock (_gate)
        {
            _calls--;
            Monitor.PulseAll(_gate);
        }
    }

    // ---- cameras and screens ------------------------------------------------------------------------

    /// <summary>The pictures of one person's camera or screen, by their identity in the room.</summary>
    public VideoFeed FeedFor(string identity) => _feeds.GetOrAdd(identity, _ => new VideoFeed());

    /// <summary>
    /// Turns this PC's camera on for everyone on the call and for <paramref name="selfView"/>. The
    /// room must be connected, and no screen shared. Call it on the UI thread.
    /// <paramref name="onStopped"/> is raised on another thread when the camera goes away on its own.
    /// </summary>
    public async Task<CameraProblem> StartCameraAsync(VideoFeed selfView, Action<CameraProblem> onStopped)
    {
        await _videoTurn.WaitAsync();
        try
        {
            if (_video is not null || IsClosing)
            {
                return CameraProblem.None;
            }
            selfView.Clear();
            CameraCapture camera;
            try
            {
                camera = await CameraCapture.OpenAsync(
                    (in Nv12Frame frame) =>
                    {
                        selfView.PublishPreview(frame);
                        PushFrame(frame);
                    },
                    onStopped);
            }
            catch (CameraException ex)
            {
                return ex.Problem;
            }
            if (await PublishAsync(camera, handle => RingFfi.CameraStart(handle, camera.Width, camera.Height)))
            {
                return CameraProblem.None;
            }
            selfView.Clear();
            return CameraProblem.Failed;
        }
        finally
        {
            _videoTurn.Release();
        }
    }

    /// <summary>
    /// Shares a screen or a window of this PC with everyone on the call. The room must be
    /// connected, and the camera off. <paramref name="onEnded"/> is raised on another thread when
    /// there is nothing left to share. False when it can't be shared.
    /// </summary>
    public async Task<bool> StartScreenAsync(GraphicsCaptureItem item, Action onEnded)
    {
        await _videoTurn.WaitAsync();
        try
        {
            if (_video is not null || IsClosing)
            {
                return true;
            }
            ScreenCapture screen;
            try
            {
                screen = await Task.Run(() => ScreenCapture.Open(item, onEnded));
            }
            catch (Exception ex) when (ScreenCapture.IsFromWindows(ex))
            {
                LocalLog.Write($"the screen could not be captured: 0x{ex.HResult:X8} {ex.Message}");
                return false;
            }
            if (!await PublishAsync(screen, handle => RingFfi.ScreenStart(handle, screen.Width, screen.Height)))
            {
                return false;
            }
            // Only now: the library drops what comes before, and a screen where nothing moves has
            // no second picture.
            screen.Send(PushScreen);
            return true;
        }
        finally
        {
            _videoTurn.Release();
        }
    }

    /// <summary>
    /// Publishes what <paramref name="source"/> captures. The source runs first, so that one that
    /// can't start is never announced to the others. False when it could not be published; the
    /// source is stopped then.
    /// </summary>
    private async Task<bool> PublishAsync(IVideoSource source, Func<nint, int> start)
    {
        // Leaving from here on stops this source too (LeaveAsync).
        var left = false;
        lock (_gate)
        {
            left = _closing;
            _video = left ? null : source;
        }
        if (left)
        {
            await source.StopAsync();
            return true;
        }
        var result = await Task.Run(() => Call(handle =>
        {
            var code = start(handle);
            if (code == RingFfi.Ok)
            {
                _videoStarted = true;
            }
            else
            {
                LocalLog.Write($"{source.GetType().Name} could not be published: {RingFfi.LastErrorMessage()}");
            }
            return code;
        }));
        if (result == RingFfi.Ok || IsClosing)
        {
            return true;
        }
        lock (_gate)
        {
            _video = null;
        }
        await source.StopAsync();
        return false;
    }

    /// <summary>Turns this PC's camera off, or stops sharing its screen, and lets go of it.</summary>
    public async Task StopVideoAsync()
    {
        await _videoTurn.WaitAsync();
        try
        {
            IVideoSource? source;
            lock (_gate)
            {
                source = _video;
                _video = null;
            }
            if (source is null)
            {
                return;
            }
            await source.StopAsync();
            await Task.Run(() => Call(handle =>
            {
                _videoStarted = false;
                return RingFfi.VideoStop(handle);
            }));
        }
        finally
        {
            _videoTurn.Release();
        }
    }

    private bool IsClosing
    {
        get
        {
            lock (_gate)
            {
                return _closing;
            }
        }
    }

    private unsafe void PushFrame(in Nv12Frame frame)
    {
        if (!TryEnter(out var handle))
        {
            return;
        }
        try
        {
            RingFfi.CameraPushNv12(handle, frame.Y, frame.YStride, frame.Uv, frame.UvStride, frame.Width, frame.Height);
        }
        finally
        {
            Exit();
        }
    }

    private unsafe void PushScreen(nint bgra, int stride, int width, int height)
    {
        if (!TryEnter(out var handle))
        {
            return;
        }
        try
        {
            RingFfi.ScreenPushBgra(handle, (byte*)bgra, stride, width, height);
        }
        finally
        {
            Exit();
        }
    }

    // ---- leaving ------------------------------------------------------------------------------------

    /// <summary>Leaves the room and releases the audio devices and the camera or screen. Safe to call more than once.</summary>
    public Task DisconnectAsync()
    {
        IVideoSource? source;
        lock (_gate)
        {
            if (_closing || _handle == 0)
            {
                return Task.CompletedTask;
            }
            // From here on no native call starts, pictures included.
            _closing = true;
            source = _video;
            _video = null;
        }
        return Task.Run(() => LeaveAsync(source));
    }

    /// <summary>
    /// In the one order that is safe: the camera or the screen and its last picture, the native
    /// calls still under way, the same in the library, the frame callback, and only then the handle.
    /// </summary>
    private async Task LeaveAsync(IVideoSource? source)
    {
        if (source is not null)
        {
            await source.StopAsync().ConfigureAwait(false);
        }
        nint handle;
        lock (_gate)
        {
            if (_calls > 0)
            {
                // The camera can take seconds to come on; nothing is heard from here meanwhile.
                RingFfi.SetMuted(_handle, 1);
            }
            while (_calls > 0)
            {
                Monitor.Wait(_gate);
            }
            handle = _handle;
            _handle = 0;
        }
        if (_videoStarted)
        {
            RingFfi.VideoStop(handle);
        }
        RingFfi.SetFrameCallback(handle, 0, 0);
        // ring_media_disconnect blocks until LiveKit has left; no callback runs afterwards,
        // so the GC handle can go.
        RingFfi.Disconnect(handle);
        if (_self.IsAllocated)
        {
            _self.Free();
        }
    }

    public static IReadOnlyList<AudioDevice> InputDevices() => ParseDevices(() => RingFfi.InputDevicesJson());

    public static IReadOnlyList<AudioDevice> OutputDevices() => ParseDevices(() => RingFfi.OutputDevicesJson());

    private static IReadOnlyList<AudioDevice> ParseDevices(Func<nint> query)
    {
        try
        {
            var json = RingFfi.TakeString(query());
            if (string.IsNullOrEmpty(json))
            {
                return [];
            }
            using var doc = JsonDocument.Parse(json);
            var devices = new List<AudioDevice>();
            foreach (var item in doc.RootElement.EnumerateArray())
            {
                var id = item.TryGetProperty("id", out var idValue) ? idValue.GetString() : null;
                var name = item.TryGetProperty("name", out var nameValue) ? nameValue.GetString() : null;
                var isDefault = item.TryGetProperty("is_default", out var def) && def.ValueKind == JsonValueKind.True;
                if (!string.IsNullOrEmpty(id))
                {
                    devices.Add(new AudioDevice(id, string.IsNullOrWhiteSpace(name) ? id : name, isDefault));
                }
            }
            return devices;
        }
        catch (Exception ex) when (ex is DllNotFoundException or EntryPointNotFoundException or BadImageFormatException or JsonException or InvalidOperationException)
        {
            return [];
        }
    }

    private void Dispatch(string json)
    {
        MediaEvent? parsed;
        try
        {
            parsed = JsonSerializer.Deserialize<MediaEvent>(json, RingJson.Options);
        }
        catch (JsonException)
        {
            return;
        }
        if (parsed is not null)
        {
            _onEvent(this, parsed);
        }
    }

    [UnmanagedCallersOnly(CallConvs = new[] { typeof(CallConvCdecl) })]
    private static unsafe void OnNativeEvent(nint context, byte* eventJson)
    {
        // Exceptions must never unwind into native code.
        try
        {
            if (context == 0 || eventJson is null)
            {
                return;
            }
            if (GCHandle.FromIntPtr(context).Target is CallMedia media)
            {
                media.Dispatch(Marshal.PtrToStringUTF8((nint)eventJson) ?? "");
            }
        }
        catch (Exception)
        {
            // Dropped: a malformed event is not worth a crash.
        }
    }

    [UnmanagedCallersOnly(CallConvs = new[] { typeof(CallConvCdecl) })]
    private static unsafe void OnNativeFrame(nint context, byte* identity, byte* bgra, int width, int height, int stride)
    {
        try
        {
            if (context == 0 || identity is null || bgra is null)
            {
                return;
            }
            if (GCHandle.FromIntPtr(context).Target is CallMedia media && Marshal.PtrToStringUTF8((nint)identity) is { Length: > 0 } person)
            {
                media.FeedFor(person).Publish(bgra, width, height, stride);
            }
        }
        catch (Exception)
        {
            // Dropped: the next picture is on its way.
        }
    }
}

public sealed class MediaUnavailableException : Exception
{
    public MediaUnavailableException(string message, Exception? inner = null) : base(message, inner)
    {
    }
}
