using System.ComponentModel;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Ring.Media;
using Ring.Services;
using Ring.ViewModels;
using Windows.System;

namespace Ring.Views;

/// <summary>Outgoing, in-call and voicemail screens for the call this device carries.</summary>
public sealed partial class CallView : UserControl
{
    private readonly KeepAwake _awake = new();

    public CallView()
    {
        InitializeComponent();
        NoticeOverCall.Placement = RecordingNoticePlacement.CallScreen;
        // This view lives as long as the main window; the shell's notice bar is hidden under it.
        Services.Notice += OnNotice;
    }

    public ActiveCall? Call { get; private set; }

    /// <summary>The recording notice shows over this call's people.</summary>
    public bool IsShowingNotice => NoticeOverCall.Visibility == Visibility.Visible;

    private static AppServices Services => App.Services;

    /// <summary>The recording notice about this call, or null to hide it.</summary>
    public void ShowNotice(RecordingNoticeRequest? request) => NoticeOverCall.Show(request);

    public void Show(ActiveCall? call)
    {
        if (!ReferenceEquals(Call, call))
        {
            NoticeBar.IsOpen = false;
            if (Call is not null)
            {
                Call.PropertyChanged -= OnCallPropertyChanged;
            }
            if (call is not null)
            {
                call.PropertyChanged += OnCallPropertyChanged;
            }
        }
        Call = call;
        Bindings.Update();
        Stage.Show(call);
        UpdateAwake();
    }

    private void OnCallPropertyChanged(object? sender, PropertyChangedEventArgs e)
    {
        if (e.PropertyName == nameof(ActiveCall.ShowsVideo))
        {
            UpdateAwake();
        }
    }

    /// <summary>The display stays on while video shows.</summary>
    private void UpdateAwake() => _awake.Set(Call?.ShowsVideo == true);

    private void OnNotice(string message, bool isError)
    {
        if (Call is null)
        {
            return;
        }
        NoticeBar.Severity = isError ? InfoBarSeverity.Error : InfoBarSeverity.Informational;
        NoticeBar.Message = message;
        NoticeBar.IsOpen = true;
    }

    private void OnMuteClick(object sender, RoutedEventArgs e) => Services.Calls.ToggleMute();

    private void OnCameraClick(object sender, RoutedEventArgs e) => Services.Calls.ToggleCamera();

    private async void OnShareClick(object sender, RoutedEventArgs e)
    {
        if (App.MainWindow is { } window)
        {
            await Services.Calls.ToggleSharingAsync(window.Handle);
        }
    }

    private void OnStopSharingClick(object sender, RoutedEventArgs e) => Services.Calls.StopSharing();

    /// <summary>The controls move closer together where the window is narrow.</summary>
    private void OnSizeChanged(object sender, SizeChangedEventArgs e) => ControlRow.Spacing = e.NewSize.Width < 680 ? 10 : 28;

    private void OnCameraBarClosed(InfoBar sender, InfoBarClosedEventArgs args)
    {
        if (Call is { } call)
        {
            call.CameraProblem = CameraProblem.None;
        }
    }

    private async void OnCameraSettingsClick(object sender, RoutedEventArgs e) =>
        await Launcher.LaunchUriAsync(new Uri("ms-settings:privacy-webcam"));

    private async void OnMoveClick(object sender, RoutedEventArgs e)
    {
        var device = await MoveCallDialog.PickAsync(XamlRoot);
        if (device is not null)
        {
            await Services.Calls.OfferMoveAsync(device);
        }
    }

    private async void OnCancelMoveClick(object sender, RoutedEventArgs e) => await Services.Calls.CancelMoveAsync();

    private async void OnHangUpClick(object sender, RoutedEventArgs e) => await Services.Calls.HangUpAsync();

    private async void OnPeopleClick(object sender, RoutedEventArgs e)
    {
        var target = await DialerDialog.PickAsync(XamlRoot, Call);
        if (target is not null)
        {
            await Services.Calls.InviteAsync(target.Id);
        }
    }

    private void OnDevicesFlyoutOpening(object? sender, object e)
    {
        DevicesFlyout.Items.Clear();
        if (!CallMedia.IsAvailable)
        {
            DevicesFlyout.Items.Add(new MenuFlyoutItem { Text = "Call audio is unavailable", IsEnabled = false });
            return;
        }
        AddGroup("MICROPHONE", "input", CallMedia.InputDevices(), Services.Preferences.InputDeviceId, Services.Calls.SetInputDevice);
        DevicesFlyout.Items.Add(new MenuFlyoutSeparator());
        AddGroup("SPEAKER", "output", CallMedia.OutputDevices(), Services.Preferences.OutputDeviceId, Services.Calls.SetOutputDevice);
    }

    private void AddGroup(string title, string group, IReadOnlyList<AudioDevice> devices, string? selected, Action<string?> choose)
    {
        DevicesFlyout.Items.Add(new MenuFlyoutItem { Text = title, IsEnabled = false });
        var choices = new List<(string? Id, string Name)> { (null, "System default") };
        choices.AddRange(devices.Select(d => ((string?)d.Id, d.Name)));
        foreach (var (id, name) in choices)
        {
            var item = new RadioMenuFlyoutItem { Text = name, GroupName = group, IsChecked = id == selected };
            item.Click += (_, _) => choose(id);
            DevicesFlyout.Items.Add(item);
        }
    }
}
