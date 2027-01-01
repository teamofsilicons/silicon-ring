using System.Runtime.InteropServices;
using Ring.Interop;
using Ring.Services;
using Windows.Graphics;
using Windows.Graphics.Capture;
using Windows.Graphics.DirectX;
using Windows.Graphics.DirectX.Direct3D11;
using Windows.Graphics.Imaging;

namespace Ring.Media;

/// <summary>
/// A screen or a window of this PC through Windows.Graphics.Capture, as BGRA pictures of its own
/// size, at most 15 a second and none while nothing on it moves. Windows asks the person what to
/// share (<see cref="PickAsync"/>) and draws a border around it while it is shared.
/// </summary>
public sealed class ScreenCapture : IVideoSource
{
    /// <summary>The picture is only valid during the call.</summary>
    public delegate void FrameHandler(nint bgra, int stride, int width, int height);

    // One being sent, one waiting for its turn, and one for Windows to draw the next into.
    private const int Buffers = 3;
    private const int MaxFailures = 5;
    private static readonly TimeSpan Pace = TimeSpan.FromSeconds(1.0 / 15);

    private readonly object _gate = new();
    private readonly CancellationTokenSource _stop = new();
    private readonly GraphicsCaptureItem _item;
    private readonly Action _onEnded;
    private IDirect3DDevice? _device;
    private Direct3D11CaptureFramePool? _pool;
    private GraphicsCaptureSession? _session;
    private SizeInt32 _size;
    private Direct3D11CaptureFrame? _newest;
    private bool _over;
    private Task _sending = Task.CompletedTask;
    private Task? _stopping;

    private ScreenCapture(GraphicsCaptureItem item, Action onEnded)
    {
        _item = item;
        _onEnded = onEnded;
        _size = item.Size;
    }

    public static bool IsSupported
    {
        get
        {
            try
            {
                return GraphicsCaptureSession.IsSupported();
            }
            catch (Exception ex) when (IsFromWindows(ex))
            {
                return false;
            }
        }
    }

    public int Width => _size.Width;

    public int Height => _size.Height;

    /// <summary>Windows' own question what to share; null when the person chose nothing. Call it on the UI thread.</summary>
    public static async Task<GraphicsCaptureItem?> PickAsync(nint window)
    {
        var picker = new GraphicsCapturePicker();
        WinRT.Interop.InitializeWithWindow.Initialize(picker, window);
        return await picker.PickSingleItemAsync();
    }

    /// <summary>
    /// Starts to capture, and keeps the newest picture until <see cref="Send"/>.
    /// <paramref name="onEnded"/> is raised once, on another thread, when there is nothing left to
    /// capture: the window was closed, or the display unplugged. Stop the capture then.
    /// </summary>
    public static ScreenCapture Open(GraphicsCaptureItem item, Action onEnded)
    {
        var screen = new ScreenCapture(item, onEnded);
        try
        {
            screen.Start();
            return screen;
        }
        catch
        {
            _ = screen.StopAsync();
            throw;
        }
    }

    /// <summary>Whether this is Windows saying no, rather than a mistake in Ring.</summary>
    public static bool IsFromWindows(Exception ex) =>
        ex is COMException or InvalidOperationException or ObjectDisposedException or ArgumentException or InvalidCastException
            or UnauthorizedAccessException or NotImplementedException or DllNotFoundException or EntryPointNotFoundException;

    private void Start()
    {
        _device = Direct3D.CreateDevice();
        _pool = Direct3D11CaptureFramePool.CreateFreeThreaded(_device, DirectXPixelFormat.B8G8R8A8UIntNormalized, Buffers, _size);
        _pool.FrameArrived += OnFrameArrived;
        _session = _pool.CreateCaptureSession(_item);
        _item.Closed += OnClosed;
        _session.StartCapture();
    }

    /// <summary>
    /// Hands over the newest picture and then each new one, one at a time, on another thread. Call
    /// it once.
    /// </summary>
    public void Send(FrameHandler onFrame)
    {
        lock (_gate)
        {
            if (!_over)
            {
                _sending = Task.Run(() => SendAsync(onFrame));
            }
        }
    }

