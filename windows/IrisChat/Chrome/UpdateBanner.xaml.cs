using System.ComponentModel;
using System.Windows;
using System.Windows.Automation;
using System.Windows.Controls;
using System.Windows.Media;
using IrisChat.Bindings;

namespace IrisChat.Chrome;

public partial class UpdateBanner : UserControl
{
    private AppManager? _manager;
    private bool _suppressToggleDispatch;

    public UpdateBanner()
    {
        InitializeComponent();
        Loaded += OnLoaded;
        Unloaded += OnUnloaded;
    }

    private void OnLoaded(object sender, RoutedEventArgs e)
    {
        _manager = App.CurrentManager;
        _manager.PropertyChanged += OnManagerChanged;
        Refresh();
    }

    private void OnUnloaded(object sender, RoutedEventArgs e)
    {
        if (_manager != null) _manager.PropertyChanged -= OnManagerChanged;
        _manager = null;
    }

    private void OnManagerChanged(object? sender, PropertyChangedEventArgs e)
    {
        if (e.PropertyName is nameof(AppManager.UpdateView)
            or nameof(AppManager.AutoInstallUpdates)
            or nameof(AppManager.BootstrapInFlight))
        {
            Refresh();
        }
    }

    private void Refresh()
    {
        if (_manager == null) return;
        _suppressToggleDispatch = true;
        UpdateBannerAutoInstall.IsChecked = _manager.AutoInstallUpdates;
        _suppressToggleDispatch = false;
        Render(_manager.UpdateView, suppressed: _manager.BootstrapInFlight);
    }

    public void Render(DesktopUpdateView view, bool suppressed = false)
    {
        if (suppressed || !view.showBanner)
        {
            BannerRoot.Visibility = Visibility.Collapsed;
            return;
        }

        BannerRoot.Visibility = Visibility.Visible;
        UpdateBannerIcon.Text = view.step switch
        {
            DesktopUpdateStep.Failed => "\uE7BA",
            DesktopUpdateStep.Updated or DesktopUpdateStep.Downloaded => "\uE73E",
            DesktopUpdateStep.Verifying => "\uE730",
            _ => "\uE896",
        };
        UpdateBannerIcon.Foreground = (Brush)FindResource(
            view.step == DesktopUpdateStep.Failed ? "Danger" : "TextMuted");

        UpdateBannerStatus.Text = view.status;
        var tooltip = !string.IsNullOrWhiteSpace(view.detail) ? view.detail : view.diagnostic;
        UpdateBannerStatus.ToolTip = string.IsNullOrWhiteSpace(tooltip) ? null : tooltip;

        UpdateBannerDetail.Text = view.detail ?? string.Empty;
        UpdateBannerDetail.Visibility = string.IsNullOrWhiteSpace(view.detail)
            ? Visibility.Collapsed
            : Visibility.Visible;

        if (view.busy)
        {
            UpdateBannerProgress.Visibility = Visibility.Visible;
            UpdateBannerProgress.IsIndeterminate = view.progress is null;
            UpdateBannerProgress.Value = view.progress ?? 0;
            UpdateBannerAutoInstall.Visibility = Visibility.Collapsed;
            UpdateBannerSecondary.Visibility = Visibility.Collapsed;
            UpdateBannerPrimary.Visibility = Visibility.Collapsed;
            return;
        }

        UpdateBannerProgress.Visibility = Visibility.Collapsed;
        UpdateBannerAutoInstall.Visibility = view.step == DesktopUpdateStep.Available
            ? Visibility.Visible
            : Visibility.Collapsed;

        var secondary = view.secondaryActionLabel;
        UpdateBannerSecondary.Visibility = string.IsNullOrEmpty(secondary)
            ? Visibility.Collapsed
            : Visibility.Visible;
        UpdateBannerSecondaryText.Text = secondary ?? string.Empty;
        AutomationProperties.SetName(UpdateBannerSecondary, secondary ?? string.Empty);

        var primary = view.actionLabel;
        UpdateBannerPrimary.Visibility = string.IsNullOrEmpty(primary)
            ? Visibility.Collapsed
            : Visibility.Visible;
        UpdateBannerPrimaryText.Text = primary ?? string.Empty;
        AutomationProperties.SetName(UpdateBannerPrimary, primary ?? string.Empty);
    }

    private void OnAutoInstallChanged(object sender, RoutedEventArgs e)
    {
        if (_suppressToggleDispatch) return;
        App.CurrentManager.AutoInstallUpdates = UpdateBannerAutoInstall.IsChecked == true;
    }

    private void OnSecondaryClick(object sender, RoutedEventArgs e) =>
        App.CurrentManager.PerformSecondaryUpdateAction();

    private void OnPrimaryClick(object sender, RoutedEventArgs e) =>
        App.CurrentManager.PerformUpdateAction();
}
