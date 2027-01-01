#if DEBUG
using System.Runtime.InteropServices.WindowsRuntime;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Media.Imaging;
using Ring.Api;
using Ring.Controls;
using Ring.Interop;
using Ring.Media;
using Ring.Services;
using Ring.ViewModels;
using Ring.Views;
using Windows.Foundation;
using Windows.Graphics;
using Windows.Graphics.Capture;
using Windows.Graphics.Imaging;

namespace Ring;

/// <summary>
/// Debug builds only. <c>Ring.exe --self-test &lt;folder&gt;</c> draws the call screens with made-up
/// people and pictures, saves a screenshot of each, checks that the pictures are where they belong,
/// captures a window of its own, and tries the camera and ring_ffi.dll as far as they go without a
/// server. It signs in nowhere and
/// calls no one. It ends with 0, or with 1 and the reasons in self-test.txt; Ring's own log is
/// copied beside it.
/// </summary>
internal static class SelfTest
{
    private const string Argument = "--self-test";
    private static readonly TimeSpan Limit = TimeSpan.FromSeconds(120);
    private static readonly TimeSpan Settle = TimeSpan.FromMilliseconds(700);

    private static readonly Account Me = Carbon("me", "Shiv");
    private static readonly Account Alice = Carbon("alice", "Alice");

    private static readonly object Gate = new();
    private static string s_folder = "";
    private static bool s_failed;
    private static bool s_finished;

    /// <summary>Where to put the results, when this start is a self test.</summary>
    public static string? Folder
    {
        get
        {
            var args = Environment.GetCommandLineArgs();
            var at = Array.IndexOf(args, Argument);
            return at >= 0 && at + 1 < args.Length ? Path.GetFullPath(args[at + 1]) : null;
        }
    }

    public static async void Run(string folder)
    {
        Directory.CreateDirectory(folder);
        s_folder = folder;
        File.WriteAllText(ReportPath, "");
        Application.Current.UnhandledException += (_, e) => Check("no unhandled exception", false, e.Exception.ToString());
        _ = Task.Delay(Limit).ContinueWith(_ =>
        {
            Check("in time", false, $"not finished after {Limit.TotalSeconds:0} s");
            Finish();
        });
        try
        {
            Rules();
            await ScreensAsync();
            await PeopleAsync();
            await RingingAsync();
            await CaptureAsync();
            await CameraAsync();
            await MediaAsync();
        }
        catch (Exception ex)
        {
            Check("no exception", false, ex.ToString());
        }
        Finish();
    }

    // ---- who may come onto a call, and take people off it -------------------------------------------

    private static void Rules()
    {
        var bea = Carbon("bea", "Bea");
        var chen = Carbon("chen", "Chen");
        Call With(Participant mine, params Invitation[] invitations) => new()
        {
            State = CallStates.Active,
            CreatedBy = Alice,
            Participants = [new Participant { Account = Alice }, new Participant { Account = bea, InvitedBy = Alice }, mine],
            Invitations = [.. invitations],
        };
        Invitation Rings(Account from, Account to, string state) => new() { From = from, To = to, State = state };

        var left = new Participant { Account = Me, State = "left", InvitedBy = Alice };
        Check("who left can come back", With(left, Rings(Alice, Me, InvitationStates.Accepted)).CanJoin(Me.Uuid), "");
        Check("who missed it can join", With(new Participant { Account = chen }, Rings(Alice, Me, InvitationStates.Missed)).CanJoin(Me.Uuid), "");
        Check("who was removed can't", !With(new Participant { Account = Me, State = "left", Removed = true }).CanJoin(Me.Uuid), "");
        Check("nor can who was asked no longer", !With(left, Rings(Alice, Me, InvitationStates.Cancelled)).CanJoin(Me.Uuid), "");
        Check("nor who is on it", !With(new Participant { Account = Me }).CanJoin(Me.Uuid), "");

        var call = With(new Participant { Account = Me, InvitedBy = Alice }, Rings(Me, chen, InvitationStates.Ringing));
        Check("whoever placed the call takes anyone off it", call.CanRemove(bea.Uuid, Alice.Uuid) && call.CanRemove(chen.Uuid, Alice.Uuid), "");
        Check("the others those they invited", call.CanRemove(chen.Uuid, Me.Uuid) && !call.CanRemove(bea.Uuid, Me.Uuid) && !call.CanRemove(Alice.Uuid, Me.Uuid), "");
    }

    // ---- the call screen ----------------------------------------------------------------------------

