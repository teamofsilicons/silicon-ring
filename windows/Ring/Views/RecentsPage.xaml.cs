using System.Collections.ObjectModel;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Navigation;
using Ring.Api;
using Ring.Services;
using Ring.ViewModels;

namespace Ring.Views;

public sealed partial class RecentsPage : Page
{
    private readonly ObservableCollection<RecentCallItem> _items = [];
    private string? _cursor;
    private bool _loading;
    private bool _stale;

    public RecentsPage()
    {
        InitializeComponent();
        CallsList.ItemsSource = _items;
    }

    private static AppServices Services => App.Services;

    protected override void OnNavigatedTo(NavigationEventArgs e)
    {
        base.OnNavigatedTo(e);
        Services.Calls.HistoryChanged += OnHistoryChanged;
        Services.Calls.CallChanged += OnCallChanged;
        Services.MetaChanged += OnMetaChanged;
        _ = LoadAsync(reset: true);
    }

    protected override void OnNavigatedFrom(NavigationEventArgs e)
    {
        base.OnNavigatedFrom(e);
        Services.Calls.HistoryChanged -= OnHistoryChanged;
        Services.Calls.CallChanged -= OnCallChanged;
        Services.MetaChanged -= OnMetaChanged;
    }

    private void OnHistoryChanged() => _ = LoadAsync(reset: true);

    private void OnMetaChanged()
    {
        // Video calls and joining may be offered now, or no longer.
        if (_items.Any(i => !i.LooksLike(ItemFor(i.Call))))
        {
            _ = LoadAsync(reset: true);
        }
    }

    /// <summary>Who is on a call that goes on, and whether it can be joined, changes while the list shows.</summary>
    private void OnCallChanged(Call call)
    {
        var item = ItemFor(call);
        for (var i = 0; i < _items.Count; i++)
        {
            if (_items[i].Ringid == call.Ringid)
            {
                if (!_items[i].LooksLike(item))
                {
                    _items[i] = item;
                }
                return;
            }
        }
        if (item.CanJoin)
        {
            _ = LoadAsync(reset: true);
        }
    }

    private static RecentCallItem ItemFor(Call call)
    {
        var item = new RecentCallItem(call, Services.Me?.Uuid ?? "", Services.Calls.CanJoin(call));
        item.CanVideo = Services.Calls.OffersVideo(item.Peer);
        return item;
    }

    private async Task LoadAsync(bool reset)
    {
        if (_loading)
        {
            _stale = true;
            return;
        }
        _loading = true;
        LoadingRing.IsActive = _items.Count == 0;
        try
        {
            var page = await Services.Api.ListCallsAsync(new CallQuery(Direction: "all", Limit: 50, Cursor: reset ? null : _cursor));
            if (reset)
            {
                _items.Clear();
            }
            foreach (var call in page.Items)
            {
                _items.Add(ItemFor(call));
            }
            _cursor = page.NextCursor;
        }
        catch (ApiException ex) when (ex.Code != "network")
        {
            Services.ShowNotice(ex.UserMessage);
        }
        catch (ApiException)
        {
            // Offline: keep what is on screen; the reconnect refreshes it.
        }
        finally
        {
            _loading = false;
            LoadingRing.IsActive = false;
            ListCard.Visibility = _items.Count > 0 ? Visibility.Visible : Visibility.Collapsed;
            EmptyState.Visibility = _items.Count == 0 ? Visibility.Visible : Visibility.Collapsed;
            MoreButton.Visibility = _cursor is null ? Visibility.Collapsed : Visibility.Visible;
        }
        if (_stale)
        {
            _stale = false;
            await LoadAsync(reset: true);
        }
    }

    private void OnCallClick(object sender, ItemClickEventArgs e)
    {
        if (e.ClickedItem is RecentCallItem item)
        {
            App.MainWindow?.Shell.ShowCallDetails(item.Ringid);
        }
    }

    private async void OnRedialClick(object sender, RoutedEventArgs e)
    {
        if (sender is FrameworkElement { Tag: string target })
        {
            await Services.Calls.StartCallAsync(target);
        }
    }

    private async void OnJoinClick(object sender, RoutedEventArgs e)
    {
        if (sender is FrameworkElement { Tag: RecentCallItem item })
        {
            await Services.Calls.JoinAsync(item.Call);
        }
    }

    private async void OnVideoCallClick(object sender, RoutedEventArgs e)
    {
        if (sender is FrameworkElement { Tag: string target })
        {
            await Services.Calls.StartCallAsync(target, video: true);
        }
    }

    private void OnMoreClick(object sender, RoutedEventArgs e) => _ = LoadAsync(reset: false);
}
