namespace Ring.Media;

/// <summary>What this PC shows of its person on a call: its camera, or its screen.</summary>
public interface IVideoSource
{
    /// <summary>
    /// Lets go of it. When it has finished, no picture is being handled and none will be. Safe to
    /// call more than once.
    /// </summary>
    Task StopAsync();
}
