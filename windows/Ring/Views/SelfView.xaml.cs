using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;

namespace Ring.Views;

/// <summary>Your own camera, small and mirrored.</summary>
public sealed partial class SelfView : UserControl
{
    public static readonly DependencyProperty FeedProperty =
        DependencyProperty.Register(nameof(Feed), typeof(object), typeof(SelfView),
            new PropertyMetadata(null, (d, e) => ((SelfView)d).Surface.Feed = e.NewValue));

    public SelfView()
    {
        InitializeComponent();
    }

    /// <summary>The <see cref="Ring.Media.VideoFeed"/> of this PC's camera (typed as object for XAML).</summary>
    public object? Feed
    {
        get => GetValue(FeedProperty);
        set => SetValue(FeedProperty, value);
    }
}
