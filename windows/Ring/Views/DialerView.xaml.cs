using System.Collections.ObjectModel;
using System.Collections.Specialized;
using System.ComponentModel;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Ring.Api;
using Ring.Services;
using Ring.ViewModels;
using Windows.System;

namespace Ring.Views;

/// <summary>
/// The dialer: type an id for a live lookup, or pick someone recent. Over a call it also lists who
/// is on it, with Remove for those this person may take off it.
/// </summary>
public sealed partial class DialerView : UserControl
{
    private readonly ObservableCollection<PersonItem> _recent = [];
    // The recent people last found, before those on the call are left out.
    private List<RecentPerson> _found = [];
    private CancellationTokenSource? _lookup;
    private AccountLookup? _result;
    private ActiveCall? _call;

    public DialerView()
    {
        InitializeComponent();
        RecentList.ItemsSource = _recent;
        Loaded += async (_, _) =>
        {
            QueryBox.Focus(FocusState.Programmatic);
            await LoadRecentAsync();
        };
    }

    /// <summary>The call someone is added to, rather than starting a new one.</summary>
    public ActiveCall? Call
    {
        get => _call;
        set
        {
            if (_call is not null)
            {
                _call.Peers.CollectionChanged -= OnPeersChanged;
            }
            _call = value;
            if (value is not null)
            {
                value.Peers.CollectionChanged += OnPeersChanged;
            }
            OnCallPanel.Visibility = Vis.Of(value is not null);
            OnCallList.ItemsSource = value?.Peers;
            ResultCallLabel.Text = value is null ? "Call" : "Add";
            ShowPeople();
        }
    }

    /// <summary>Who to call or invite.</summary>
    public event Action<DialerChoice>? Picked;

    private static AppServices Services => App.Services;

    private async Task LoadRecentAsync()
    {
        if (!Services.IsSignedIn)
        {
            // Nobody's recent people: the self test.
            return;
        }
        try
        {
            _found = await Services.Api.GetRecentPeopleAsync(limit: 8);
        }
        catch (ApiException)
        {
            // The list is a shortcut; typing an id still works.
        }
        ShowRecent();
    }

    private void ShowRecent()
    {
        _recent.Clear();
        foreach (var person in _found.Where(p => !IsOnCall(p.Account)))
        {
            var meta = $"{Format.Pixel(person.Account.Id)} · {Format.When(person.LastCallAt)}";
            _recent.Add(new PersonItem(person.Account, meta));
        }
        RecentHeader.Visibility = _recent.Count == 0 ? Visibility.Collapsed : Visibility.Visible;
    }

    // ---- who is on the call -------------------------------------------------------------------------

    private bool IsOnCall(Account account) => _call?.Peers.Any(p => p.Uuid == account.Uuid) == true;

    private void OnPeersChanged(object? sender, NotifyCollectionChangedEventArgs e) => ShowPeople();

    /// <summary>Somebody came or went: who can be added follows.</summary>
    private void ShowPeople()
    {
        OnlyYouText.Visibility = Vis.Of(_call?.Peers.Count == 0);
        ShowRecent();
        if (_result is { } result)
        {
            ShowResult(result);
        }
    }

    /// <summary>Ringing just stops; whoever talks on the call is asked about first.</summary>
    private async void OnRemoveClick(object sender, RoutedEventArgs e)
    {
        if (sender is not Button { Tag: CallPeer peer } button)
        {
            return;
        }
        if (peer.IsRinging)
        {
            await RemoveAsync(peer);
            return;
        }
        RemoveQuestion.Text = $"Remove {peer.Name} from the call?";
        ConfirmRemoveButton.Tag = peer;
        RemoveFlyout.ShowAt(button);
    }

    private void OnKeepClick(object sender, RoutedEventArgs e) => RemoveFlyout.Hide();

    private async void OnConfirmRemoveClick(object sender, RoutedEventArgs e)
    {
        RemoveFlyout.Hide();
        if (ConfirmRemoveButton.Tag is CallPeer peer)
        {
            await RemoveAsync(peer);
        }
    }

    private async Task RemoveAsync(CallPeer peer)
    {
        // Gone meanwhile, by themselves or taken off by somebody else.
        if (peer.IsLeaving || _call?.Peers.Contains(peer) != true)
        {
            return;
        }
        peer.IsLeaving = true;
        var error = await Services.Calls.RemoveAsync(peer.Account);
        peer.IsLeaving = false;
        RemoveError.Text = error ?? "";
        RemoveError.Visibility = Vis.Of(error is not null);
    }

    // ---- looking somebody up ------------------------------------------------------------------------

