namespace Ring.Services;

/// <summary>
/// Every teamofsilicons.com address the app uses. Nothing else in <c>windows/</c> spells one out.
///
/// <c>backend.ring.teamofsilicons.com</c> is Ring's server, which the app calls. The others are
/// pages a person opens; the server names them in <c>/v1/meta</c>, so a copy of Ring run by another
/// company only needs its server's address, and these are for until it has answered.
/// </summary>
public static class Endpoints
{
    public const string RingBackend = "https://backend.ring.teamofsilicons.com";
    public const string RingPages = "https://ring.teamofsilicons.com";
    public const string AccountsPages = "https://accounts.teamofsilicons.com";

    private const string BackendFlag = "--ring-backend-url";

    public static string Privacy(string? pages) => $"{(string.IsNullOrWhiteSpace(pages) ? RingPages : pages.TrimEnd('/'))}/privacy";

    /// <summary>
    /// The server someone chose: the <c>--ring-backend-url</c> argument, <c>SILICON_RING_BACKEND_URL</c>,
    /// then the one saved on the sign-in screen. Null for the default.
    /// </summary>
    public static string? ChosenBackend(string? saved) =>
        new[]
        {
            FromCommandLine(),
            Environment.GetEnvironmentVariable("SILICON_RING_BACKEND_URL"),
            saved,
        }.Select(Normalize).FirstOrDefault(url => url is not null);

    /// <summary>
    /// The origin of an address the app may use as its server, or null. A session token is sent
    /// there, so it is https, or http to this computer; Debug builds also take http, for a server
    /// on the network.
    /// </summary>
    public static string? Normalize(string? text)
    {
        if (!Uri.TryCreate(text?.Trim(), UriKind.Absolute, out var uri) || uri.UserInfo.Length > 0)
        {
            return null;
        }
        var safe = uri.Scheme == Uri.UriSchemeHttps || (uri.Scheme == Uri.UriSchemeHttp && AllowsHttp(uri));
        return safe ? uri.GetLeftPart(UriPartial.Authority) : null;
    }

    private static bool AllowsHttp(Uri uri)
    {
#if DEBUG
        return true;
#else
        return uri.IsLoopback;
#endif
    }

    private static string? FromCommandLine()
    {
        var args = Environment.GetCommandLineArgs();
        for (var i = 1; i < args.Length; i++)
        {
            if (args[i] == BackendFlag && i + 1 < args.Length)
            {
                return args[i + 1];
            }
            if (args[i].StartsWith(BackendFlag + "=", StringComparison.Ordinal))
            {
                return args[i][(BackendFlag.Length + 1)..];
            }
        }
        return null;
    }
}
