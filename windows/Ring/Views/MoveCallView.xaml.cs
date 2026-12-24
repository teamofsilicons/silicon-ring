using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Ring.Api;
using Ring.Services;
using Ring.ViewModels;

namespace Ring.Views;

/// <summary>The account's other devices, one of which can be asked to take the call.</summary>
public sealed partial class MoveCallView : UserControl
{
    public MoveCallView()
    {
        InitializeComponent();
        Loaded += (_, _) =>
        {
            Services.DevicesChanged += OnDevicesChanged;
            _ = LoadAsync();
        };
        Unloaded += (_, _) => Services.DevicesChanged -= OnDevicesChanged;
    }

    public event Action<DeviceRef>? Picked;

    private static AppServices Services => App.Services;

    private void OnDevicesChanged() => _ = LoadAsync();

    private async Task LoadAsync()
    {
        try
        {
            var devices = await Services.Api.GetDevicesAsync();
            // Not this PC, nor the device the call is on already; the ring command can't carry a call.
            var carrier = Services.Calls.CarrierOfActive;
            var others = devices
                .Where(d => d.Platform != "cli" && !d.Current && d.DeviceId != Services.DeviceId && d.DeviceId != carrier)
                .OrderByDescending(d => d.Online)
                .Select(d => new DeviceItem(d))
                .ToList();
            DevicesList.ItemsSource = others;
            SetStatus(others.Count > 0 ? null : "You aren't signed in to Ring anywhere else. Sign in on another device to move calls to it.");
        }
        catch (ApiException ex)
        {
            if (DevicesList.ItemsSource is null)
            {
                SetStatus(ex.UserMessage);
            }
        }
    }

    private void SetStatus(string? text)
    {
        StatusText.Text = text ?? "";
        StatusText.Visibility = text is null ? Visibility.Collapsed : Visibility.Visible;
    }

    private void OnMoveClick(object sender, RoutedEventArgs e)
    {
        if (sender is FrameworkElement { Tag: DeviceItem item })
        {
            Picked?.Invoke(item.Device.Ref);
        }
    }
}

/// <summary>Shows the devices in a dialog and returns the chosen one, or null.</summary>
public static class MoveCallDialog
{
    public static async Task<DeviceRef?> PickAsync(XamlRoot xamlRoot)
    {
        var view = new MoveCallView();
        var dialog = new ContentDialog
        {
            XamlRoot = xamlRoot,
            Title = "Move call",
            Content = view,
            CloseButtonText = "Cancel",
            Style = (Style)Application.Current.Resources["DefaultContentDialogStyle"],
        }.WithAppTheme();
        DeviceRef? picked = null;
        view.Picked += device =>
        {
            picked = device;
            dialog.Hide();
        };
        // The call ended, or moved, before a device was chosen.
        void OnActiveChanged() => dialog.Hide();
        App.Services.Calls.ActiveChanged += OnActiveChanged;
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
            App.Services.Calls.ActiveChanged -= OnActiveChanged;
        }
        return picked;
    }
}