    private static async Task ScreensAsync()
    {
        var view = new CallView();
        view.ShowNotice(null);
        var offer = new OfferedCallView
        {
            Margin = new Thickness(24, 12, 24, 0),
            HorizontalAlignment = HorizontalAlignment.Center,
            VerticalAlignment = VerticalAlignment.Top,
            Visibility = Visibility.Collapsed,
        };
        var root = new Grid();
        root.Children.Add(view);
        root.Children.Add(offer);
        var window = new Window { Title = "Ring self test", Content = root };
        var scale = Math.Max(1.0, Win32.GetDpiForWindow(WinRT.Interop.WindowNative.GetWindowHandle(window)) / 96.0);
        window.AppWindow.Resize(new SizeInt32((int)(1100 * scale), (int)(780 * scale)));
        window.Activate();

        using var pictures = new Pictures();
        var call = new ActiveCall(CallWith(Alice), isOutgoing: true, Alice)
        {
            Phase = CallPhase.Ringing,
            Status = "RINGING",
            OffersCamera = true,
            CanMove = true,
            IsCameraWanted = true,
            IsCameraOn = true,
        };
        pictures.Self = call.Self;
        view.Show(call);
        var shot = await ShootAsync(root, "1-ringing-out");
        CheckHalves(shot, root, call.Self, mirrored: true, "own camera while ringing out is mirrored");

        // Answered: one camera fills the space, the own one is in the corner.
        var alice = Peer(Alice);
        alice.Feed = pictures.Add(1280, 720);
        call.Peers.Add(alice);
        call.Phase = CallPhase.Active;
        call.Status = "ON CALL";
        call.Timer = "0:42";
        call.RaiseVideoChanged();
        shot = await ShootAsync(root, "2-one-camera");
        CheckHalves(shot, root, alice.Feed, mirrored: false, "a camera shows the right way round");
        CheckHalves(shot, root, call.Self, mirrored: true, "own camera is mirrored");
        Check("one camera fills the space", SurfaceOf(root, alice.Feed)?.ActualWidth > root.ActualWidth - 100, Size(SurfaceOf(root, alice.Feed)));

        // Four people: an upright phone, someone without a camera, a silicon.
        var bea = Peer(Carbon("bea", "Bea"));
        bea.Feed = pictures.Add(720, 1280);
        var silicon = Peer(new Account { Uuid = "silicon", Id = "si:gardener", Kind = AccountKind.Silicon, DisplayName = "Gardener" });
        var chen = Peer(Carbon("chen", "Chen"));
        chen.IsRinging = true;
        call.Peers.Add(bea);
        call.Peers.Add(silicon);
        call.Peers.Add(chen);
        alice.IsSpeaking = true;
        call.RaiseVideoChanged();
        shot = await ShootAsync(root, "3-four-people");
        CheckHalves(shot, root, alice.Feed, mirrored: false, "a camera in a grid");
        CheckHalves(shot, root, bea.Feed, mirrored: false, "an upright camera in a grid", down: 0.75);
        Check("the silicon note shows", call.SiliconNoteVisibility == Visibility.Visible, call.SiliconNoteVisibility.ToString());

        // More than four scroll.
        for (var i = 0; i < 4; i++)
        {
            var more = Peer(Carbon($"more{i}", $"Guest {i + 1}"));
            more.Feed = pictures.Add(640, 360);
            call.Peers.Add(more);
        }
        call.RaiseVideoChanged();
        await ShootAsync(root, "4-many-people");
        Check("people beyond the space scroll", Find<ScrollViewer>(root, s => s.Content is TilesPanel) is { ScrollableHeight: > 100 },
            $"{Find<ScrollViewer>(root, s => s.Content is TilesPanel)?.ScrollableHeight:0}");

        // Somebody shares a screen: it is large and whole, and the others are a strip below it.
        while (call.Peers.Count > 4)
        {
            call.Peers.RemoveAt(call.Peers.Count - 1);
        }
        bea.Feed = pictures.Add(1600, 900);
        bea.IsScreen = true;
        call.RaiseVideoChanged();
        shot = await ShootAsync(root, "9-shared-screen");
        CheckHalves(shot, root, bea.Feed, mirrored: false, "a shared screen");
        CheckHalves(shot, root, alice.Feed, mirrored: false, "a camera below it");
        var (large, small) = (SurfaceOf(root, bea.Feed), SurfaceOf(root, alice.Feed));
        Check("the shared screen takes most of the room", large?.ActualHeight > 2.5 * small?.ActualHeight && large?.ActualWidth > 3 * small?.ActualWidth, $"{Size(large)} and {Size(small)}");
        bea.IsScreen = false;
        bea.Feed = null;

        // This PC shares its own, and the silicon may see it.
        call.IsCameraWanted = false;
        call.IsCameraOn = false;
        call.OffersSharing = true;
        call.SiliconsSee = true;
        call.IsSharing = true;
        alice.Feed = null;
        call.RaiseVideoChanged();
        await ShootAsync(root, "10-sharing");
        Check("the people show while only this PC shares", call.RosterVisibility == Visibility.Visible && call.SiliconNote.Contains("screen"), call.SiliconNote);
        call.IsSharing = false;
        call.SiliconsSee = false;
        alice.Feed = pictures.Add(1280, 720);
        call.RaiseVideoChanged();

        // A question from another device, a move that waits, and no camera.
        while (call.Peers.Count > 1)
        {
            call.Peers.RemoveAt(call.Peers.Count - 1);
        }
        call.IsCameraWanted = false;
        call.IsCameraOn = false;
        call.CameraProblem = CameraProblem.Denied;
        call.Asking = "Asking iPhone…";
        await ShootAsync(root, "5-no-camera-and-moving");
        call.CameraProblem = CameraProblem.None;
        call.Asking = null;
        offer.Show(new OfferedCall(CallWith(Alice), new HandoffOffer
        {
            Ringid = "call_selftest",
            From = new DeviceRef { DeviceId = "phone", Name = "iPhone", Platform = "ios" },
            To = new DeviceRef { DeviceId = "pc", Name = "PC", Platform = "windows" },
            ExpiresAt = DateTimeOffset.UtcNow.AddMinutes(1),
        }, Me.Uuid));
        await ShootAsync(root, "6-offered-call");
        offer.Show(null);

        // Every camera off: the call looks as it does without video.
        alice.Feed = null;
        call.RaiseVideoChanged();
        await ShootAsync(root, "7-no-video");
        Check("no tiles without video", call.StageVisibility == Visibility.Collapsed && call.RosterVisibility == Visibility.Visible, $"{call.StageVisibility}, {call.RosterVisibility}");

        view.Show(null);
        window.Close();
    }