    private async void OnQueryChanged(object sender, TextChangedEventArgs e)
    {
        _lookup?.Cancel();
        _result = null;
        ResultCard.Visibility = Visibility.Collapsed;
        var text = QueryBox.Text;
        if (string.IsNullOrWhiteSpace(text))
        {
            LookupStatus.Visibility = Visibility.Collapsed;
            return;
        }
        var reference = Format.ActorReference(text);
        if (reference is null)
        {
            SetStatus(text.Contains(':') ? "THAT DOESN'T LOOK LIKE AN ID" : "START WITH C: OR SI:");
            return;
        }

        var cts = new CancellationTokenSource();
        _lookup = cts;
        SetStatus("LOOKING UP…");
        try
        {
            await Task.Delay(300, cts.Token);
            var lookup = await Services.Api.LookupAccountAsync(reference, cts.Token);
            if (cts.IsCancellationRequested)
            {
                return;
            }
            ShowResult(lookup);
        }
        catch (OperationCanceledException)
        {
            // A newer keystroke took over.
        }
        catch (ApiException ex)
        {
            if (!cts.IsCancellationRequested)
            {
                SetStatus(ex.Code == "account_not_found" ? "NO ONE HAS THAT ID" : Format.Pixel(ex.Message));
            }
        }
    }

    private void ShowResult(AccountLookup lookup)
    {
        _result = lookup;
        LookupStatus.Visibility = Visibility.Collapsed;
        ResultAvatar.Account = lookup.Account;
        ResultName.Text = lookup.Account.Label;
        ResultHandle.Text = Format.Pixel(lookup.Account.Id);
        SiliconBadge.Visibility = lookup.Account.IsSilicon ? Visibility.Visible : Visibility.Collapsed;
        var isOnCall = IsOnCall(lookup.Account);
        OnRingText.Text = isOnCall ? "ON THE CALL" : lookup.OnRing ? "ON RING" : "NOT ON RING YET";
        ResultCallButton.Visibility = Vis.Of(!isOnCall);
        ResultVideoButton.Visibility = Vis.Of(_call is null && Services.Calls.OffersVideo(lookup.Account));
        ResultCard.Visibility = Visibility.Visible;
    }

    private void SetStatus(string text)
    {
        LookupStatus.Text = text;
        LookupStatus.Visibility = Visibility.Visible;
    }

    private void OnResultCallClick(object sender, RoutedEventArgs e) => PickResult(video: false);

    private void OnResultVideoClick(object sender, RoutedEventArgs e) => PickResult(video: true);

    private void PickResult(bool video)
    {
        if (_result is { } result && !IsOnCall(result.Account))
        {
            Picked?.Invoke(new DialerChoice(result.Account.Id, video));
        }
    }

    private void OnQueryKeyDown(object sender, KeyRoutedEventArgs e)
    {
        if (e.Key == VirtualKey.Enter && _result is not null)
        {
            e.Handled = true;
            PickResult(video: false);
        }
    }

    private void OnRecentClick(object sender, ItemClickEventArgs e)
    {
        if (e.ClickedItem is PersonItem person)
        {
            Picked?.Invoke(new DialerChoice(person.Account.Id, Video: false));
        }
    }
}

/// <summary>The actor reference chosen in the dialer, and whether to call them with video.</summary>
public sealed record DialerChoice(string Id, bool Video);

/// <summary>Shows the dialer in a dialog and returns the choice, or null.</summary>
public static class DialerDialog
{
    /// <summary>For a new call, or to see and change who is on <paramref name="call"/>.</summary>
    public static async Task<DialerChoice?> PickAsync(XamlRoot xamlRoot, ActiveCall? call = null)
    {
        var view = new DialerView { Call = call };
        var dialog = new ContentDialog
        {
            XamlRoot = xamlRoot,
            Title = call is null ? "New call" : "People on this call",
            Content = view,
            CloseButtonText = call is null ? "Cancel" : "Close",
            Style = (Style)Application.Current.Resources["DefaultContentDialogStyle"],
        }.WithAppTheme();
        DialerChoice? picked = null;
        view.Picked += choice =>
        {
            picked = choice;
            dialog.Hide();
        };
        void OnCallPropertyChanged(object? sender, PropertyChangedEventArgs e)
        {
            if (call is { IsEnded: true })
            {
                dialog.Hide();
            }
        }
        if (call is not null)
        {
            call.PropertyChanged += OnCallPropertyChanged;
        }
        try
        {
            await dialog.ShowAsync();
        }
        catch (System.Runtime.InteropServices.COMException)
        {
            // Another dialog is already open on this window.
            return null;
        }
        finally
        {
            view.Call = null;
            if (call is not null)
            {
                call.PropertyChanged -= OnCallPropertyChanged;
            }
        }
        return picked;
    }
}