    /// <summary>
    /// Only the newest picture is kept. An older one would keep its place in the pool, and with the
    /// pool full the last thing that moved would never be sent.
    /// </summary>
    private void OnFrameArrived(Direct3D11CaptureFramePool pool, object args)
    {
        // Exceptions must not reach Windows' capture thread.
        try
        {
            lock (_gate)
            {
                while (!_over && pool.TryGetNextFrame() is { } frame)
                {
                    _newest?.Dispose();
                    _newest = frame;
                }
            }
        }
        catch (Exception ex) when (IsFromWindows(ex))
        {
        }
    }

    private Direct3D11CaptureFrame? TakeNewest()
    {
        lock (_gate)
        {
            var frame = _newest;
            _newest = null;
            return frame;
        }
    }

    private async Task SendAsync(FrameHandler onFrame)
    {
        using var clock = new PeriodicTimer(Pace);
        var failures = 0;
        try
        {
            do
            {
                try
                {
                    if (TakeNewest() is not { } frame)
                    {
                        continue;
                    }
                    SizeInt32 size;
                    using (frame)
                    {
                        size = frame.ContentSize;
                        using var bitmap = await SoftwareBitmap.CreateCopyFromSurfaceAsync(frame.Surface, BitmapAlphaMode.Premultiplied);
                        Deliver(bitmap, size, onFrame);
                    }
                    Follow(size);
                    failures = 0;
                }
                catch (Exception ex) when (IsFromWindows(ex))
                {
                    // One picture can be lost; a graphics card that went away loses them all.
                    LocalLog.Write($"a picture of the screen was lost: 0x{ex.HResult:X8} {ex.Message}");
                    if (++failures == MaxFailures)
                    {
                        ReportEnded();
                    }
                }
            }
            while (await clock.WaitForNextTickAsync(_stop.Token));
        }
        catch (OperationCanceledException)
        {
            // Stopped.
        }
    }

    private static unsafe void Deliver(SoftwareBitmap bitmap, SizeInt32 size, FrameHandler onFrame)
    {
        using var buffer = bitmap.LockBuffer(BitmapBufferAccessMode.Read);
        using var reference = buffer.CreateReference();
        var plane = buffer.GetPlaneDescription(0);
        var bytes = BitmapMemory.Of(reference);
        // A window that just grew does not fit yet, and one that shrank leaves the rest empty.
        var width = Math.Min(size.Width, plane.Width);
        var height = Math.Min(size.Height, plane.Height);
        if (bytes is not null && width > 0 && height > 0)
        {
            onFrame((nint)(bytes + plane.StartIndex), plane.Stride, width, height);
        }
    }

    /// <summary>A window changes its size while it is shared; its pictures follow.</summary>
    private void Follow(SizeInt32 size)
    {
        if ((size.Width == _size.Width && size.Height == _size.Height) || size.Width <= 0 || size.Height <= 0)
        {
            return;
        }
        _size = size;
        TakeNewest()?.Dispose();
        _pool?.Recreate(_device, DirectXPixelFormat.B8G8R8A8UIntNormalized, Buffers, size);
    }

    private void OnClosed(GraphicsCaptureItem sender, object args) => ReportEnded();

    private void ReportEnded()
    {
        lock (_gate)
        {
            if (_over)
            {
                return;
            }
            // No more pictures from here on, and no second report.
            _over = true;
        }
        _onEnded();
    }

    public Task StopAsync()
    {
        lock (_gate)
        {
            _over = true;
            return _stopping ??= Task.Run(StopCoreAsync);
        }
    }

    private async Task StopCoreAsync()
    {
        _stop.Cancel();
        await _sending;
        try
        {
            _item.Closed -= OnClosed;
            _session?.Dispose();
            _pool?.Dispose();
            TakeNewest()?.Dispose();
            _device?.Dispose();
        }
        catch (Exception ex) when (IsFromWindows(ex))
        {
            LocalLog.Write($"the screen was not let go of cleanly: 0x{ex.HResult:X8} {ex.Message}");
        }
    }
}
