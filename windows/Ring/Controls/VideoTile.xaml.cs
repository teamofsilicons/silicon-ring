using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Ring.ViewModels;

namespace Ring.Controls;

/// <summary>One person on a video call: their camera or screen, or their avatar without one.</summary>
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

    /// <summary>In the strip below a shared screen there is room for a small avatar only.</summary>
    private void OnSizeChanged(object sender, SizeChangedEventArgs e)
    {
        var isSmall = e.NewSize.Height < 180;
        Face.Size = isSmall ? 36 : 88;
        FacePanel.Spacing = isSmall ? 4 : 12;
        FacePanel.Margin = new Thickness(0, 0, 0, isSmall ? 20 : 0);
    }
}
