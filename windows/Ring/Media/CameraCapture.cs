using System.Diagnostics;
using System.Runtime.InteropServices;
using Ring.Services;
using Windows.Devices.Enumeration;
using Windows.Graphics.Imaging;
using Windows.Media.Capture;
using Windows.Media.Capture.Frames;
using Windows.Media.MediaProperties;
using WinRT;

namespace Ring.Media;

/// <summary>Why there is no picture from this PC's camera.</summary>
public enum CameraProblem
{
    None,

    /// <summary>Windows keeps desktop apps away from the camera (Settings, Privacy and security, Camera).</summary>
    Denied,

    /// <summary>No camera is connected.</summary>
    NotFound,

    /// <summary>Another app has the camera to itself.</summary>
    InUse,

    /// <summary>The camera, or sending its picture, could not be started.</summary>
    Failed,

    /// <summary>It ran and then stopped: unplugged, or taken by another app.</summary>
    Stopped,
}

public sealed class CameraException(CameraProblem problem, Exception? inner = null) : Exception(problem.ToString(), inner)
{
    public CameraProblem Problem { get; } = problem;
}

/// <summary>
/// This PC's camera through Windows.Media.Capture, as NV12 pictures of at most 1280 by 720, at
/// most 30 a second. Pictures arrive on Windows' own threads, one at a time; none arrives after
/// <see cref="StopAsync"/> has finished.
/// </summary>
public sealed class CameraCapture
{
    /// <summary>The picture is only valid during the call.</summary>
    public delegate void FrameHandler(in Nv12Frame frame);

    private const int TargetRate = 30;

    private static readonly Guid MemoryBufferByteAccess = new("5B0D3235-4DBA-4D44-865E-8F1D0E4FD04D");

    // One capture at a time in this app: a call that rejoins opens the camera again only after
    // the capture before it has let go of it.
    private static readonly SemaphoreSlim Device = new(1, 1);

    private readonly object _gate = new();
    private readonly FrameHandler _onFrame;
    private readonly Action<CameraProblem> _onStopped;
    private MediaCapture? _capture;
    private MediaFrameReader? _reader;
    private DeviceWatcher? _watcher;
    private string _deviceId = "";
    private byte[] _scaled = [];
    private long _nextFrameAt;
    private bool _running;
    private bool _stopped;
    private Task? _stopping;

    private CameraCapture(FrameHandler onFrame, Action<CameraProblem> onStopped)
    {
        _onFrame = onFrame;
        _onStopped = onStopped;
    }

    /// <summary>The size of the pictures the handler gets.</summary>
    public int Width { get; private set; }

    public int Height { get; private set; }

    /// <summary>
    /// Turns the camera on. Call it on the UI thread, as MediaCapture asks. <paramref name="onStopped"/>
    /// is raised once, on another thread, when the camera goes away on its own; stop the capture then.
    /// Throws <see cref="CameraException"/>.
    /// </summary>
    public static async Task<CameraCapture> OpenAsync(FrameHandler onFrame, Action<CameraProblem> onStopped)
    {
        await Device.WaitAsync();
        var camera = new CameraCapture(onFrame, onStopped);
        try
        {
            await camera.OpenAsync();
            return camera;
        }
        catch (Exception ex)
        {
            await camera.StopAsync();
            var problem = ProblemOf(ex);
            LocalLog.Write($"camera could not be started ({problem}): 0x{ex.HResult:X8} {ex.Message}");
            throw ex as CameraException ?? new CameraException(problem, ex);
        }
    }

    private async Task OpenAsync()
    {
        var device = await FindDeviceAsync() ?? throw new CameraException(CameraProblem.NotFound);
        _deviceId = device.Id;
        try
        {
            await StartAsync(MediaCaptureSharingMode.ExclusiveControl);
        }
        catch (Exception ex) when (ProblemOf(ex) is not (CameraProblem.Denied or CameraProblem.NotFound))
        {
            // Another app sets the camera's size and speed: take the pictures it gets.
            LocalLog.Write($"camera is shared: 0x{ex.HResult:X8}");
            await ReleaseAsync();
            await StartAsync(MediaCaptureSharingMode.SharedReadOnly);
        }
        lock (_gate)
        {
            _running = true;
        }
        Watch();
    }

    /// <summary>The camera that faces the person, or the first one.</summary>
    private static async Task<DeviceInformation?> FindDeviceAsync()
    {
        var devices = (await DeviceInformation.FindAllAsync(DeviceClass.VideoCapture)).Where(d => d.IsEnabled).ToList();
        return devices.FirstOrDefault(d => d.EnclosureLocation?.Panel == Panel.Front)
               ?? devices.FirstOrDefault(d => d.IsDefault)
               ?? devices.FirstOrDefault();
    }

