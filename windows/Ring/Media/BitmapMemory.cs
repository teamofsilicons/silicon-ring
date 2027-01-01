using System.Runtime.InteropServices;
using Windows.Foundation;
using WinRT;

namespace Ring.Media;

internal static unsafe class BitmapMemory
{
    private static readonly Guid MemoryBufferByteAccess = new("5B0D3235-4DBA-4D44-865E-8F1D0E4FD04D");

    /// <summary>
    /// The memory behind a buffer reference: IMemoryBufferByteAccess.GetBuffer, the one method of
    /// that interface after IUnknown's three. Called directly, so 30 pictures a second leave no
    /// wrappers behind for the garbage collector.
    /// </summary>
    public static byte* Of(IMemoryBufferReference reference)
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
}
