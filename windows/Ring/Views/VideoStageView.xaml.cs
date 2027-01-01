using System.Collections.ObjectModel;
using System.Collections.Specialized;
using System.ComponentModel;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Ring.Controls;
using Ring.ViewModels;

namespace Ring.Views;

/// <summary>
/// A call with a camera on or a screen shared: everyone else in tiles, and your own camera in a
/// corner. While somebody shares a screen it takes most of the room, with the others in a strip
/// below.
/// </summary>
public sealed partial class VideoStageView : UserControl
{
    private ObservableCollection<CallPeer>? _peers;

    public VideoStageView()
    {
        InitializeComponent();
    }

    public ActiveCall? Call { get; private set; }

    public void Show(ActiveCall? call)
    {
        if (ReferenceEquals(Call, call))
        {
            return;
        }
        if (_peers is not null)
        {
            _peers.CollectionChanged -= OnPeersChanged;
        }
        if (Call is not null)
        {
            Call.PropertyChanged -= OnCallPropertyChanged;
        }
        Call = call;
        if (call is not null)
        {
            call.PropertyChanged += OnCallPropertyChanged;
        }
        _peers = call?.Peers;
        if (_peers is not null)
        {
            _peers.CollectionChanged += OnPeersChanged;
        }
        Bindings.Update();
        UpdateTiles();
    }

    private void OnPeersChanged(object? sender, NotifyCollectionChangedEventArgs e) => UpdateTiles();

    /// <summary>A camera or a screen went on or off.</summary>
    private void OnCallPropertyChanged(object? sender, PropertyChangedEventArgs e)
    {
        if (e.PropertyName == nameof(ActiveCall.HasVideo))
        {
            UpdateTiles();
        }
    }

    /// <summary>One tile a person, in the call's order; the tiles of those who stay are kept.</summary>
    private void UpdateTiles()
    {
        var peers = _peers?.ToList() ?? [];
        for (var i = Tiles.Children.Count - 1; i >= 0; i--)
        {
            if (Tiles.Children[i] is VideoTile { Peer: { } peer } && !peers.Contains(peer))
            {
                Tiles.Children.RemoveAt(i);
            }
        }
        for (var i = 0; i < peers.Count; i++)
        {
            if (i >= Tiles.Children.Count || (Tiles.Children[i] as VideoTile)?.Peer != peers[i])
            {
                Tiles.Children.Insert(i, new VideoTile { Peer = peers[i] });
            }
        }
        Tiles.Screen = Tiles.Children.FirstOrDefault(t => t is VideoTile { Peer: { IsScreen: true, Feed: not null } });
    }

    private void OnScrollerSizeChanged(object sender, SizeChangedEventArgs e)
    {
        Tiles.ViewHeight = e.NewSize.Height;
        // Your own camera takes about a fifth of the width, so that it never hides a whole tile.
        Own.Width = Math.Clamp(e.NewSize.Width / 5, 112, 192);
        Own.Height = Own.Width * 9 / 16;
    }
}
