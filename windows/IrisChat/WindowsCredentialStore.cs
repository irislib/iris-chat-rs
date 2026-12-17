using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;

namespace IrisChat;

/// Persists the owner/device secret bundle in the Windows Credential Manager.
/// Mirrors KeychainSecretStore (iOS/macOS) and the Android Keystore-backed
/// store: secrets stay outside the Rust plaintext app snapshot.
public sealed class WindowsCredentialStore
{
    public enum CredentialLoadStatus
    {
        Found,
        Missing,
        Unavailable,
    }

    public sealed record CredentialLoadResult<T>(
        CredentialLoadStatus Status,
        T? Value,
        int ErrorCode = 0
    ) where T : class;

    public sealed record StoredAccountBundle(
        string? OwnerNsec,
        string OwnerPubkeyHex,
        string DeviceNsec
    );
    public sealed record StoredPendingDeviceLink(
        string DeviceNsec,
        string ApprovalBootstrapJson
    );

    private readonly string _targetName;
    private readonly string? _filePath;

    public WindowsCredentialStore(
        string targetName = "to.iris.chat/stored-account-bundle",
        string? filePath = null)
    {
        _targetName = targetName;
        _filePath = filePath;
    }

    public StoredAccountBundle? Load()
        => LoadResult().Value;

    public CredentialLoadResult<StoredAccountBundle> LoadResult()
        => LoadValueResult<StoredAccountBundle>(IsValidBundle);

    public StoredPendingDeviceLink? LoadPendingDeviceLink()
        => LoadPendingDeviceLinkResult().Value;

    public CredentialLoadResult<StoredPendingDeviceLink> LoadPendingDeviceLinkResult()
        => LoadValueResult<StoredPendingDeviceLink>(IsValidPendingLink);

    private static bool IsValidBundle(StoredAccountBundle? bundle)
        => bundle is not null
            && !string.IsNullOrWhiteSpace(bundle.OwnerPubkeyHex)
            && !string.IsNullOrWhiteSpace(bundle.DeviceNsec);

    private static bool IsValidPendingLink(StoredPendingDeviceLink? link)
        => link is not null
            && !string.IsNullOrWhiteSpace(link.DeviceNsec)
            && !string.IsNullOrWhiteSpace(link.ApprovalBootstrapJson);

    private CredentialLoadResult<T> LoadValueResult<T>(Func<T?, bool> isValid) where T : class
    {
        if (_filePath is not null)
        {
            string raw;
            try
            {
                raw = File.ReadAllText(_filePath);
            }
            catch (FileNotFoundException)
            {
                return new(CredentialLoadStatus.Missing, null);
            }
            catch (DirectoryNotFoundException)
            {
                return new(CredentialLoadStatus.Missing, null);
            }
            catch (IOException error)
            {
                return new(CredentialLoadStatus.Unavailable, null, error.HResult);
            }
            catch (UnauthorizedAccessException error)
            {
                return new(CredentialLoadStatus.Unavailable, null, error.HResult);
            }
            catch
            {
                return new(CredentialLoadStatus.Missing, null);
            }
            try
            {
                var parsed = JsonSerializer.Deserialize<T>(raw);
                return isValid(parsed)
                    ? new(CredentialLoadStatus.Found, parsed)
                    : new(CredentialLoadStatus.Missing, null);
            }
            catch
            {
                return new(CredentialLoadStatus.Missing, null);
            }
        }
        if (!CredRead(_targetName, CRED_TYPE_GENERIC, 0, out var credPtr))
        {
            var err = Marshal.GetLastWin32Error();
            return err == ERROR_NOT_FOUND
                ? new(CredentialLoadStatus.Missing, null, err)
                : new(CredentialLoadStatus.Unavailable, null, err);
        }

        try
        {
            var cred = Marshal.PtrToStructure<CREDENTIAL>(credPtr);
            if (cred.CredentialBlob == IntPtr.Zero || cred.CredentialBlobSize == 0)
            {
                return new(CredentialLoadStatus.Missing, null);
            }

            var data = new byte[cred.CredentialBlobSize];
            Marshal.Copy(cred.CredentialBlob, data, 0, (int)cred.CredentialBlobSize);
            var json = Encoding.UTF8.GetString(data);
            var parsed = JsonSerializer.Deserialize<T>(json);
            return isValid(parsed)
                ? new(CredentialLoadStatus.Found, parsed)
                : new(CredentialLoadStatus.Missing, null);
        }
        catch
        {
            return new(CredentialLoadStatus.Missing, null);
        }
        finally
        {
            CredFree(credPtr);
        }
    }

