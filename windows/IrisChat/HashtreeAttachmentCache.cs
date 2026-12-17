using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Threading;
using System.Threading.Tasks;
using IrisChat.Bindings;

namespace IrisChat;

/// Disk-backed cache for blobs fetched via the Rust core's blossom resolver.
/// Mirrors the iOS AppManager's attachment cache behaviour:
///   - cap on disk usage with LRU eviction
///   - identical key (nhash) returns identical bytes so callers can be cheap
public sealed class HashtreeAttachmentCache
{
    private const long DefaultCacheLimitBytes = 128L * 1024L * 1024L;

    private readonly string _attachmentsRoot;
    private readonly string _downloadedDir;
    private readonly long _cacheLimitBytes;
    private readonly ConcurrentDictionary<(long Generation, string Key), Lazy<Task<byte[]?>>> _inflight = new();
    private readonly object _gate = new();
    private readonly Func<string, Task<byte[]?>> _download;
    private long _generation;

    public long Generation { get { lock (_gate) return _generation; } }
    public bool IsCurrent(long generation) { lock (_gate) return generation == _generation; }

    // Must run before the account directory is deleted. Waiting on the same
    // short filesystem lock prevents a completed old download recreating it.
    public void Invalidate()
    {
        lock (_gate) { _generation++; _inflight.Clear(); }
    }

    public HashtreeAttachmentCache(string dataDir, long cacheLimitBytes = DefaultCacheLimitBytes, Func<string, Task<byte[]?>>? download = null)
    {
        _attachmentsRoot = Path.Combine(dataDir, "attachments");
        _downloadedDir = Path.Combine(_attachmentsRoot, "downloaded");
        _cacheLimitBytes = cacheLimitBytes;
        _download = download ?? DownloadAsync;
        Directory.CreateDirectory(_downloadedDir);
        Directory.CreateDirectory(Path.Combine(_attachmentsRoot, "outgoing"));
    }

    public string OutgoingDir => Path.Combine(_attachmentsRoot, "outgoing");

    public Task<byte[]?> ResolvePictureAsync(string nhash)
    {
        var trimmed = nhash?.Trim();
        if (string.IsNullOrEmpty(trimmed)) return Task.FromResult<byte[]?>(null);
        return ResolveAsync($"picture-{Safe(trimmed!)}", trimmed!);
    }

    public Task<byte[]?> ResolveAttachmentAsync(MessageAttachmentSnapshot attachment)
    {
        var key = $"{Safe(attachment.nhash)}-{Safe(attachment.filename)}";
        return ResolveAsync(key, attachment.nhash);
    }

    public string? GetCachedAttachmentPath(MessageAttachmentSnapshot attachment, byte[] data, long generation)
    {
        lock (_gate)
        {
            if (generation != _generation) return null;
            Directory.CreateDirectory(_downloadedDir);
            var key = $"{Safe(attachment.nhash)}-{Safe(attachment.filename)}";
            var fullPath = Path.GetFullPath(Path.Combine(_downloadedDir, key));
            if (!File.Exists(fullPath))
            {
                File.WriteAllBytes(fullPath, data);
                StampMarkOfTheWeb(fullPath);
            }
            else File.SetLastWriteTime(fullPath, DateTime.Now);
            Prune(fullPath);
            return fullPath;
        }
    }

    /// Stage an outgoing file by copying into our local outbox so the Rust core
    /// can read it from a stable path while the user moves on.
    public (string Path, string Filename) StageOutgoing(string sourcePath)
    {
        var filename = Path.GetFileName(sourcePath);
        if (string.IsNullOrWhiteSpace(filename)) filename = "attachment";
        lock (_gate)
        {
            Directory.CreateDirectory(OutgoingDir);
            var dest = Path.Combine(OutgoingDir, $"{Guid.NewGuid()}-{SanitizeFileName(filename)}");
            File.Copy(sourcePath, dest, overwrite: true);
            return (dest, filename);
        }
    }

    public void RemoveOutgoing(IEnumerable<string> paths)
    {
        if (paths == null) return;
        lock (_gate)
        {
            var outgoingRoot = Path.GetFullPath(OutgoingDir);
            if (!outgoingRoot.EndsWith(Path.DirectorySeparatorChar))
                outgoingRoot += Path.DirectorySeparatorChar;
            foreach (var raw in paths)
            {
                if (string.IsNullOrWhiteSpace(raw)) continue;
                try
                {
                    var full = Path.GetFullPath(raw);
                    if (!full.StartsWith(outgoingRoot, StringComparison.OrdinalIgnoreCase)) continue;
                    if (File.Exists(full)) File.Delete(full);
                }
                catch { /* Best-effort cleanup. */ }
            }
        }
    }

    public void SweepOutgoing(IReadOnlyCollection<string>? preservePaths = null)
    {
        lock (_gate)
        {
            if (!Directory.Exists(OutgoingDir)) return;
            HashSet<string>? preserved = null;
            if (preservePaths != null && preservePaths.Count > 0)
            {
                preserved = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
                foreach (var p in preservePaths)
                {
                    if (!string.IsNullOrWhiteSpace(p))
                    {
                        try { preserved.Add(Path.GetFullPath(p)); } catch { }
                    }
                }
            }
            try
            {
                foreach (var file in Directory.EnumerateFiles(OutgoingDir))
                {
                    try
                    {
                        var full = Path.GetFullPath(file);
                        if (preserved != null && preserved.Contains(full)) continue;
                        File.Delete(full);
                    }
                    catch { /* Best-effort cleanup. */ }
                }
            }
            catch { /* Best-effort cleanup. */ }
        }
    }

