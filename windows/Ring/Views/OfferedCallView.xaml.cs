using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation.Peers;
using Microsoft.UI.Xaml.Controls;
using Ring.Services;
using Ring.ViewModels;

namespace Ring.Views;

/// <summary>"Continue your call with Alice here?": Take call moves it to this PC, Not now leaves it where it is.</summary>
public sealed partial class OfferedCallView : UserControl
{
    private OfferedCall? _offered;

    public OfferedCallView()
    {
        InitializeComponent();
    }

    private static AppServices Services => App.Services;

    public void Show(OfferedCall? offered)
    {
        if (ReferenceEquals(_offered, offered))
        {
            return;
        }
        _offered = offered;
        Visibility = offered is null ? Visibility.Collapsed : Visibility.Visible;
        if (offered is null)
        {
            return;
        }
        PersonAvatar.Account = offered.Person;
        QuestionText.Text = offered.Question;
        WhereText.Text = offered.Where;
        SetBusy(false);
        FrameworkElementAutomationPeer.CreatePeerForElement(QuestionText)?.RaiseAutomationEvent(AutomationEvents.LiveRegionChanged);
    }

    private async void OnTakeClick(object sender, RoutedEventArgs e)
    {
        SetBusy(true);
        await Services.Calls.TakeOfferAsync();
        // Still here when the server could not be reached, or behind the recording notice.
        SetBusy(false);
    }

    private async void OnNotNowClick(object sender, RoutedEventArgs e)
    {
        if (_offered is { } offered)
        {
            await Services.Calls.DeclineOfferAsync(offered.Ringid);
        }
    }

    private void SetBusy(bool busy)
    {
        TakeButton.IsEnabled = !busy;
        NotNowButton.IsEnabled = !busy;
    }
}
