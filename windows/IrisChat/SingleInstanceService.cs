using System;
using System.Collections.Generic;
using System.IO;
using System.IO.Pipes;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using System.Threading;
using System.Threading.Tasks;

namespace IrisChat;

public sealed class SingleInstanceService : IDisposable
{
    private const string BaseMutexName = @"Local\IrisChat.Windows";
    private const string BasePipeName = "IrisChat.Windows.Launch";
    private const int MaxPayloadBytes = 64 * 1024;
    private static readonly TimeSpan ReadTimeout = TimeSpan.FromSeconds(2);

    private readonly Mutex _mutex;
    private readonly string _pipeName;
    private readonly CancellationTokenSource _shutdown = new();
    private Task? _listener;

    private SingleInstanceService(Mutex mutex, string pipeName)
    {
        _mutex = mutex;
        _pipeName = pipeName;
    }

    public static SingleInstanceService? ClaimOrSignal(string[] args, bool signalExisting = true)
    {
        var (mutexName, pipeName) = InstanceNames();
        var mutex = new Mutex(initiallyOwned: true, mutexName, out var ownsMutex);
        if (ownsMutex)
        {
            return new SingleInstanceService(mutex, pipeName);
        }

        mutex.Dispose();
        if (signalExisting) SignalPrimary(args, pipeName);
        return null;
    }

    public void Start(Action<IReadOnlyList<string>> onLaunchArgs)
    {
        _listener = Task.Run(() => ListenAsync(onLaunchArgs, _shutdown.Token));
    }

    public void Dispose()
    {
        _shutdown.Cancel();
        try
        {
            _listener?.Wait(TimeSpan.FromMilliseconds(300));
        }
        catch
        {
            // Shutdown should not be blocked by a pipe cancellation race.
        }
        _shutdown.Dispose();
        _mutex.ReleaseMutex();
        _mutex.Dispose();
    }

    private static (string MutexName, string PipeName) InstanceNames()
    {
        var userScope = CurrentUserScopeDigest();
        var testRunId = Environment.GetEnvironmentVariable("IRIS_UI_TEST_RUN_ID")?.Trim();
        if (string.IsNullOrEmpty(testRunId))
            return (BaseMutexName, $"{BasePipeName}.{userScope}");

        var digest = Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(testRunId)))[..16];
        return ($@"{BaseMutexName}.{digest}", $"{BasePipeName}.{userScope}.{digest}");
    }

    private static string CurrentUserScopeDigest()
    {
        string identity;
        try
        {
            identity = System.Security.Principal.WindowsIdentity.GetCurrent().User?.Value
                ?? $"{Environment.UserDomainName}\\{Environment.UserName}";
        }
        catch
        {
            identity = $"{Environment.UserDomainName}\\{Environment.UserName}";
        }
        return Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(identity)))[..16];
    }

    public static void ForwardToPrimary(string[] args) => SignalPrimary(args, InstanceNames().PipeName);

    private static void SignalPrimary(string[] args, string pipeName)
    {
        for (var attempt = 0; attempt < 8; attempt++)
        {
            try
            {
                using var client = new NamedPipeClientStream(
                    ".",
                    pipeName,
                    PipeDirection.Out,
                    PipeOptions.CurrentUserOnly);
                client.Connect(300);
                using var writer = new StreamWriter(client, new UTF8Encoding(false));
                writer.Write(JsonSerializer.Serialize(args));
                return;
            }
            catch
            {
                Thread.Sleep(100);
            }
        }
    }

    private async Task ListenAsync(Action<IReadOnlyList<string>> onLaunchArgs, CancellationToken token)
    {
        while (!token.IsCancellationRequested)
        {
            try
            {
                using var server = new NamedPipeServerStream(
                    _pipeName,
                    PipeDirection.In,
                    maxNumberOfServerInstances: 1,
                    PipeTransmissionMode.Byte,
                    PipeOptions.Asynchronous | PipeOptions.CurrentUserOnly);
                await server.WaitForConnectionAsync(token);
                using var readCts = CancellationTokenSource.CreateLinkedTokenSource(token);
                readCts.CancelAfter(ReadTimeout);
                var payload = await ReadBoundedUtf8Async(server, MaxPayloadBytes, readCts.Token);
                if (payload == null) continue;
                var args = JsonSerializer.Deserialize<string[]>(payload) ?? [];
                onLaunchArgs(args);
            }
            catch (OperationCanceledException) when (token.IsCancellationRequested)
            {
                break;
            }
            catch (OperationCanceledException)
            {
                // Individual client read timed out; keep listening for valid launches.
            }
            catch
            {
                if (!token.IsCancellationRequested)
                {
                    await Task.Delay(200, token);
                }
            }
        }
    }

    private static async Task<string?> ReadBoundedUtf8Async(Stream stream, int maxBytes, CancellationToken token)
    {
        using var ms = new MemoryStream();
        var buffer = new byte[4096];
        var total = 0;
        while (true)
        {
            var read = await stream.ReadAsync(buffer, token);
            if (read == 0) break;
            total += read;
            if (total > maxBytes) return null;
            ms.Write(buffer, 0, read);
        }
        return Encoding.UTF8.GetString(ms.ToArray());
    }
}
