using System;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Windows;
using Microsoft.Win32;

namespace IrisChat;

public static class PlatformClipboard
{
    public static string? GetString()
    {
        try { return Clipboard.ContainsText() ? Clipboard.GetText() : null; }
        catch { return null; }
    }

    public static void SetString(string value)
    {
        try { Clipboard.SetText(value ?? string.Empty); } catch { }
    }
}

public static class PlatformDocumentOpener
{
    private static readonly System.Collections.Generic.HashSet<string> DangerousOpenExtensions =
        new(StringComparer.OrdinalIgnoreCase)
        {
            ".exe", ".bat", ".cmd", ".com", ".pif", ".scr", ".msi", ".msp", ".mst",
            ".lnk", ".url", ".vbs", ".vbe", ".js", ".jse", ".wsf", ".wsh", ".ps1",
            ".psm1", ".psd1", ".hta", ".reg", ".inf", ".cpl", ".msc", ".jar",
            ".appref-ms", ".iso", ".img", ".vhd", ".vhdx", ".chm", ".scf", ".shs",
            ".application", ".gadget", ".dll", ".ocx", ".terminal", ".command",
        };

    public static bool Open(string path)
    {
        try
        {
            var fullPath = Path.GetFullPath(path);
            var ext = Path.GetExtension(fullPath);
            if (!string.IsNullOrEmpty(ext) && DangerousOpenExtensions.Contains(ext))
            {
                // Never directly execute received executable/script/shortcut files;
                // reveal them in File Explorer so the user decides explicitly.
                Process.Start(new ProcessStartInfo
                {
                    FileName = "explorer.exe",
                    Arguments = $"/select,\"{fullPath.Replace("\"", string.Empty)}\"",
                    UseShellExecute = false,
                });
                return true;
            }
            Process.Start(new ProcessStartInfo
            {
                FileName = fullPath,
                UseShellExecute = true,
            });
            return true;
        }
        catch
        {
            return false;
        }
    }

    public static bool OpenUrl(string url)
    {
        try
        {
            Process.Start(new ProcessStartInfo { FileName = url, UseShellExecute = true });
            return true;
        }
        catch
        {
            return false;
        }
    }
}

public static class PlatformFilePicker
{
    public const string MediaFilter = "Photos and videos|*.jpg;*.jpeg;*.png;*.gif;*.webp;*.bmp;*.heic;*.heif;*.avif;*.tif;*.tiff;*.mp4;*.m4v;*.mov;*.webm;*.mkv;*.avi;*.mpeg;*.mpg;*.3gp";

    public static string[]? PickFiles(string title, bool multiselect = false, string? filter = null)
    {
        var dialog = new OpenFileDialog
        {
            Title = title,
            Multiselect = multiselect,
            Filter = filter ?? "All files (*.*)|*.*",
        };
        return dialog.ShowDialog() == true ? dialog.FileNames : null;
    }

    public static string? PickImage(string title)
    {
        var files = PickFiles(
            title,
            multiselect: false,
            filter: "Images (*.png;*.jpg;*.jpeg;*.gif;*.webp;*.bmp)|*.png;*.jpg;*.jpeg;*.gif;*.webp;*.bmp|All files (*.*)|*.*"
        );
        return files?.FirstOrDefault();
    }

    public static string? SaveFile(string title, string suggestedName, string filter)
    {
        var dialog = new SaveFileDialog
        {
            Title = title,
            FileName = suggestedName,
            Filter = filter,
        };
        return dialog.ShowDialog() == true ? dialog.FileName : null;
    }
}

public static class PlatformDeviceLabels
{
    public static string CurrentDeviceLabel
    {
        get
        {
            var name = Environment.MachineName?.Trim();
            var device = string.IsNullOrEmpty(name) ? "Windows PC" : name!;
            var os = RuntimeInformation.OSDescription.Trim();
            return string.IsNullOrEmpty(os) ? device : $"{device} - {os}";
        }
    }

    public static string CurrentClientLabel => "Iris Chat Windows";
}

public static class PlatformStartupAtLogin
{
    private const string RunKey = @"Software\Microsoft\Windows\CurrentVersion\Run";
    private const string ValueName = "IrisChat";
    public const string BackgroundLaunchArgument = "--background";

    public static bool IsSupported => true;

    public static bool IsEnabled
    {
        get
        {
            try
            {
                using var key = Registry.CurrentUser.OpenSubKey(RunKey, writable: false);
                return key?.GetValue(ValueName) is string s && s.Length > 0;
            }
            catch { return false; }
        }
    }

    public static void SetEnabled(bool enabled)
    {
        using var key = Registry.CurrentUser.CreateSubKey(RunKey, writable: true)
            ?? throw new InvalidOperationException("Could not open Run key");
        if (enabled)
        {
            var exePath = Process.GetCurrentProcess().MainModule?.FileName;
            if (string.IsNullOrEmpty(exePath))
            {
                throw new InvalidOperationException("Cannot resolve current executable path");
            }
            key.SetValue(ValueName, $"\"{exePath}\" {BackgroundLaunchArgument}", RegistryValueKind.String);
        }
        else
        {
            key.DeleteValue(ValueName, throwOnMissingValue: false);
        }
    }
}

public interface IDesktopNotificationPoster
{
    void Post(string title, string body, DesktopNotificationTarget target);
    void Post(string title, string body, DesktopNotificationTarget target, bool playSound) => Post(title, body, target);
    void Clear();
    void ClearRead(string dataDir, string owner, System.Collections.Generic.IReadOnlySet<string> fullyReadChats) { }
}