    private async Task StartAsync(MediaCaptureSharingMode sharing)
    {
        var capture = new MediaCapture();
        _capture = capture;
        await capture.InitializeAsync(new MediaCaptureInitializationSettings
        {
            VideoDeviceId = _deviceId,
            SharingMode = sharing,
            MemoryPreference = MediaCaptureMemoryPreference.Cpu,
            StreamingCaptureMode = StreamingCaptureMode.Video,
        });
        capture.Failed += OnFailed;

        var source = capture.FrameSources.Values
                         .Where(s => s.Info.SourceKind == MediaFrameSourceKind.Color)
                         .OrderBy(s => s.Info.MediaStreamType == MediaStreamType.VideoRecord ? 0 : 1)
                         .FirstOrDefault()
                     ?? throw new CameraException(CameraProblem.NotFound);
        if (sharing == MediaCaptureSharingMode.ExclusiveControl && BestFormat(source.SupportedFormats) is { } format)
        {
            await source.SetFormatAsync(format);
        }
        var current = source.CurrentFormat?.VideoFormat;
        (Width, Height) = Nv12.Fit((int)(current?.Width ?? Nv12.MaxWidth), (int)(current?.Height ?? Nv12.MaxHeight));

        var reader = await capture.CreateFrameReaderAsync(source, MediaEncodingSubtypes.Nv12);
        _reader = reader;
        reader.AcquisitionMode = MediaFrameReaderAcquisitionMode.Realtime;
        reader.FrameArrived += OnFrameArrived;
        var status = await reader.StartAsync();
        if (status != MediaFrameReaderStartStatus.Success)
        {
            LocalLog.Write($"camera reader did not start: {status}");
            throw new CameraException(status switch
            {
                MediaFrameReaderStartStatus.DeviceNotAvailable => CameraProblem.NotFound,
                MediaFrameReaderStartStatus.ExclusiveControlNotAvailable => CameraProblem.InUse,
                _ => CameraProblem.Failed,
            });
        }
    }

    /// <summary>The format nearest 1280 by 720 at 30 pictures a second, the cheaper to decode when two are as near.</summary>
    private static MediaFrameFormat? BestFormat(IEnumerable<MediaFrameFormat> formats)
    {
        MediaFrameFormat? best = null;
        var bestScore = double.MaxValue;
        foreach (var format in formats)
        {
            if (format.VideoFormat is not { Width: > 0, Height: > 0 } video || format.FrameRate is not { Denominator: > 0 } rate)
            {
                continue;
            }
            if (CameraFormats.Score(format.Subtype, (int)video.Width, (int)video.Height, (double)rate.Numerator / rate.Denominator) is { } score && score < bestScore)
            {
                best = format;
                bestScore = score;
            }
        }
        return best;
    }

    private void OnFrameArrived(MediaFrameReader sender, MediaFrameArrivedEventArgs args)
    {
        // Exceptions must not reach Windows' capture thread: a picture that can't be read is skipped.
        try
        {
            lock (_gate)
            {
                if (_stopped)
                {
                    return;
                }
                using var reference = sender.TryAcquireLatestFrame();
                using var bitmap = reference?.VideoMediaFrame?.SoftwareBitmap;
                if (bitmap is null || bitmap.BitmapPixelFormat != BitmapPixelFormat.Nv12 || !IsDue())
                {
                    return;
                }
                Deliver(bitmap);
            }
        }
        catch (Exception ex) when (ex is COMException or InvalidOperationException or ObjectDisposedException or ArgumentException or InvalidCastException)
        {
        }
    }

    /// <summary>Keeps to 30 pictures a second when the camera is faster, evenly.</summary>
    private bool IsDue()
    {
        var now = Stopwatch.GetTimestamp();
        var interval = Stopwatch.Frequency / TargetRate;
        // Cameras are never quite on time; a quarter of a picture early is still this one.
        if (now < _nextFrameAt - interval / 4)
        {
            return false;
        }
        _nextFrameAt = Math.Max(_nextFrameAt + interval, now);
        return true;
    }

    private unsafe void Deliver(SoftwareBitmap bitmap)
    {
        using var buffer = bitmap.LockBuffer(BitmapBufferAccessMode.Read);
        using var reference = buffer.CreateReference();
        if (buffer.GetPlaneCount() < 2)
        {
            return;
        }
        var luma = buffer.GetPlaneDescription(0);
        var chroma = buffer.GetPlaneDescription(1);
        var bytes = Bytes(reference);
        if (bytes is null)
        {
            return;
        }
        // Whole pairs of pixels only.
        var frame = new Nv12Frame(bytes + luma.StartIndex, luma.Stride, bytes + chroma.StartIndex, chroma.Stride, luma.Width & ~1, luma.Height & ~1);
        var (width, height) = Nv12.Fit(frame.Width, frame.Height);
        if (width == frame.Width && height == frame.Height)
        {
            _onFrame(frame);
            return;
        }
        var size = Nv12.ByteCount(width, height);
        if (_scaled.Length < size)
        {
            _scaled = GC.AllocateUninitializedArray<byte>(size);
        }
        fixed (byte* scaled = _scaled)
        {
            _onFrame(Nv12.ScaleDown(frame, scaled, width, height));
        }
    }

