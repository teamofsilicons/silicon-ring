namespace Ring.Media;

/// <summary>
/// The newest picture of one camera, between the thread that receives it and the UI thread that
/// draws it. One buffer is written over again and again; a picture nobody drew in time is lost.
/// </summary>
public sealed unsafe class VideoFeed
{
    public delegate void Reader(byte[] bgra, int width, int height);

    // About this wide on screen: your own camera shows in a small tile only.
    private const int PreviewWidth = 426;

    private readonly object _gate = new();
    private byte[] _pixels = [];
    private int _width;
    private int _height;

    /// <summary>Raised on the thread the picture came on: ask the UI thread to draw, and return.</summary>
    public event Action? Changed;

    /// <summary>Copies a BGRA picture.</summary>
    public void Publish(byte* bgra, int width, int height, int stride)
    {
        var row = width * 4;
        if (bgra is null || width <= 0 || height <= 0 || stride < row)
        {
            return;
        }
        lock (_gate)
        {
            Resize(width, height);
            fixed (byte* pixels = _pixels)
            {
                if (stride == row)
                {
                    Buffer.MemoryCopy(bgra, pixels, _pixels.Length, (long)row * height);
                }
                else
                {
                    for (var y = 0; y < height; y++)
                    {
                        Buffer.MemoryCopy(bgra + (long)y * stride, pixels + (long)y * row, row, row);
                    }
                }
            }
        }
        Changed?.Invoke();
    }

    /// <summary>Copies a camera's own picture, small enough for the self view.</summary>
    public void PublishPreview(in Nv12Frame frame)
    {
        var step = Math.Max(1, (frame.Width + PreviewWidth / 2) / PreviewWidth);
        if (frame.Width / step <= 0 || frame.Height / step <= 0)
        {
            return;
        }
        lock (_gate)
        {
            Resize(frame.Width / step, frame.Height / step);
            fixed (byte* pixels = _pixels)
            {
                Nv12.ToBgra(frame, step, pixels);
            }
        }
        Changed?.Invoke();
    }

    /// <summary>Forgets the picture, so that a camera turned on again does not start with an old one.</summary>
    public void Clear()
    {
        lock (_gate)
        {
            _width = 0;
            _height = 0;
        }
        Changed?.Invoke();
    }

    /// <summary>
    /// Hands the newest picture to <paramref name="reader"/>, which must not keep the array.
    /// False when there is none.
    /// </summary>
    public bool Read(Reader reader)
    {
        lock (_gate)
        {
            if (_width == 0)
            {
                return false;
            }
            reader(_pixels, _width, _height);
            return true;
        }
    }

    private void Resize(int width, int height)
    {
        var bytes = width * height * 4;
        if (_pixels.Length < bytes)
        {
            _pixels = GC.AllocateUninitializedArray<byte>(bytes);
        }
        _width = width;
        _height = height;
    }
}
