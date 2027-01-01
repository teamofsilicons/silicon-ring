using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Windows.Foundation;

namespace Ring.Controls;

/// <summary>
/// The people on a video call: one fills the space, two to four share a grid, and more scroll,
/// two rows to a screen. A shared screen takes the space instead, with the others in a strip below
/// it. Sits in a ScrollViewer, which tells it the height of the space.
/// </summary>
public sealed partial class TilesPanel : Panel
{
    private const double Gap = 8;

    // A tile of the strip: a fifth of the space high within these, and at least this wide.
    private const double StripLeast = 96;
    private const double StripMost = 140;
    private const double StripWidth = 132;

    private double _viewHeight;
    private UIElement? _screen;

    /// <summary>The height of the space the tiles share before they scroll.</summary>
    public double ViewHeight
    {
        get => _viewHeight;
        set
        {
            if (Math.Abs(_viewHeight - value) > 0.5)
            {
                _viewHeight = value;
                InvalidateMeasure();
            }
        }
    }

    /// <summary>The tile with a shared screen, or null for a grid of equals.</summary>
    public UIElement? Screen
    {
        get => _screen;
        set
        {
            if (!ReferenceEquals(_screen, value))
            {
                _screen = value;
                InvalidateMeasure();
            }
        }
    }

    protected override Size MeasureOverride(Size availableSize)
    {
        var width = double.IsInfinity(availableSize.Width) ? 0 : availableSize.Width;
        return new Size(width, Lay(width, (tile, place) => tile.Measure(new Size(place.Width, place.Height))));
    }

    protected override Size ArrangeOverride(Size finalSize) =>
        new(finalSize.Width, Lay(finalSize.Width, (tile, place) => tile.Arrange(place)));

    /// <summary>Gives every tile its place, and returns the height they take.</summary>
    private double Lay(double width, Action<UIElement, Rect> put) =>
        Screen is { } screen && Children.Contains(screen) ? LayStrip(screen, width, put) : LayGrid(width, put);

    private double LayGrid(double width, Action<UIElement, Rect> put)
    {
        // Side by side where the space is wide, one above the other where it is tall.
        var wide = width >= _viewHeight;
        var columns = Children.Count switch
        {
            <= 1 => 1,
            2 => wide ? 2 : 1,
            <= 4 => 2,
            _ => wide ? 3 : 2,
        };
        var rows = Rows(Children.Count, columns);
        var inView = Children.Count > 4 ? 2 : rows;
        var height = Math.Max(0, (_viewHeight - Gap * (inView - 1)) / inView);
        var column = Side(width, columns);
        for (var index = 0; index < Children.Count; index++)
        {
            // The third of three has the second row to itself.
            var fills = Children.Count == 3 && index == 2;
            put(Children[index], new Rect(index % columns * (column + Gap), index / columns * (height + Gap), fills ? width : column, height));
        }
        return rows * (height + Gap) - Gap;
    }

    private double LayStrip(UIElement screen, double width, Action<UIElement, Rect> put)
    {
        var others = Children.Where(tile => !ReferenceEquals(tile, screen)).ToList();
        if (others.Count == 0)
        {
            put(screen, new Rect(0, 0, width, _viewHeight));
            return _viewHeight;
        }
        // One row of the strip is in view; more people are further down.
        var height = Math.Clamp(_viewHeight / 5, StripLeast, StripMost);
        var top = Math.Max(StripLeast, _viewHeight - Gap - height);
        put(screen, new Rect(0, 0, width, top));
        var columns = Math.Clamp((int)((width + Gap) / (StripWidth + Gap)), 1, others.Count);
        var column = Math.Min(Side(width, columns), height * 16 / 9);
        for (var index = 0; index < others.Count; index++)
        {
            // Each row sits in the middle, the last with fewer tiles too.
            var inRow = Math.Min(columns, others.Count - index / columns * columns);
            var left = (width - inRow * (column + Gap) + Gap) / 2;
            put(others[index], new Rect(left + index % columns * (column + Gap), top + Gap + index / columns * (height + Gap), column, height));
        }
        return top + Rows(others.Count, columns) * (height + Gap);
    }

    private static int Rows(int tiles, int columns) => Math.Max(1, (tiles + columns - 1) / columns);

    private static double Side(double width, int columns) => Math.Max(0, (width - Gap * (columns - 1)) / columns);
}
