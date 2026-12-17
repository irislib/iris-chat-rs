using System;

namespace IrisChat;

public static class SafeUnixTime
{
    public const ulong MaxUnixTimeSeconds = 253402300799UL;

    public static DateTimeOffset FromUnixTimeSeconds(ulong secs) =>
        DateTimeOffset.FromUnixTimeSeconds((long)Math.Min(secs, MaxUnixTimeSeconds));
}
