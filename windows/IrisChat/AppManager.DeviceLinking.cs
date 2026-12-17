using IrisChat.Bindings;

namespace IrisChat;

public sealed partial class AppManager
{
    private void TryRestorePersistedSession()
    {
        if (_state.account == null && !string.IsNullOrEmpty(_state.toast))
        {
            _deferredSecretStoreRestore = false;
            _persistedRestoreInFlight = false;
            BootstrapInFlight = false;
            Notify(nameof(BootstrapInFlight));
            ShowToast(_state.toast!);
            return;
        }

        WindowsCredentialStore.CredentialLoadResult<WindowsCredentialStore.StoredPendingDeviceLink> pendingResult;
        WindowsCredentialStore.CredentialLoadResult<WindowsCredentialStore.StoredAccountBundle> bundleResult;
        lock (_secretLock)
        {
            pendingResult = _pendingDeviceLinkSecretStore.LoadPendingDeviceLinkResult();
            bundleResult = _secretStore.LoadResult();
        }

        if (pendingResult.Status == WindowsCredentialStore.CredentialLoadStatus.Unavailable)
        {
            _deferredSecretStoreRestore = true;
            _persistedRestoreInFlight = false;
            BootstrapInFlight = true;
            Notify(nameof(BootstrapInFlight));
            return;
        }

        if (pendingResult.Status == WindowsCredentialStore.CredentialLoadStatus.Found
            && pendingResult.Value is { } pendingLink)
        {
            // If this pending link already completed and saved its bundle before a
            // crash prevented clearing the pending entry, clean up and restore the bundle.
            if (bundleResult.Status == WindowsCredentialStore.CredentialLoadStatus.Found
                && bundleResult.Value is { } existingBundle
                && existingBundle.DeviceNsec == pendingLink.DeviceNsec)
            {
                lock (_secretLock)
                {
                    _pendingDeviceLinkSecretStore.Clear();
                }
            }
            else
            {
                _deferredSecretStoreRestore = false;
                _persistedRestoreInFlight = true;
                BootstrapInFlight = true;
                Notify(nameof(BootstrapInFlight));
                var restored = DispatchToRust(new AppAction.RestorePendingDeviceLink(
                    pendingLink.DeviceNsec,
                    pendingLink.ApprovalBootstrapJson
                ), showToastOnFailure: false);
                if (!restored)
                {
                    _persistedRestoreInFlight = false;
                    BootstrapInFlight = false;
                    Notify(nameof(BootstrapInFlight));
                }
                return;
            }
        }

        if (bundleResult.Status == WindowsCredentialStore.CredentialLoadStatus.Unavailable)
        {
            _deferredSecretStoreRestore = true;
            _persistedRestoreInFlight = false;
            BootstrapInFlight = true;
            Notify(nameof(BootstrapInFlight));
            return;
        }

        if (bundleResult.Status != WindowsCredentialStore.CredentialLoadStatus.Found
            || bundleResult.Value is not { } bundle)
        {
            _deferredSecretStoreRestore = false;
            _persistedRestoreInFlight = false;
            BootstrapInFlight = false;
            Notify(nameof(BootstrapInFlight));
            return;
        }

        _deferredSecretStoreRestore = false;
        _persistedRestoreInFlight = true;
        BootstrapInFlight = true;
        Notify(nameof(BootstrapInFlight));
        var dispatched = DispatchToRust(new AppAction.RestoreAccountBundle(
            bundle.OwnerNsec,
            bundle.OwnerPubkeyHex,
            bundle.DeviceNsec
        ), showToastOnFailure: false);
        if (!dispatched)
        {
            _persistedRestoreInFlight = false;
            BootstrapInFlight = false;
            Notify(nameof(BootstrapInFlight));
        }
    }
}