    public void Save(StoredAccountBundle bundle)
        => SaveValue(bundle);

    public bool TrySave(StoredAccountBundle bundle)
    {
        try
        {
            SaveValue(bundle);
            return true;
        }
        catch
        {
            return false;
        }
    }

    public void SavePendingDeviceLink(StoredPendingDeviceLink link)
        => SaveValue(link);

    public bool TrySavePendingDeviceLink(StoredPendingDeviceLink link)
    {
        try
        {
            SaveValue(link);
            return true;
        }
        catch
        {
            return false;
        }
    }

    private void SaveValue<T>(T value)
    {
        var json = JsonSerializer.Serialize(value);
        if (_filePath is not null)
        {
            Directory.CreateDirectory(Path.GetDirectoryName(_filePath)!);
            var temporary = $"{_filePath}.{Environment.ProcessId}.{Guid.NewGuid():N}.tmp";
            try
            {
                File.WriteAllText(temporary, json);
                File.Move(temporary, _filePath, overwrite: true);
            }
            catch
            {
                try { File.Delete(temporary); } catch { }
                throw;
            }
            return;
        }
        var blob = Encoding.UTF8.GetBytes(json);
        var blobPtr = Marshal.AllocHGlobal(blob.Length);
        try
        {
            Marshal.Copy(blob, 0, blobPtr, blob.Length);
            var cred = new CREDENTIAL
            {
                Type = CRED_TYPE_GENERIC,
                TargetName = _targetName,
                CredentialBlobSize = (uint)blob.Length,
                CredentialBlob = blobPtr,
                Persist = CRED_PERSIST_LOCAL_MACHINE,
                UserName = Environment.UserName,
            };
            if (!CredWrite(ref cred, 0))
            {
                throw new InvalidOperationException(
                    $"CredWrite failed: {Marshal.GetLastWin32Error()}"
                );
            }
        }
        finally
        {
            Marshal.FreeHGlobal(blobPtr);
        }
    }

    public bool Clear()
    {
        if (_filePath is not null)
        {
            try
            {
                File.Delete(_filePath);
                return !File.Exists(_filePath);
            }
            catch
            {
                return false;
            }
        }
        var deleted = CredDelete(_targetName, CRED_TYPE_GENERIC, 0);
        var error = deleted ? 0 : Marshal.GetLastWin32Error();
        if (!deleted && error != ERROR_NOT_FOUND) return false;
        if (CredRead(_targetName, CRED_TYPE_GENERIC, 0, out var credPtr))
        {
            CredFree(credPtr);
            return false;
        }
        return Marshal.GetLastWin32Error() == ERROR_NOT_FOUND;
    }

    private const uint CRED_TYPE_GENERIC = 1;
    private const uint CRED_PERSIST_LOCAL_MACHINE = 2;
    private const int ERROR_NOT_FOUND = 1168;

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct CREDENTIAL
    {
        public uint Flags;
        public uint Type;
        public string TargetName;
        public string? Comment;
        public System.Runtime.InteropServices.ComTypes.FILETIME LastWritten;
        public uint CredentialBlobSize;
        public IntPtr CredentialBlob;
        public uint Persist;
        public uint AttributeCount;
        public IntPtr Attributes;
        public string? TargetAlias;
        public string UserName;
    }

    [DllImport("Advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode, EntryPoint = "CredReadW")]
    private static extern bool CredRead(string target, uint type, uint reservedFlag, out IntPtr credentialPtr);

    [DllImport("Advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode, EntryPoint = "CredWriteW")]
    private static extern bool CredWrite(ref CREDENTIAL credential, uint flags);

    [DllImport("Advapi32.dll", SetLastError = true, CharSet = CharSet.Unicode, EntryPoint = "CredDeleteW")]
    private static extern bool CredDelete(string target, uint type, uint flags);

    [DllImport("Advapi32.dll")]
    private static extern void CredFree(IntPtr buffer);
}
