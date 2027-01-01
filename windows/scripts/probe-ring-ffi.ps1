<#
.SYNOPSIS
    Loads ring_ffi.dll and exercises its C ABI (windows/native/ring_ffi.h) without a call.

.DESCRIPTION
    Checks the exported version, that invalid arguments are refused without crashing, that the
    camera functions answer as the header says on a call that is not connected and shut down in
    the order the app uses, and (with -Devices) that audio devices can be listed through LiveKit's
    platform audio.
    Run it with the PowerShell that matches the DLL's architecture.

.EXAMPLE
    pwsh windows/scripts/probe-ring-ffi.ps1 -Dll target\x86_64-pc-windows-msvc\release\ring_ffi.dll -ExpectVersion 1.0.0
#>
param(
    [Parameter(Mandatory = $true)][string]$Dll,
    [string]$ExpectVersion,
    [switch]$Devices
)

$ErrorActionPreference = 'Stop'
$path = (Resolve-Path $Dll).Path
$escaped = $path.Replace('\', '\\')

Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

public static class RingFfiProbe
{
    [DllImport("$escaped", EntryPoint = "ring_ffi_version")] public static extern IntPtr Version();
    [DllImport("$escaped", EntryPoint = "ring_ffi_last_error")] public static extern IntPtr LastError();
    [DllImport("$escaped", EntryPoint = "ring_string_free")] public static extern void StringFree(IntPtr s);
    [DllImport("$escaped", EntryPoint = "ring_media_input_devices_json")] public static extern IntPtr InputDevices();
    [DllImport("$escaped", EntryPoint = "ring_media_output_devices_json")] public static extern IntPtr OutputDevices();
    [DllImport("$escaped", EntryPoint = "ring_media_connect")] public static extern IntPtr Connect(IntPtr url, IntPtr token, IntPtr options, IntPtr callback, IntPtr ctx);
    [DllImport("$escaped", EntryPoint = "ring_media_set_muted")] public static extern int SetMuted(IntPtr media, int muted);
    [DllImport("$escaped", EntryPoint = "ring_media_is_muted")] public static extern int IsMuted(IntPtr media);
    [DllImport("$escaped", EntryPoint = "ring_media_set_frame_callback")] public static extern int SetFrameCallback(IntPtr media, IntPtr callback, IntPtr ctx);
    [DllImport("$escaped", EntryPoint = "ring_media_camera_start")] public static extern int CameraStart(IntPtr media, int width, int height);
    [DllImport("$escaped", EntryPoint = "ring_media_camera_push_nv12")] public static extern int CameraPushNv12(IntPtr media, IntPtr y, int yStride, IntPtr uv, int uvStride, int width, int height);
    [DllImport("$escaped", EntryPoint = "ring_media_screen_start")] public static extern int ScreenStart(IntPtr media, int width, int height);
    [DllImport("$escaped", EntryPoint = "ring_media_screen_push_bgra")] public static extern int ScreenPushBgra(IntPtr media, IntPtr bgra, int stride, int width, int height);
    [DllImport("$escaped", EntryPoint = "ring_media_video_stop")] public static extern int VideoStop(IntPtr media);
    [DllImport("$escaped", EntryPoint = "ring_media_disconnect")] public static extern void Disconnect(IntPtr media);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate void EventCallback(IntPtr ctx, IntPtr json);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate void FrameCallback(IntPtr ctx, IntPtr identity, IntPtr bgra, int width, int height, int stride);

    // Kept for as long as the library may call them.
    private static readonly EventCallback OnEvent = (ctx, json) => { };
    private static readonly FrameCallback OnFrame = (ctx, identity, bgra, width, height, stride) => { };

    // A call to a server that is not there, so no video can come on: every video function in
    // the order the app calls them. Returns what did not answer as ring_ffi.h says.
    public static string Video()
    {
        const int width = 64, height = 48;
        IntPtr url = Marshal.StringToCoTaskMemUTF8("ws://127.0.0.1:9");
        IntPtr token = Marshal.StringToCoTaskMemUTF8("none");
        IntPtr picture = Marshal.AllocHGlobal(width * height * 3 / 2);
        IntPtr media = Connect(url, token, IntPtr.Zero, Marshal.GetFunctionPointerForDelegate(OnEvent), IntPtr.Zero);
        if (media == IntPtr.Zero) return "ring_media_connect: " + Take(LastError());
        string wrong = "";
        wrong += Expect("set_frame_callback", 0, SetFrameCallback(media, Marshal.GetFunctionPointerForDelegate(OnFrame), IntPtr.Zero));
        wrong += Expect("camera_start before the call is connected", -2, CameraStart(media, width, height));
        wrong += Expect("camera_start with a negative size", -1, CameraStart(media, -1, height));
        wrong += Expect("camera_push_nv12 while the camera is off", 0, CameraPushNv12(media, picture, width, IntPtr.Add(picture, width * height), width, width, height));
        wrong += Expect("camera_push_nv12 without a picture", -1, CameraPushNv12(media, IntPtr.Zero, width, IntPtr.Zero, width, width, height));
        wrong += Expect("screen_start before the call is connected", -2, ScreenStart(media, width, height));
        wrong += Expect("screen_start with a negative size", -1, ScreenStart(media, width, -1));
        wrong += Expect("screen_push_bgra while nothing is shared", 0, ScreenPushBgra(media, picture, width, width / 4, height));
        wrong += Expect("screen_push_bgra without a picture", -1, ScreenPushBgra(media, IntPtr.Zero, width, width / 4, height));
        wrong += Expect("video_stop", 0, VideoStop(media));
        wrong += Expect("set_frame_callback(NULL)", 0, SetFrameCallback(media, IntPtr.Zero, IntPtr.Zero));
        Disconnect(media);
        Marshal.FreeHGlobal(picture);
        Marshal.FreeCoTaskMem(token);
        Marshal.FreeCoTaskMem(url);
        return wrong;
    }

    private static string Expect(string what, int wanted, int got)
    {
        return got == wanted ? "" : what + " returned " + got + " instead of " + wanted + "; ";
    }

    public static string Take(IntPtr p)
    {
        if (p == IntPtr.Zero) return null;
        try { return Marshal.PtrToStringUTF8(p); } finally { StringFree(p); }
    }
}
"@

$version = [System.Runtime.InteropServices.Marshal]::PtrToStringUTF8([RingFfiProbe]::Version())
Write-Host "ring_ffi_version: $version"
if ($ExpectVersion -and $version -ne $ExpectVersion) { throw "expected version $ExpectVersion, got '$version'" }

$handle = [RingFfiProbe]::Connect([IntPtr]::Zero, [IntPtr]::Zero, [IntPtr]::Zero, [IntPtr]::Zero, [IntPtr]::Zero)
if ($handle -ne [IntPtr]::Zero) { throw 'ring_media_connect accepted null arguments' }
Write-Host "ring_media_connect(NULL) refused: $([RingFfiProbe]::Take([RingFfiProbe]::LastError()))"

if ([RingFfiProbe]::SetMuted([IntPtr]::Zero, 1) -ne -1) { throw 'ring_media_set_muted(NULL) did not return RING_ERR_INVALID_ARGUMENT' }
if ([RingFfiProbe]::IsMuted([IntPtr]::Zero) -ne -1) { throw 'ring_media_is_muted(NULL) did not return RING_ERR_INVALID_ARGUMENT' }
if ([RingFfiProbe]::SetFrameCallback([IntPtr]::Zero, [IntPtr]::Zero, [IntPtr]::Zero) -ne -1) { throw 'ring_media_set_frame_callback(NULL) did not return RING_ERR_INVALID_ARGUMENT' }
if ([RingFfiProbe]::CameraStart([IntPtr]::Zero, 1280, 720) -ne -1) { throw 'ring_media_camera_start(NULL) did not return RING_ERR_INVALID_ARGUMENT' }
if ([RingFfiProbe]::CameraPushNv12([IntPtr]::Zero, [IntPtr]::Zero, 1280, [IntPtr]::Zero, 1280, 1280, 720) -ne -1) { throw 'ring_media_camera_push_nv12(NULL) did not return RING_ERR_INVALID_ARGUMENT' }
if ([RingFfiProbe]::ScreenStart([IntPtr]::Zero, 1920, 1080) -ne -1) { throw 'ring_media_screen_start(NULL) did not return RING_ERR_INVALID_ARGUMENT' }
if ([RingFfiProbe]::ScreenPushBgra([IntPtr]::Zero, [IntPtr]::Zero, 7680, 1920, 1080) -ne -1) { throw 'ring_media_screen_push_bgra(NULL) did not return RING_ERR_INVALID_ARGUMENT' }
if ([RingFfiProbe]::VideoStop([IntPtr]::Zero) -ne -1) { throw 'ring_media_video_stop(NULL) did not return RING_ERR_INVALID_ARGUMENT' }
[RingFfiProbe]::Disconnect([IntPtr]::Zero)

$wrong = [RingFfiProbe]::Video()
if ($wrong) { throw "video: $wrong" }
Write-Host 'video functions answer as ring_ffi.h says, and shut down in order'

if ($Devices) {
    Write-Host "input devices:  $([RingFfiProbe]::Take([RingFfiProbe]::InputDevices()))"
    Write-Host "output devices: $([RingFfiProbe]::Take([RingFfiProbe]::OutputDevices()))"
}

Write-Host 'ring_ffi C ABI probe passed'
