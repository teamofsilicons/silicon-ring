using System.Runtime.InteropServices;

namespace Ring.Media;

/// <summary>
/// P/Invoke surface of ring_ffi.dll (crates/ring-ffi). The C contract is windows/native/ring_ffi.h.
/// </summary>
internal static unsafe partial class RingFfi
{
    private const string Library = "ring_ffi";

    public const int Ok = 0;
    public const int ErrInvalidArgument = -1;
    public const int ErrMedia = -2;
    public const int ErrInternal = -3;

    [LibraryImport(Library, EntryPoint = "ring_ffi_version")]
    public static partial nint Version();

    [LibraryImport(Library, EntryPoint = "ring_ffi_last_error")]
    public static partial nint LastError();

    [LibraryImport(Library, EntryPoint = "ring_string_free")]
    public static partial void StringFree(nint value);

    /// <param name="callback">A <c>delegate* unmanaged[Cdecl]&lt;nint, byte*, void&gt;</c>.</param>
    [LibraryImport(Library, EntryPoint = "ring_media_connect", StringMarshalling = StringMarshalling.Utf8)]
    public static partial nint Connect(string url, string token, string? optionsJson, nint callback, nint context);

    [LibraryImport(Library, EntryPoint = "ring_media_standby", StringMarshalling = StringMarshalling.Utf8)]
    public static partial int Standby(string url, string token, string room, string identity);

    [LibraryImport(Library, EntryPoint = "ring_media_standby_drop", StringMarshalling = StringMarshalling.Utf8)]
    public static partial int StandbyDrop(string? room);

    [LibraryImport(Library, EntryPoint = "ring_media_set_muted")]
    public static partial int SetMuted(nint media, int muted);

    [LibraryImport(Library, EntryPoint = "ring_media_is_muted")]
    public static partial int IsMuted(nint media);

    [LibraryImport(Library, EntryPoint = "ring_media_set_input_device", StringMarshalling = StringMarshalling.Utf8)]
    public static partial int SetInputDevice(nint media, string? deviceId);

    [LibraryImport(Library, EntryPoint = "ring_media_set_output_device", StringMarshalling = StringMarshalling.Utf8)]
    public static partial int SetOutputDevice(nint media, string? deviceId);

    /// <param name="callback">A <c>delegate* unmanaged[Cdecl]&lt;nint, byte*, byte*, int, int, int, void&gt;</c>, or 0 for none.</param>
    [LibraryImport(Library, EntryPoint = "ring_media_set_frame_callback")]
    public static partial int SetFrameCallback(nint media, nint callback, nint context);

    /// <summary>Blocks for up to about 10 seconds.</summary>
    [LibraryImport(Library, EntryPoint = "ring_media_camera_start")]
    public static partial int CameraStart(nint media, int width, int height);

    [LibraryImport(Library, EntryPoint = "ring_media_camera_push_nv12")]
    public static partial int CameraPushNv12(nint media, byte* y, int yStride, byte* uv, int uvStride, int width, int height);

    /// <summary>Publishes the screen in place of the camera. Blocks for up to about 10 seconds.</summary>
    [LibraryImport(Library, EntryPoint = "ring_media_screen_start")]
    public static partial int ScreenStart(nint media, int width, int height);

    [LibraryImport(Library, EntryPoint = "ring_media_screen_push_bgra")]
    public static partial int ScreenPushBgra(nint media, byte* bgra, int stride, int width, int height);

    /// <summary>Turns off the camera or the shared screen, whichever is on.</summary>
    [LibraryImport(Library, EntryPoint = "ring_media_video_stop")]
    public static partial int VideoStop(nint media);

    [LibraryImport(Library, EntryPoint = "ring_media_disconnect")]
    public static partial void Disconnect(nint media);

    [LibraryImport(Library, EntryPoint = "ring_media_input_devices_json")]
    public static partial nint InputDevicesJson();

    [LibraryImport(Library, EntryPoint = "ring_media_output_devices_json")]
    public static partial nint OutputDevicesJson();

    /// <summary>Copies and frees a string the library returned.</summary>
    public static string? TakeString(nint value)
    {
        if (value == 0)
        {
            return null;
        }
        try
        {
            return Marshal.PtrToStringUTF8(value);
        }
        finally
        {
            StringFree(value);
        }
    }

    public static string LastErrorMessage() => TakeString(LastError()) ?? "unknown media error";
}