    // ---- the people on the call ---------------------------------------------------------------------

    private static async Task PeopleAsync()
    {
        var call = new ActiveCall(CallWith(Alice), isOutgoing: true, Alice) { Phase = CallPhase.Active };
        var view = new DialerView { Call = call, Margin = new Thickness(24) };
        var root = new Grid { Background = (Brush)Application.Current.Resources["RingSurfaceBrush"] };
        root.Children.Add(view);
        var window = new Window { Title = "Ring self test", Content = root };
        window.AppWindow.Resize(new SizeInt32(620, 620));
        window.Activate();
        await ShootAsync(root, "11-only-you");

        var alice = Peer(Alice);
        alice.IsRemovable = true;
        var chen = Peer(Carbon("chen", "Chen"));
        chen.IsRinging = true;
        chen.IsRemovable = true;
        call.Peers.Add(alice);
        call.Peers.Add(chen);
        call.Peers.Add(Peer(new Account { Uuid = "silicon", Id = "si:gardener", Kind = AccountKind.Silicon, DisplayName = "Gardener" }));
        await ShootAsync(root, "12-people");
        var labels = new[] { alice, chen, call.Peers[2] }
            .Select(peer => Find<Button>(root, b => ReferenceEquals(b.Tag, peer)) is { Visibility: Visibility.Visible } button ? $"{button.Content}" : "none");
        Check("who can be taken off has a button", string.Join(", ", labels) == "Remove, Stop, none", string.Join(", ", labels));
        call.Peers.Remove(alice);
        await Task.Delay(Settle);
        Check("the list follows the call", Find<Button>(root, b => ReferenceEquals(b.Tag, alice)) is null, "");
        view.Call = null;
        window.Close();
    }

    // ---- the ringing window -------------------------------------------------------------------------

    private static async Task RingingAsync()
    {
        var call = CallWith(Alice);
        var invitation = new Invitation { InvitationId = "inv_selftest", Ringid = call.Ringid, From = Alice, To = Me };
        var window = new IncomingCallWindow();
        window.ShowFor(new IncomingCall(call, invitation, Me.Uuid));
        if (window.Content is FrameworkElement content)
        {
            await ShootAsync(content, "8-incoming-video-call");
            var without = Find<Button>(content, b => b.Content is "Answer without video");
            Check("a video call can be answered without video", without is { Visibility: Visibility.Visible }, $"{without?.Visibility}");
        }
        window.CloseIfOpen();
    }

