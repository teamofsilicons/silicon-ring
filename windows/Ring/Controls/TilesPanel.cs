using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Windows.Foundation;

namespace Ring.Controls;

/// <summary>
/// The people on a video call: one fills the space, two to four share a grid, and more scroll,
/// two rows to a screen. Sits in a ScrollViewer, which tells it the height of the space.
/// </summary>
public sealed partial class TilesPanel : Panel
{
    private const double Gap = 8;

    private double _viewHeight;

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

    protected override Size MeasureOverride(Size availableSize)
    {
        var width = double.IsInfinity(availableSize.Width) ? 0 : availableSize.Width;
        var (columns, rowHeight) = Shape(width);
        for (var index = 0; index < Children.Count; index++)
        {
            var place = Place(index, columns, width, rowHeight);
            Children[index].Measure(new Size(place.Width, place.Height));
        }
        return new Size(width, TotalHeight(columns, rowHeight));
    }

    protected override Size ArrangeOverride(Size finalSize)
    {
        var (columns, rowHeight) = Shape(finalSize.Width);
        for (var index = 0; index < Children.Count; index++)
        {
            Children[index].Arrange(Place(index, columns, finalSize.Width, rowHeight));
        }
        return new Size(finalSize.Width, TotalHeight(columns, rowHeight));
    }

    private (int Columns, double RowHeight) Shape(double width)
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
        var rows = Children.Count > 4 ? 2 : Rows(columns);
        return (columns, Math.Max(0, (_viewHeight - Gap * (rows - 1)) / rows));
    }

    private int Rows(int columns) => Math.Max(1, (Children.Count + columns - 1) / columns);

    private double TotalHeight(int columns, double rowHeight) => Rows(columns) * (rowHeight + Gap) - Gap;

    private Rect Place(int index, int columns, double width, double rowHeight)
    {
        var column = Math.Max(0, (width - Gap * (columns - 1)) / columns);
        // The third of three has the second row to itself.
        var fills = Children.Count == 3 && index == 2;
        return new Rect(index % columns * (column + Gap), index / columns * (rowHeight + Gap), fills ? width : column, rowHeight);
    }
}
