using Microsoft.UI.Xaml.Controls;
using Ring.ViewModels;

namespace Ring.Controls;

/// <summary>One person on a video call: their camera, or their avatar while it is off.</summary>
public sealed partial class VideoTile : UserControl
{
    private CallPeer? _peer;

    public VideoTile()
    {
        InitializeComponent();
    }

    public CallPeer? Peer
    {
        get => _peer;
        set
        {
            _peer = value;
            Bindings.Update();
        }
    }
}