    // ---- this PC's screen ---------------------------------------------------------------------------

    /// <summary>Captures a window that is red on the left and blue on the right, as Share does with what the person chose.</summary>
    private static async Task CaptureAsync()
    {
        if (!OperatingSystem.IsWindowsVersionAtLeast(10, 0, 20348) || !ScreenCapture.IsSupported)
        {
            Note("this Windows can't capture a window without asking");
            return;
        }
        var halves = new Grid { ColumnDefinitions = { new ColumnDefinition(), new ColumnDefinition() } };
        halves.Children.Add(new Border { Background = new SolidColorBrush(Microsoft.UI.Colors.Red) });
        var blue = new Border { Background = new SolidColorBrush(Microsoft.UI.Colors.Blue) };
        Grid.SetColumn(blue, 1);
        halves.Children.Add(blue);
        var window = new Window { Title = "Ring self test", Content = halves };
        window.AppWindow.Resize(new SizeInt32(900, 600));
        window.Activate();
        await Task.Delay(Settle);

        var gate = new object();
        var count = 0;
        var last = "no picture";
        var ended = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        string Last()
        {
            lock (gate)
            {
                return last;
            }
        }
        GraphicsCaptureItem item;
        try
        {
            item = GraphicsCaptureItem.TryCreateFromWindowId(new Windows.UI.WindowId { Value = window.AppWindow.Id.Value });
        }
        catch (UnauthorizedAccessException)
        {
            // Windows Server wants the person asked, as Share does.
            Note("this Windows can't capture a window without asking");
            window.Close();
            return;
        }
        var screen = ScreenCapture.Open(item, () => ended.TrySetResult());
        // The window stands still: its one picture has to wait for the call to be ready for it.
        await Task.Delay(Settle);
        screen.Send((bgra, stride, width, height) =>
        {
            lock (gate)
            {
                count++;
                last = $"{width}x{height}, {ColorAt(bgra, stride, width / 4, height / 2)} and {ColorAt(bgra, stride, width * 3 / 4, height / 2)}";
            }
        });
        await Task.Delay(Settle);
        Check("a window that stands still is captured", Last().EndsWith("red and blue", StringComparison.Ordinal) && Math.Abs(screen.Width - 900) < 40, Last());

        window.AppWindow.Resize(new SizeInt32(640, 480));
        await Task.Delay(Settle);
        Check("its pictures follow its size", Last().EndsWith("red and blue", StringComparison.Ordinal) && Math.Abs(screen.Width - 640) < 40, $"{Last()}, {count} pictures");

        window.Close();
        Check("closing it ends the capture", await Task.WhenAny(ended.Task, Task.Delay(TimeSpan.FromSeconds(5))) == ended.Task, "");
        await screen.StopAsync();
        var stoppedAt = count;
        await Task.Delay(Settle);
        Check("no picture after the capture stopped", count == stoppedAt, $"{count - stoppedAt}");
    }

    private static unsafe string ColorAt(nint bgra, int stride, int x, int y)
    {
        var pixel = (byte*)bgra + y * stride + x * 4;
        return (pixel[2] > 200, pixel[0] > 200) switch
        {
            (true, false) => "red",
            (false, true) => "blue",
            _ => $"({pixel[2]}, {pixel[1]}, {pixel[0]})",
        };
    }

    // ---- the camera and the library -----------------------------------------------------------------

    /// <summary>No camera is fine here; anything but a clean answer is not.</summary>
    private static async Task CameraAsync()
    {
        var count = 0;
        try
        {
            var camera = await CameraCapture.OpenAsync((in Nv12Frame _) => Interlocked.Increment(ref count), problem => Note($"camera went away: {problem}"));
            await Task.Delay(TimeSpan.FromSeconds(2));
            await camera.StopAsync();
            var stoppedAt = Volatile.Read(ref count);
            await Task.Delay(Settle);
            Check("the camera sends pictures", stoppedAt > 0, $"{stoppedAt} in 2 s at {camera.Width}x{camera.Height}");
            Check("no picture after the camera stopped", Volatile.Read(ref count) == stoppedAt, $"{Volatile.Read(ref count) - stoppedAt}");
        }
        catch (CameraException ex)
        {
            Note($"no camera to try: {ex.Problem}");
        }
    }

