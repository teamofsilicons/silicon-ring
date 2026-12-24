using Ring.Interop;
using Windows.System.Display;

namespace Ring.Services;

/// <summary>Keeps the display on while a call shows video.</summary>
public sealed class KeepAwake
{
    private DisplayRequest? _request;
    private bool _isOn;

    public void Set(bool on)
    {
        if (on == _isOn)
        {
            return;
        }
        _isOn = on;
        try
        {
            _request ??= new DisplayRequest();
            if (on)
            {
                _request.RequestActive();
            }
            else
            {
                _request.RequestRelease();
            }
        }
        catch (Exception ex)
        {
            // The same wish through Win32, for this (the UI) thread.
            LocalLog.Write($"display request refused: 0x{ex.HResult:X8}");
            Win32.SetThreadExecutionState(on ? Win32.ES_CONTINUOUS | Win32.ES_DISPLAY_REQUIRED : Win32.ES_CONTINUOUS);
        }
    }
}
