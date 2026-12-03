using System;
using System.IO;
using System.Linq;
using System.Windows;
using System.Windows.Controls;
using IrisChat;
using IrisChat.Bindings;
using IrisChat.Chrome;
using IrisChat.Views;

// The Rust core runs the update and words each step (core/src/desktop_update).
// These checks show that the top banner and Updates page render every view it sends.
internal static class UpdateChecks
{
    private const string Tag = "v2026.11.17";
    private const string InstallerPath = @"C:\Temp\iris-chat-setup.exe";

    internal static void Run(Window window, AppManager manager, string output)
    {
        Environment.SetEnvironmentVariable("IRIS_UPDATE_SKIP_OPEN", "1");
        var banner = new UpdateBanner();
        var settings = new SettingsView();
        var host = new Grid();
        host.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto });
        host.RowDefinitions.Add(new RowDefinition { Height = new GridLength(1, GridUnitType.Star) });
        Grid.SetRow(banner, 0);
        Grid.SetRow(settings, 1);
        host.Children.Add(banner);
        host.Children.Add(settings);

        Program.Show(window, host);
        var updates = Program.Descendants<ListBoxItem>(settings).Single(item => (item.Tag as string) == "Updates");
        updates.IsSelected = true; Program.Pump();
        var status = (TextBlock)settings.FindName("UpdateStatusText");
        var detail = (TextBlock)settings.FindName("UpdateDetailText");
        var progress = (ProgressBar)settings.FindName("UpdateProgress");
        var action = (Button)settings.FindName("InstallUpdateButton");
        var actionText = (TextBlock)settings.FindName("InstallUpdateButtonText");
        var secondary = (Button)settings.FindName("SecondaryUpdateButton");
        var secondaryText = (TextBlock)settings.FindName("SecondaryUpdateButtonText");
        var check = (Button)settings.FindName("CheckUpdatesButton");

        var bannerStatus = (TextBlock)banner.FindName("UpdateBannerStatus");
        var bannerDetail = (TextBlock)banner.FindName("UpdateBannerDetail");
        var bannerProgress = (ProgressBar)banner.FindName("UpdateBannerProgress");
        var bannerPrimary = (Button)banner.FindName("UpdateBannerPrimary");
        var bannerPrimaryText = (TextBlock)banner.FindName("UpdateBannerPrimaryText");
        var bannerSecondary = (Button)banner.FindName("UpdateBannerSecondary");
        var bannerSecondaryText = (TextBlock)banner.FindName("UpdateBannerSecondaryText");
        var bannerAutoInstall = (CheckBox)banner.FindName("UpdateBannerAutoInstall");

        RealFailureShowsRetry(manager, status, detail, action, actionText, secondary, secondaryText);

        var steps = new (string Name, DesktopUpdateStage Stage, string? DownloadPath, string? ExpectedSecondary)[]
        {
            ("available", new DesktopUpdateStage.Available(Tag), null, null),
            ("fetching", new DesktopUpdateStage.Fetching(Tag), null, null),
            ("downloading", new DesktopUpdateStage.Downloading(Tag, 12_400_000UL, 36_200_000UL), null, null),
            ("verifying", new DesktopUpdateStage.Verifying(Tag), null, null),
            ("opening-installer", new DesktopUpdateStage.Restarting(Tag, InstallerPath), InstallerPath, null),
            ("updated", new DesktopUpdateStage.Updated(Tag), null, null),
            ("failed-download-stalled", Failed(DesktopUpdateFailure.DownloadStalled, null), null, "Download page"),
            ("failed-did-not-close", Failed(DesktopUpdateFailure.DidNotClose, null), InstallerPath, "Open installer"),
            ("failed-installer", Failed(DesktopUpdateFailure.InstallerDidNotStart, "The operation was canceled by the user."), InstallerPath, "Open installer"),
            ("failed-did-not-finish", Failed(DesktopUpdateFailure.DidNotFinish, "v2026.11.13.6"), null, "Download page"),
        };
        foreach (var light in new[] { true, false })
        {
            Program.SetPalette(light); Program.Pump();
            var theme = light ? "light" : "dark";
            foreach (var (name, stage, downloadPath, expectedSecondary) in steps)
            {
                var view = Native.DesktopUpdateView(new DesktopUpdateSnapshot(stage, 1_794_900_000UL, null, downloadPath));
                manager.ApplyUpdateView(view);
                Program.Pump();
                if (name == "downloading")
                {
                    Program.Check(view.status == "Downloading v2026.11.17… 34%", $"downloading percentage: {view.status}");
                    Program.Check(view.detail == "12 MB of 36 MB", $"downloading MB detail: {view.detail}");
                }
                Program.Check(status.Text == view.status && !string.IsNullOrEmpty(status.Text), $"{name}: settings status shown");
                Program.Check(detail.Text == (view.detail ?? ""), $"{name}: settings detail shown");
                Program.Check(bannerStatus.IsVisible && bannerStatus.Text == view.status, $"{name}: banner status shown");
                Program.Check(bannerDetail.Text == (view.detail ?? ""), $"{name}: banner detail shown");
                if (view.busy)
                {
                    Program.Check(progress.IsVisible && bannerProgress.IsVisible, $"{name}: progress shown while busy");
                    Program.Check(progress.IsIndeterminate == (view.progress is null), $"{name}: settings bar matches known size");
                    Program.Check(bannerProgress.IsIndeterminate == (view.progress is null), $"{name}: banner bar matches known size");
                    Program.Check(!action.IsVisible && !secondary.IsVisible && !check.IsEnabled, $"{name}: settings buttons wait while busy");
                    Program.Check(!bannerPrimary.IsVisible && !bannerSecondary.IsVisible, $"{name}: banner buttons wait while busy");
                }
                else
                {
                    Program.Check(!progress.IsVisible && !bannerProgress.IsVisible, $"{name}: no progress when idle");
                    Program.Check(bannerAutoInstall.IsVisible == (view.step == DesktopUpdateStep.Available), $"{name}: auto-install toggle only on Available");
                    if (view.actionLabel is not null)
                    {
                        Program.Check(action.IsVisible && actionText.Text == view.actionLabel, $"{name}: settings {view.actionLabel} offered");
                        Program.Check(bannerPrimary.IsVisible && bannerPrimaryText.Text == view.actionLabel, $"{name}: banner {view.actionLabel} offered");
                    }
                    else
                    {
                        Program.Check(!action.IsVisible && !bannerPrimary.IsVisible, $"{name}: no primary action");
                    }
                    if (expectedSecondary is not null)
                    {
                        Program.Check(secondary.IsVisible && secondaryText.Text == expectedSecondary, $"{name}: settings {expectedSecondary} offered");
                        Program.Check(bannerSecondary.IsVisible && bannerSecondaryText.Text == expectedSecondary, $"{name}: banner {expectedSecondary} offered");
                    }
                    else
                    {
                        Program.Check(!secondary.IsVisible && !bannerSecondary.IsVisible, $"{name}: no secondary action");
                    }
                }
                if (name.StartsWith("failed", StringComparison.Ordinal))
                {
                    Program.Check(actionText.Text == "Retry" && bannerPrimaryText.Text == "Retry", $"{name}: Retry offered");
                }
                Contrast.CheckTree(window, $"{theme} update {name}");
                Program.Save(window, Path.Combine(output, $"{theme}-update-{name}.png"));
            }
        }
        manager.ApplyUpdateView(Native.DesktopUpdateView(
            new DesktopUpdateSnapshot(new DesktopUpdateStage.UpToDate(null), 1_794_900_000UL, null, null)));
        Program.Pump();
        Program.Check(!bannerStatus.IsVisible, "banner hides when UpToDate");
        manager.ApplyUpdateView(Native.DesktopUpdateView(
            new DesktopUpdateSnapshot(new DesktopUpdateStage.Idle(), null, null, null)));
        Program.Pump();

        Program.Check(Application.Current.Windows.Cast<Window>().Contains(window),
            "Opening the installer is skipped in tests and leaves the app open");
        Console.WriteLine($"PASS: update banner and settings page show {steps.Length} steps and failures with progress, Retry, and fallback");
    }

    // A missing release file makes the real core fail; the page says so and
    // offers Retry plus Download page instead of re-enabling a silent button.
    private static void RealFailureShowsRetry(AppManager manager, TextBlock status, TextBlock detail,
        Button action, TextBlock actionText, Button secondary, TextBlock secondaryText)
    {
        var missing = new Uri(Path.Combine(Path.GetTempPath(), "iris-missing-" + Guid.NewGuid().ToString("N"), "release.json"));
        Environment.SetEnvironmentVariable("IRIS_UPDATE_MANIFEST_URL", missing.AbsoluteUri);
        try
        {
            manager.CheckForUpdates();
            Program.PumpUntil(() => manager.UpdateView.step == DesktopUpdateStep.Failed);
            Program.Pump();
            Program.Check(status.Text == "Couldn’t check for updates", "check failure is named");
            Program.Check(detail.Text == "Check your connection and try again.", "check failure says what to do");
            Program.Check(action.IsVisible && actionText.Text == "Retry", "check failure offers Retry");
            Program.Check(secondary.IsVisible && secondaryText.Text == "Download page", "check failure offers Download page");
            Console.WriteLine("PASS: a failed update check from the core is shown with Retry and Download page");
        }
        finally
        {
            Environment.SetEnvironmentVariable("IRIS_UPDATE_MANIFEST_URL", null);
        }
    }

    private static DesktopUpdateStage Failed(DesktopUpdateFailure failure, string? context) =>
        new DesktopUpdateStage.Failed(Tag, failure, context);
}
