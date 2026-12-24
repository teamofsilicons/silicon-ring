namespace Ring.Media;

/// <summary>One NV12 picture in memory that belongs to someone else; valid only while they say so.</summary>
public readonly unsafe struct Nv12Frame(byte* y, int yStride, byte* uv, int uvStride, int width, int height)
{
    public readonly byte* Y = y;
    public readonly int YStride = yStride;
    public readonly byte* Uv = uv;
    public readonly int UvStride = uvStride;
    public readonly int Width = width;
    public readonly int Height = height;
}

/// <summary>The little image work the camera needs: a smaller picture to send, and BGRA to draw.</summary>
public static unsafe class Nv12
{
    /// <summary>What a call sends at most.</summary>
    public const int MaxWidth = 1280;
    public const int MaxHeight = 720;

    /// <summary>The largest even size with the shape of the picture that a call can send.</summary>
    public static (int Width, int Height) Fit(int width, int height)
    {
        if (width <= 0 || height <= 0)
        {
            return (0, 0);
        }
        var scale = Math.Min(1.0, Math.Min((double)MaxWidth / width, (double)MaxHeight / height));
        return (Even(width * scale), Even(height * scale));
    }

    private static int Even(double value) => Math.Max(2, (int)Math.Round(value / 2) * 2);

    /// <summary>The bytes one tightly packed picture takes.</summary>
    public static int ByteCount(int width, int height) => width * height + (width + 1) / 2 * 2 * ((height + 1) / 2);

    /// <summary>
    /// Scales <paramref name="source"/> down into <paramref name="destination"/>, tightly packed.
    /// Each pixel is the average of the area it covers, so fine detail does not shimmer.
    /// </summary>
    public static Nv12Frame ScaleDown(in Nv12Frame source, byte* destination, int width, int height)
    {
        var uv = destination + width * height;
        ScalePlane(source.Y, source.YStride, source.Width, source.Height, destination, width, width, height, 1);
        ScalePlane(source.Uv, source.UvStride, source.Width / 2, source.Height / 2, uv, width, width / 2, height / 2, 2);
        return new Nv12Frame(destination, width, uv, width, width, height);
    }

    private static void ScalePlane(byte* source, int sourceStride, int sourceWidth, int sourceHeight, byte* target, int targetStride, int width, int height, int channels)
    {
        // Where each column starts in the source, worked out once.
        Span<int> columns = stackalloc int[width + 1];
        for (var column = 0; column <= width; column++)
        {
            columns[column] = (int)((long)column * sourceWidth / width);
        }
        for (var row = 0; row < height; row++)
        {
            var top = (int)((long)row * sourceHeight / height);
            var bottom = Math.Max(top + 1, (int)((long)(row + 1) * sourceHeight / height));
            var output = target + (long)row * targetStride;
            for (var column = 0; column < width; column++)
            {
                var left = columns[column];
                var right = Math.Max(left + 1, columns[column + 1]);
                var count = (right - left) * (bottom - top);
                for (var channel = 0; channel < channels; channel++)
                {
                    var sum = count / 2;
                    for (var y = top; y < bottom; y++)
                    {
                        var input = source + (long)y * sourceStride + left * channels + channel;
                        for (var x = left; x < right; x++, input += channels)
                        {
                            sum += *input;
                        }
                    }
                    *output++ = (byte)(sum / count);
                }
            }
        }
    }

    /// <summary>
    /// Every <paramref name="step"/>th pixel as 8-bit B, G, R, A (video range BT.601, as WebRTC
    /// reads it), tightly packed: <c>Width / step</c> by <c>Height / step</c>.
    /// </summary>
    public static void ToBgra(in Nv12Frame source, int step, byte* destination)
    {
        var width = source.Width / step;
        var height = source.Height / step;
        var output = destination;
        for (var row = 0; row < height; row++)
        {
            var luma = source.Y + (long)row * step * source.YStride;
            var chroma = source.Uv + (long)(row * step / 2) * source.UvStride;
            for (var column = 0; column < width; column++)
            {
                var x = column * step;
                var c = 298 * (luma[x] - 16) + 128;
                var d = chroma[x & ~1] - 128;
                var e = chroma[x | 1] - 128;
                output[0] = Clamp((c + 516 * d) >> 8);
                output[1] = Clamp((c - 100 * d - 208 * e) >> 8);
                output[2] = Clamp((c + 409 * e) >> 8);
                output[3] = 255;
                output += 4;
            }
        }
    }

    private static byte Clamp(int value) => (byte)Math.Clamp(value, 0, 255);
}