    /// <summary>Joins a room on a server that is not there, and leaves: the whole shutdown runs, the frame callback included.</summary>
    private static async Task MediaAsync()
    {
        if (!CallMedia.IsAvailable)
        {
            Note("ring_ffi.dll is not here");
            return;
        }
        Note($"ring_ffi.dll {CallMedia.NativeVersion}");
        var over = new TaskCompletionSource<string>(TaskCreationOptions.RunContinuationsAsynchronously);
        var grant = new MediaGrant { Url = "ws://127.0.0.1:9", Token = "none", Room = "selftest", Identity = "selftest" };
        var media = CallMedia.Connect(grant, null, null, muted: true, (_, e) =>
        {
            if (e.Type == MediaEventTypes.State && e.State is "disconnected" or "failed")
            {
                over.TrySetResult($"{e.State} ({e.Reason})");
            }
        });
        await Task.WhenAny(over.Task, Task.Delay(TimeSpan.FromSeconds(20)));
        Note($"a room that is not there: {(over.Task.IsCompletedSuccessfully ? over.Task.Result : "still connecting")}");
        var left = media.DisconnectAsync();
        Check("leaving a room ends", await Task.WhenAny(left, Task.Delay(TimeSpan.FromSeconds(20))) == left && left.IsCompletedSuccessfully, $"{left.Status}");
        Check("a room that was left can be left again", media.DisconnectAsync().IsCompletedSuccessfully && !media.IsMuted, "");
    }

    // ---- made-up people and pictures ----------------------------------------------------------------

    private static Account Carbon(string uuid, string name) => new() { Uuid = uuid, Id = $"c:{uuid}", DisplayName = name };

    private static CallPeer Peer(Account account) => new(account) { MediaIdentity = account.Uuid };

    private static Call CallWith(Account other) => new()
    {
        Ringid = "call_selftest",
        State = CallStates.Active,
        CreatedBy = other,
        Video = true,
        Participants = [new Participant { Account = Me }, new Participant { Account = other }],
    };

    /// <summary>Pictures that are red on the left and blue on the right, 30 a second from another thread.</summary>
    private sealed unsafe class Pictures : IDisposable
    {
        private const int Padding = 64;

        private readonly List<(VideoFeed Feed, byte[] Pixels, int Width, int Height)> _others = [];
        private readonly byte[] _own = new byte[1280 * 720 * 3 / 2];
        private readonly Thread _thread;
        private volatile bool _stop;

        public Pictures()
        {
            for (var x = 0; x < 1280; x += 2)
            {
                var red = x < 640;
                for (var y = 0; y < 720; y++)
                {
                    _own.AsSpan(y * 1280 + x, 2).Fill(red ? (byte)81 : (byte)41);
                }
                for (var y = 0; y < 360; y++)
                {
                    _own[(720 + y) * 1280 + x] = red ? (byte)90 : (byte)240;
                    _own[(720 + y) * 1280 + x + 1] = red ? (byte)240 : (byte)110;
                }
            }
            _thread = new Thread(Publish) { IsBackground = true, Name = "self test pictures" };
            _thread.Start();
        }

        public VideoFeed? Self { get; set; }

        public VideoFeed Add(int width, int height)
        {
            var stride = width * 4 + Padding;
            var pixels = new byte[stride * height];
            for (var y = 0; y < height; y++)
            {
                for (var x = 0; x < width; x++)
                {
                    var at = y * stride + x * 4;
                    var red = x < width / 2;
                    pixels[at] = red ? (byte)40 : (byte)200;
                    pixels[at + 1] = 60;
                    pixels[at + 2] = red ? (byte)200 : (byte)40;
                    pixels[at + 3] = 255;
                }
            }
            var feed = new VideoFeed();
            lock (_others)
            {
                _others.Add((feed, pixels, width, height));
            }
            return feed;
        }

        public void Dispose()
        {
            _stop = true;
            _thread.Join();
        }

        private void Publish()
        {
            for (var tick = 0; !_stop; tick++)
            {
                lock (_others)
                {
                    foreach (var (feed, pixels, width, height) in _others)
                    {
                        // The first row flickers, so that every picture is another one.
                        pixels.AsSpan(0, width * 4).Fill(tick % 2 == 0 ? (byte)255 : (byte)120);
                        fixed (byte* first = pixels)
                        {
                            feed.Publish(first, width, height, width * 4 + Padding);
                        }
                    }
                }
                fixed (byte* own = _own)
                {
                    Self?.PublishPreview(new Nv12Frame(own, 1280, own + 1280 * 720, 1280, 1280, 720));
                }
                Thread.Sleep(33);
            }
        }
    }