    /// <summary>
    /// The memory behind a buffer reference: IMemoryBufferByteAccess.GetBuffer, the one method of
    /// that interface after IUnknown's three. Called directly, so 30 pictures a second leave no
    /// wrappers behind for the garbage collector.
    /// </summary>
    private static unsafe byte* Bytes(Windows.Foundation.IMemoryBufferReference reference)
    {
        if (((IWinRTObject)reference).NativeObject.TryAs(MemoryBufferByteAccess, out nint access) < 0 || access == 0)
        {
            return null;
        }
        try
        {
            byte* data;
            uint capacity;
            var getBuffer = (delegate* unmanaged[Stdcall]<nint, byte**, uint*, int>)(*(void***)access)[3];
            return getBuffer(access, &data, &capacity) < 0 ? null : data;
        }
        finally
        {
            Marshal.Release(access);
        }
    }

    // ---- going away on its own --------------------------------------------------------------------

    private void OnFailed(MediaCapture sender, MediaCaptureFailedEventArgs args)
    {
        LocalLog.Write($"camera failed: 0x{args.Code:X8} {args.Message}");
        ReportStopped();
    }

    /// <summary>Not every camera reports a failure when it is unplugged; the device list always says so.</summary>
    private void Watch()
    {
        var watcher = DeviceInformation.CreateWatcher(DeviceClass.VideoCapture);
        // Removed is only raised while Added and Updated have a handler as well.
        watcher.Added += (_, _) => { };
        watcher.Updated += (_, _) => { };
        watcher.Removed += (_, removed) =>
        {
            if (string.Equals(removed.Id, _deviceId, StringComparison.OrdinalIgnoreCase))
            {
                LocalLog.Write("camera was removed");
                ReportStopped();
            }
        };
        _watcher = watcher;
        watcher.Start();
    }

    private void ReportStopped()
    {
        lock (_gate)
        {
            // One that never came on is reported by OpenAsync.
            if (_stopped || !_running)
            {
                return;
            }
            // No more pictures from here on, and no second report.
            _stopped = true;
        }
        _onStopped(CameraProblem.Stopped);
    }

    // ---- stopping ---------------------------------------------------------------------------------

    /// <summary>
    /// Turns the camera off and lets go of it. When it has finished, no picture is being handled
    /// and none will be. Safe to call more than once.
    /// </summary>
    public Task StopAsync()
    {
        lock (_gate)
        {
            return _stopping ??= Task.Run(StopCoreAsync);
        }
    }

    private async Task StopCoreAsync()
    {
        try
        {
            if (_watcher is { } watcher)
            {
                _watcher = null;
                watcher.Stop();
            }
        }
        catch (Exception ex) when (ex is COMException or InvalidOperationException)
        {
            // It had already stopped.
        }
        await ReleaseAsync();
        // Taking the lock waits for a picture that is still being handled.
        lock (_gate)
        {
            _stopped = true;
        }
        Device.Release();
    }

    private async Task ReleaseAsync()
    {
        var reader = _reader;
        _reader = null;
        if (reader is not null)
        {
            reader.FrameArrived -= OnFrameArrived;
            try
            {
                await reader.StopAsync();
            }
            catch (Exception ex) when (ex is COMException or InvalidOperationException)
            {
                // The camera is gone already.
            }
            lock (_gate)
            {
                reader.Dispose();
            }
        }
        var capture = _capture;
        _capture = null;
        if (capture is not null)
        {
            capture.Failed -= OnFailed;
            capture.Dispose();
        }
    }

    // ---- problems ---------------------------------------------------------------------------------

    private static CameraProblem ProblemOf(Exception ex)
    {
        if (ex is CameraException camera)
        {
            return camera.Problem;
        }
        var known = CameraFormats.ProblemOf(ex.HResult);
        if (known != CameraProblem.Failed)
        {
            return known;
        }
        // Some drivers answer with a code of their own while Windows keeps apps from the camera.
        try
        {
            var access = DeviceAccessInformation.CreateFromDeviceClass(DeviceClass.VideoCapture).CurrentStatus;
            return access is DeviceAccessStatus.DeniedByUser or DeviceAccessStatus.DeniedBySystem ? CameraProblem.Denied : CameraProblem.Failed;
        }
        catch (Exception inner) when (inner is COMException or InvalidOperationException or UnauthorizedAccessException)
        {
            return CameraProblem.Failed;
        }
    }
}