    private async Task<byte[]?> ResolveAsync(string cacheKey, string nhash)
    {
        var generation = Generation;
        var path = Path.Combine(_downloadedDir, cacheKey);
        var cached = await Task.Run(() =>
        {
            lock (_gate)
            {
                if (generation != _generation || !File.Exists(path)) return null;
                try { File.SetLastWriteTime(path, DateTime.Now); return File.ReadAllBytes(path); }
                catch { return null; }
            }
        }).ConfigureAwait(false);
        if (!IsCurrent(generation)) return null;
        if (cached != null) return cached;

        // Old completion/removal must not disturb a new account's same-key load.
        var key = (generation, cacheKey);
        var task = _inflight.GetOrAdd(key,
            _ => new Lazy<Task<byte[]?>>(() => DownloadAndCacheAsync(nhash, path, generation), LazyThreadSafetyMode.ExecutionAndPublication)).Value;
        try { return await task.ConfigureAwait(false); }
        finally { _inflight.TryRemove(key, out _); }
    }

    private async Task<byte[]?> DownloadAndCacheAsync(string nhash, string path, long generation)
    {
        var data = await _download(nhash).ConfigureAwait(false);
        if (data == null || data.Length == 0) return null;
        lock (_gate)
        {
            if (generation != _generation) return null;
            try
            {
                var fullPath = Path.GetFullPath(path);
                Directory.CreateDirectory(_downloadedDir);
                File.WriteAllBytes(fullPath, data);
                StampMarkOfTheWeb(fullPath);
                Prune(fullPath);
            }
            catch { /* Cache write is best-effort. */ }
            return data;
        }
    }

    private static Task<byte[]?> DownloadAsync(string nhash) => Task.Run(() =>
    {
        try
        {
            var result = Native.DownloadHashtreeAttachment(nhash);
            return string.IsNullOrEmpty(result.dataBase64) ? null : Convert.FromBase64String(result.dataBase64);
        }
        catch { return null; }
    });

    private void Prune(string protectedPath)
    {
        try
        {
            var files = new DirectoryInfo(_downloadedDir).GetFiles();
            var total = 0L;
            foreach (var f in files) total += f.Length;
            if (total <= _cacheLimitBytes) return;

            var protectedFull = Path.GetFullPath(protectedPath);
            foreach (var f in files.OrderBy(f => f.LastWriteTime))
            {
                if (Path.GetFullPath(f.FullName) == protectedFull) continue;
                try { f.Delete(); total -= f.Length; } catch { }
                if (total <= _cacheLimitBytes) break;
            }
        }
        catch
        {
            // Pruning is best-effort.
        }
    }

    private static readonly HashSet<string> ReservedWindowsDeviceNames = new(StringComparer.OrdinalIgnoreCase)
    {
        "CON", "PRN", "AUX", "NUL",
        "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
        "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    };

    internal static void StampMarkOfTheWeb(string path)
    {
        try
        {
            var fullPath = Path.GetFullPath(path);
            File.WriteAllText(fullPath + ":Zone.Identifier", "[ZoneTransfer]\r\nZoneId=3\r\n");
        }
        catch
        {
            // Non-NTFS volumes may not support alternate data streams.
        }
    }

    private static bool IsBidiOrControl(char c) =>
        char.IsControl(c)
        || c == '\u061C'
        || c == '\u200E'
        || c == '\u200F'
        || (c >= '\u202A' && c <= '\u202E')
        || (c >= '\u2066' && c <= '\u2069');

    private static bool IsReservedWindowsDeviceName(string fileName)
    {
        var dot = fileName.IndexOf('.');
        var stem = (dot >= 0 ? fileName[..dot] : fileName).TrimEnd();
        return ReservedWindowsDeviceNames.Contains(stem);
    }

    public static string SanitizeFileName(string value)
    {
        var invalid = Path.GetInvalidFileNameChars();
        var s = string.IsNullOrWhiteSpace(value) ? "attachment" : value;
        var sb = new System.Text.StringBuilder(s.Length);
        for (int i = 0; i < s.Length; i++)
        {
            var c = s[i];
            if (IsBidiOrControl(c)) continue;
            sb.Append((Array.IndexOf(invalid, c) >= 0 || c == ':' || c == '\\' || c == '/') ? '-' : c);
        }
        var start = 0;
        var end = sb.Length;
        while (start < end && (sb[start] == '.' || char.IsWhiteSpace(sb[start])))
            start++;
        while (end > start && (sb[end - 1] == '.' || char.IsWhiteSpace(sb[end - 1])))
            end--;
        var result = start < end ? sb.ToString(start, end - start) : string.Empty;
        if (string.IsNullOrEmpty(result)) return "attachment";
        if (IsReservedWindowsDeviceName(result)) result = "_" + result;
        return result;
    }

    private static string Safe(string value) => SanitizeFileName(value);
}