    // ---- screenshots --------------------------------------------------------------------------------

    private sealed record Shot(byte[] Bgra, int Width, int Height, double Scale);

    private static async Task<Shot> ShootAsync(FrameworkElement root, string name)
    {
        await Task.Delay(Settle);
        var target = new RenderTargetBitmap();
        await target.RenderAsync(root);
        var bgra = (await target.GetPixelsAsync()).ToArray();
        var shot = new Shot(bgra, target.PixelWidth, target.PixelHeight, target.PixelWidth / Math.Max(1, root.ActualWidth));
        Check($"{name} was drawn", shot is { Width: > 0, Height: > 0 }, $"{shot.Width}x{shot.Height}");
        if (shot is { Width: > 0, Height: > 0 })
        {
            using var file = File.Create(Path.Combine(s_folder, $"{name}.png"));
            using var stream = file.AsRandomAccessStream();
            var encoder = await BitmapEncoder.CreateAsync(BitmapEncoder.PngEncoderId, stream);
            encoder.SetPixelData(BitmapPixelFormat.Bgra8, BitmapAlphaMode.Premultiplied, (uint)shot.Width, (uint)shot.Height, 96, 96, bgra);
            await encoder.FlushAsync();
        }
        return shot;
    }

    /// <summary>Red left and blue right, or the other way round in a mirror.</summary>
    private static void CheckHalves(Shot shot, FrameworkElement root, VideoFeed feed, bool mirrored, string what, double down = 0.5)
    {
        if (SurfaceOf(root, feed) is not { } surface)
        {
            Check(what, false, "not on screen");
            return;
        }
        var left = At(shot, root, surface, 0.4, down);
        var right = At(shot, root, surface, 0.6, down);
        var (red, blue) = mirrored ? (right, left) : (left, right);
        Check(what, red.R > red.B + 60 && blue.B > blue.R + 60, $"left {left}, right {right}, {Size(surface)}");
    }

    private static (int R, int G, int B) At(Shot shot, FrameworkElement root, FrameworkElement element, double across, double down)
    {
        var point = element.TransformToVisual(root).TransformPoint(new Point(element.ActualWidth * across, element.ActualHeight * down));
        var x = Math.Clamp((int)(point.X * shot.Scale), 0, shot.Width - 1);
        var y = Math.Clamp((int)(point.Y * shot.Scale), 0, shot.Height - 1);
        var at = (y * shot.Width + x) * 4;
        return (shot.Bgra[at + 2], shot.Bgra[at + 1], shot.Bgra[at]);
    }

    private static string Size(FrameworkElement? element) => element is null ? "not on screen" : $"{element.ActualWidth:0}x{element.ActualHeight:0}";

    private static VideoSurface? SurfaceOf(DependencyObject root, VideoFeed feed) => Find<VideoSurface>(root, s => ReferenceEquals(s.Feed, feed));

    private static T? Find<T>(DependencyObject root, Func<T, bool> matches) where T : DependencyObject
    {
        if (root is T found && matches(found))
        {
            return found;
        }
        for (var i = 0; i < VisualTreeHelper.GetChildrenCount(root); i++)
        {
            if (Find(VisualTreeHelper.GetChild(root, i), matches) is { } below)
            {
                return below;
            }
        }
        return null;
    }

    // ---- the report ---------------------------------------------------------------------------------

    private static string ReportPath => Path.Combine(s_folder, "self-test.txt");

    private static void Check(string what, bool holds, string found) => Write($"{(holds ? "ok     " : "FAILED ")} {what}: {found}", failed: !holds);

    private static void Note(string text) => Write($"note    {text}", failed: false);

    private static void Write(string line, bool failed)
    {
        lock (Gate)
        {
            if (!s_finished)
            {
                s_failed |= failed;
                File.AppendAllText(ReportPath, line + Environment.NewLine);
            }
        }
    }

    private static void Finish()
    {
        lock (Gate)
        {
            if (s_finished)
            {
                return;
            }
            s_finished = true;
            var log = Path.Combine(AppPaths.DataDirectory, "ring.log");
            if (File.Exists(log))
            {
                File.Copy(log, Path.Combine(s_folder, "ring.log"), overwrite: true);
            }
            File.AppendAllText(ReportPath, (s_failed ? "FAILED" : "PASSED") + Environment.NewLine);
        }
        Environment.Exit(s_failed ? 1 : 0);
    }
}
#endif
