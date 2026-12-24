using Microsoft.Win32;
using Microsoft.Windows.AppLifecycle;
using Windows.ApplicationModel.Activation;

namespace Ring.Services;

/// <summary>
/// Links to a call, <c>com.teamofsilicons.ring:/call/&lt;ringid&gt;</c>, which other apps and pages
/// open. Ring registers the scheme for this user on every start, as with the login entry, so it
/// also works from a folder without an installer; the MSI registers the same thing for everyone.
/// </summary>
public static class CallLinks
{
    public const string Scheme = "com.teamofsilicons.ring";

    private const string ClassKey = $@"Software\Classes\{Scheme}";
    private const string CommandKey = $@"{ClassKey}\shell\open\command";

    /// <summary>
    /// The Windows App SDK reads a link from this argument, and hands it over as a protocol
    /// activation (ActivationRegistrationManager writes the same one).
    /// </summary>
    private static string Command => $"\"{Environment.ProcessPath}\" \"----ms-protocol:%1\"";

    /// <summary>Points the scheme at this executable, which moves when the app updates.</summary>
    public static void Register()
    {
        var command = Command;
        if (CommandIn(Registry.LocalMachine) == command)
        {
            // Installed for everyone: an entry of this user's own would outlive the app.
            Registry.CurrentUser.DeleteSubKeyTree(ClassKey, throwOnMissingSubKey: false);
            return;
        }
        if (CommandIn(Registry.CurrentUser) == command)
        {
            return;
        }
        using (var scheme = Registry.CurrentUser.CreateSubKey(ClassKey, writable: true))
        {
            scheme.SetValue(null, "URL:Ring call");
            scheme.SetValue("URL Protocol", "");
        }
        using (var icon = Registry.CurrentUser.CreateSubKey($@"{ClassKey}\DefaultIcon", writable: true))
        {
            icon.SetValue(null, $"\"{Environment.ProcessPath}\",0");
        }
        using var open = Registry.CurrentUser.CreateSubKey(CommandKey, writable: true);
        open.SetValue(null, command);
    }

    private static string? CommandIn(RegistryKey root)
    {
        using var key = root.OpenSubKey(CommandKey);
        return key?.GetValue(null) as string;
    }

    /// <summary>The link this activation carries, or null.</summary>
    public static Uri? LinkIn(AppActivationArguments args) =>
        args.Kind == ExtendedActivationKind.Protocol && args.Data is IProtocolActivatedEventArgs protocol ? protocol.Uri : null;

    /// <summary>The call a link is about; null for anything else, so that a stray link only opens Ring.</summary>
    public static string? RingidOf(Uri? link)
    {
        if (link is null || !link.Scheme.Equals(Scheme, StringComparison.OrdinalIgnoreCase))
        {
            return null;
        }
        // com.teamofsilicons.ring:/call/x and com.teamofsilicons.ring://call/x mean the same.
        var parts = $"{link.Host}/{link.AbsolutePath}".Split('/', StringSplitOptions.RemoveEmptyEntries);
        return parts is ["call", var ringid] && ringid.Length <= 64 && ringid.All(c => char.IsAsciiLetterOrDigit(c) || c is '_' or '-')
            ? ringid
            : null;
    }
}
