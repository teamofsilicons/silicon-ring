using System.Runtime.InteropServices.WindowsRuntime;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Media.Imaging;
using Ring.Media;
using Windows.Foundation;
using Windows.Storage.Streams;

namespace Ring.Controls;

/// <summary>
/// Draws the newest picture of a <see cref="VideoFeed"/> while it is on screen. Pictures are copied
/// into one bitmap on the UI thread; when that is busy, those in between are skipped rather than
/// queued. The picture fills the surface; only a shared screen, and an upright picture in a wide
/// surface, show whole.
/// </summary>
public sealed partial class VideoSurface : Grid
{
    public static readonly DependencyProperty FeedProperty =
        DependencyProperty.Register(nameof(Feed), typeof(object), typeof(VideoSurface), new PropertyMetadata(null, OnFeedChanged));

    public static readonly DependencyProperty IsMirroredProperty =
        DependencyProperty.Register(nameof(IsMirrored), typeof(bool), typeof(VideoSurface), new PropertyMetadata(false, OnMirroredChanged));

    public static readonly DependencyProperty IsScreenProperty =
        DependencyProperty.Register(nameof(IsScreen), typeof(bool), typeof(VideoSurface), new PropertyMetadata(false, OnScreenChanged));

    private readonly DispatcherQueue _queue = DispatcherQueue.GetForCurrentThread();
    private readonly DispatcherQueueHandler _draw;
    private readonly VideoFeed.Reader _copy;
    private readonly Image _image = new()
    {
        HorizontalAlignment = HorizontalAlignment.Center,
        VerticalAlignment = VerticalAlignment.Center,
        RenderTransformOrigin = new Point(0.5, 0.5),
    };
    private readonly RectangleGeometry _bounds = new();
    private VideoFeed? _attached;
    private WriteableBitmap? _bitmap;
    private IBuffer? _pixels;
    private int _queued;

    public VideoSurface()
    {
        _draw = Draw;
        _copy = Copy;
        Clip = _bounds;
        Children.Add(_image);
        Loaded += (_, _) => Attach();
        Unloaded += (_, _) => Attach();
        SizeChanged += (_, e) =>
        {
            _bounds.Rect = new Rect(0, 0, e.NewSize.Width, e.NewSize.Height);
            Fit();
        };
    }

    /// <summary>The <see cref="VideoFeed"/> to show (typed as object for XAML).</summary>
    public object? Feed
    {
        get => GetValue(FeedProperty);
        set => SetValue(FeedProperty, value);
    }

    /// <summary>As in a mirror, for your own camera.</summary>
    public bool IsMirrored
    {
        get => (bool)GetValue(IsMirroredProperty);
        set => SetValue(IsMirroredProperty, value);
    }

    /// <summary>A screen is there to be read: nothing of it is cut off.</summary>
    public bool IsScreen
    {
        get => (bool)GetValue(IsScreenProperty);
        set => SetValue(IsScreenProperty, value);
    }

    private static void OnScreenChanged(DependencyObject d, DependencyPropertyChangedEventArgs e) => ((VideoSurface)d).Fit();

    private static void OnFeedChanged(DependencyObject d, DependencyPropertyChangedEventArgs e) => ((VideoSurface)d).Attach();

    private static void OnMirroredChanged(DependencyObject d, DependencyPropertyChangedEventArgs e) =>
        ((VideoSurface)d)._image.RenderTransform = e.NewValue is true ? new ScaleTransform { ScaleX = -1 } : null;

    /// <summary>Follows the feed only while on screen, so that a tile that has gone draws nothing.</summary>
    private void Attach()
    {
        var feed = IsLoaded ? Feed as VideoFeed : null;
        if (ReferenceEquals(feed, _attached))
        {
            return;
        }
        if (_attached is not null)
        {
            _attached.Changed -= OnFeedPicture;
        }
        _attached = feed;
        if (feed is not null)
        {
            feed.Changed += OnFeedPicture;
        }
        Draw();
    }

    /// <summary>On the thread the picture came on.</summary>
    private void OnFeedPicture()
    {
        if (Interlocked.Exchange(ref _queued, 1) == 0 && !_queue.TryEnqueue(_draw))
        {
            Interlocked.Exchange(ref _queued, 0);
        }
    }

    private void Draw()
    {
        // Before reading: a picture that comes from here on asks again.
        Interlocked.Exchange(ref _queued, 0);
        if (_attached?.Read(_copy) != true)
        {
            _image.Source = null;
            _bitmap = null;
            _pixels = null;
        }
    }

    private void Copy(byte[] bgra, int width, int height)
    {
        if (_bitmap is null || _pixels is null || _bitmap.PixelWidth != width || _bitmap.PixelHeight != height)
        {
            _bitmap = new WriteableBitmap(width, height);
            _pixels = _bitmap.PixelBuffer;
            _image.Source = _bitmap;
            Fit();
        }
        bgra.CopyTo(0, _pixels, 0, width * height * 4);
        _bitmap.Invalidate();
    }

    private void Fit()
    {
        var upright = _bitmap is { } bitmap && bitmap.PixelHeight > bitmap.PixelWidth;
        _image.Stretch = IsScreen || (upright && ActualWidth >= ActualHeight) ? Stretch.Uniform : Stretch.UniformToFill;
    }
}
