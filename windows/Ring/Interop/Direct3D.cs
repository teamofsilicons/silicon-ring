using System.Runtime.InteropServices;
using Windows.Graphics.DirectX.Direct3D11;
using WinRT;

namespace Ring.Interop;

/// <summary>A Direct3D 11 device as Windows.Graphics.Capture takes it.</summary>
internal static unsafe partial class Direct3D
{
    private const int DriverHardware = 1;
    private const int DriverWarp = 5;
    private const uint BgraSupport = 0x20;
    private const uint SdkVersion = 7;

    private static readonly Guid DxgiDevice = new("54EC77FA-1377-44E6-8C32-88FD5F44C84C");
    private static readonly Guid D3D11Multithread = new("9B7E4E00-342C-4106-A19F-4F2704F689F0");

    /// <summary>On the graphics card, or in software where there is none (a virtual machine).</summary>
    public static IDirect3DDevice CreateDevice()
    {
        nint device = 0, dxgi = 0, graphics = 0;
        try
        {
            if (D3D11CreateDevice(0, DriverHardware, 0, BgraSupport, 0, 0, SdkVersion, &device, null, null) < 0)
            {
                Marshal.ThrowExceptionForHR(D3D11CreateDevice(0, DriverWarp, 0, BgraSupport, 0, 0, SdkVersion, &device, null, null));
            }
            AllowThreads(device);
            Marshal.ThrowExceptionForHR(Marshal.QueryInterface(device, in DxgiDevice, out dxgi));
            Marshal.ThrowExceptionForHR(CreateDirect3D11DeviceFromDXGIDevice(dxgi, &graphics));
            return MarshalInterface<IDirect3DDevice>.FromAbi(graphics);
        }
        finally
        {
            Release(graphics);
            Release(dxgi);
            Release(device);
        }
    }

    /// <summary>
    /// Windows and Ring use the device from different threads: ID3D11Multithread's
    /// SetMultithreadProtected, the third of its methods after IUnknown's three.
    /// </summary>
    private static void AllowThreads(nint device)
    {
        Marshal.ThrowExceptionForHR(Marshal.QueryInterface(device, in D3D11Multithread, out var threads));
        try
        {
            ((delegate* unmanaged[Stdcall]<nint, int, int>)(*(void***)threads)[5])(threads, 1);
        }
        finally
        {
            Release(threads);
        }
    }

    private static void Release(nint pointer)
    {
        if (pointer != 0)
        {
            Marshal.Release(pointer);
        }
    }

    [LibraryImport("d3d11.dll")]
    private static partial int D3D11CreateDevice(nint adapter, int driver, nint software, uint flags, nint levels, uint levelCount, uint sdkVersion, nint* device, int* level, nint* context);

    [LibraryImport("d3d11.dll")]
    private static partial int CreateDirect3D11DeviceFromDXGIDevice(nint dxgiDevice, nint* graphicsDevice);
}
