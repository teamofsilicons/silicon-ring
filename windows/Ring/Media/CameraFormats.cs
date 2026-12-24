namespace Ring.Media;

/// <summary>What the camera's formats and error codes mean for a call.</summary>
public static class CameraFormats
{
    private const double TargetPixels = 1280 * 720;
    private const double TargetShape = 1280.0 / 720;
    private const double TargetRate = 30;

    /// <summary>
    /// How far a format is from 1280 by 720 at 30 pictures a second; the smallest is the best,
    /// null can't be used. Speed comes first (many cameras send 720p uncompressed at 10 pictures
    /// a second only), then size, then shape, then how much work decoding is.
    /// </summary>
    public static double? Score(string subtype, int width, int height, double rate)
    {
        double decoding;
        switch (subtype.ToUpperInvariant())
        {
            case "NV12":
                decoding = 0;
                break;
            case "YUY2" or "UYVY" or "YV12" or "I420" or "IYUV":
                decoding = 0.02;
                break;
            case "MJPG":
                decoding = 0.05;
                break;
            case "RGB24" or "RGB32" or "ARGB32" or "BGRA8":
                decoding = 0.1;
                break;
            default:
                // H.264 and others from the camera itself: not every PC can decode them here.
                return null;
        }
        var slow = Math.Max(0, TargetRate - 1 - rate) / TargetRate * 4;
        var fast = Math.Max(0, rate - TargetRate - 1) / TargetRate * 0.1;
        var size = Math.Abs(Math.Log2(width * height / TargetPixels));
        var shape = Math.Abs(Math.Log2((double)width / height / TargetShape)) * 0.5;
        return slow + fast + size + shape + decoding;
    }

    /// <summary>What an error from Windows' camera stack means; <see cref="CameraProblem.Failed"/> when it says nothing more.</summary>
    public static CameraProblem ProblemOf(int hresult) => unchecked((uint)hresult) switch
    {
        // E_ACCESSDENIED
        0x80070005 => CameraProblem.Denied,

        // MF_E_NO_CAPTURE_DEVICES_AVAILABLE, MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED,
        // ERROR_FILE_NOT_FOUND, ERROR_NOT_FOUND
        0xC00DABE0 or 0xC00D3EA2 or 0x80070002 or 0x80070490 => CameraProblem.NotFound,

        // MF_E_HW_MFT_FAILED_START_STREAMING, MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED,
        // ERROR_SHARING_VIOLATION, ERROR_BUSY
        0xC00D3704 or 0xC00D3EA3 or 0x80070020 or 0x800700AA => CameraProblem.InUse,

        _ => CameraProblem.Failed,
    };
}
