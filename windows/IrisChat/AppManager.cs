using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Runtime.CompilerServices;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Threading;
using IrisChat.Bindings;

namespace IrisChat;

/// Windows shell-side AppManager. Mirrors the iOS/macOS AppManager.swift
/// contract: build the Rust core, restore secure credentials, render Rust
/// state, dispatch actions, persist secret side effects.
public sealed partial class AppManager : INotifyPropertyChanged
{
    private const string CoreRestartToast = "Iris needs restart. Copy support bundle in Settings.";
    private const string DispatchFailureToast = "Action failed. Copy support bundle in Settings.";
    private const int MaxClientDebugLogDetailChars = 1000;
    private const int MaxClientDebugLogEntries = 50;
    private const uint RouteChatSnapshotLimit = 80;
    private static readonly TimeSpan ActiveChatSeenIdleLimit = TimeSpan.FromMinutes(5);
    private static readonly TimeSpan NavigationOverrideTtl = TimeSpan.FromSeconds(10);

    private sealed record PendingNavigationOverride(Screen[] Stack, DateTimeOffset ExpiresAt);
    private sealed record ClientDebugLogEntry(long TimestampSecs, string Category, string Detail);

    public event PropertyChangedEventHandler? PropertyChanged;

    private FfiApp _ffi;
    private readonly string _appVersion;
    private readonly bool _isIsolatedTestRun;
    private readonly Func<string, UserProfileSnapshot> _readUserProfile;
    private readonly WindowsCredentialStore _secretStore;
    private readonly WindowsCredentialStore _pendingDeviceLinkSecretStore;
    private readonly object _secretLock = new();
    private long _coreGeneration;
    private volatile bool _logoutPersistBlocked;
    private readonly IDesktopNotificationPoster _notifier;
    private readonly DesktopNotificationNavigation _notificationNavigation;
    private readonly HashtreeAttachmentCache _cache;
    private readonly string _dataDir;
    private FfiDesktopNearby? _nearby;
    private readonly Dispatcher _ui;
    private readonly object _toastLock = new();
    private readonly object _clientDebugLogLock = new();
    private readonly List<ClientDebugLogEntry> _clientDebugLog = new();
    private readonly HashSet<string> _pendingOutgoingFiles = new(StringComparer.OrdinalIgnoreCase);
    private readonly HashSet<string> _inFlightOutgoingFiles = new(StringComparer.OrdinalIgnoreCase);
    private string? _activeToast;
    private long _toastGeneration;
    private DateTimeOffset _lastUserActivityUtc = DateTimeOffset.UtcNow;

    private AppState _state;
    private DesktopNearbySnapshot _nearbySnapshot;
    private ulong _lastRevApplied;
    private bool _persistedRestoreInFlight;
    private bool _deferredSecretStoreRestore;
    private bool _automaticRevocationLogoutInFlight;
    private bool _deviceRemovalNoticePending;
    private PendingNavigationOverride? _pendingNavigationOverride;
    private string? _lastSyncedDeviceLabelsKey;

    public AppManager(string dataDir, IDesktopNotificationPoster? notifier = null, string? testSecretPath = null,
        Func<string, UserProfileSnapshot>? profileReader = null)
    {
        _dataDir = dataDir;
        _isIsolatedTestRun = testSecretPath is not null
            || !string.IsNullOrWhiteSpace(Environment.GetEnvironmentVariable("IRIS_UI_TEST_RUN_ID"));
        _secretStore = new WindowsCredentialStore(filePath: testSecretPath);
        _pendingDeviceLinkSecretStore = new WindowsCredentialStore(
            targetName: "to.iris.chat/pending-device-link",
            filePath: testSecretPath is null ? null : testSecretPath + ".pending-link"
        );
        _notifier = notifier ?? new SystemDesktopNotificationPoster();
        _notificationNavigation = new DesktopNotificationNavigation(dataDir);
        _cache = new HashtreeAttachmentCache(dataDir);
        _cache.SweepOutgoing();
        AudioMessagePlayback.SweepStaleTempDirectories();
        _ui = Application.Current.Dispatcher;

        _appVersion = typeof(AppManager).Assembly.GetName().Version?.ToString(3) ?? "0.1.0";
        _ffi = new FfiApp(dataDir, "", _appVersion);
        _readUserProfile = profileReader ?? (owner => _ffi.UserProfile(owner));
        _state = SafeState();
        Calls = new CallController(this);
        _lastRevApplied = _state.rev;
        _nearby = CreateNearbySafely();
        _updater = CreateUpdaterSafely();
        _updateView = SafeUpdateView();
        _nearbySnapshot = SafeNearbySnapshot();

        ListenForUpdatesSafely(generation: 0, revOffset: 0);
        if (!LogoutIfCurrentDeviceRevoked(_state))
        {
            TryRestorePersistedSession();
            SyncCurrentDeviceLabels(_state);
            SyncStartupAtLoginPreference();
        }
        StartDesktopUpdateChecks();
    }

    // ────────────────────────────── projection ────────────────────────────────

    public AppState State => _state;
    public CallController Calls { get; }
    internal void DispatchCall(AppAction action) => DispatchToRust(action);
    public bool BootstrapInFlight { get; private set; } = true;
    public string? ToastMessage => _activeToast;

    public Screen ActiveScreen =>
        _state.router.screenStack.LastOrDefault() ?? _state.router.defaultScreen;

    public bool CanNavigateBack => (_state.router.screenStack?.Length ?? 0) > 0;

    public AccountSnapshot? Account => _state.account;
    public DeviceRosterSnapshot? DeviceRoster => _state.deviceRoster;
    public ChatThreadSnapshot[] ChatList => _state.chatList ?? Array.Empty<ChatThreadSnapshot>();
    public CurrentChatSnapshot? CurrentChat => _state.currentChat;
    public GroupDetailsSnapshot? GroupDetails => _state.groupDetails;
    public PublicInviteSnapshot? PublicInvite => _state.publicInvite;
    public LinkDeviceSnapshot? LinkDevice => _state.linkDevice;
    public NetworkStatusSnapshot? NetworkStatus => _state.networkStatus;
    public PreferencesSnapshot Preferences => _state.preferences;
    public BusyState Busy => _state.busy;
    public DesktopNearbySnapshot NearbySnapshot => _nearbySnapshot;

    public HashtreeAttachmentCache AttachmentCache => _cache;
    internal long ChatOpenVersion { get; private set; }

    // ───────────────────────────── navigation ─────────────────────────────────

    public void NavigateBack()
    {
        var stack = _state.router.screenStack ?? Array.Empty<Screen>();
        if (stack.Length == 0) return;
        var next = stack.Take(stack.Length - 1).ToArray();
        NavigateOptimistically(next, new AppAction.UpdateScreenStack(next), showToastOnFailure: false);
    }

    public void Push(Screen screen)
    {
        var stack = Native.OptimisticPushScreenStack(
            _state.account != null,
            _state.router.screenStack ?? Array.Empty<Screen>(),
            screen
        );
        if (stack is null)
        {
            DispatchToRust(new AppAction.PushScreen(screen));
            return;
        }
        NavigateOptimistically(stack, new AppAction.PushScreen(screen));
    }

    public ChatThreadSnapshot[] MutualGroups(string ownerInput)
    {
        try
        {
            return _ffi.MutualGroups(ownerInput.Trim()).groups ?? Array.Empty<ChatThreadSnapshot>();
        }
        catch (Exception error)
        {
            LogFfiFailure("ffiapp.mutual_groups", error);
            return Array.Empty<ChatThreadSnapshot>();
        }
    }

    // ───────────────────────────── account ────────────────────────────────────

    public void CreateAccount(string name)
    {
        var t = name.Trim();
        DispatchToRust(new AppAction.CreateAccount(t));
    }

    public void RestoreSession(string ownerNsec)
    {
        var t = ownerNsec.Trim();
        if (string.IsNullOrEmpty(t)) return;
        DispatchToRust(new AppAction.RestoreSession(t));
    }

    public void UpdateProfileMetadata(string name, string? pictureUrl, string? about)
    {
        var t = name.Trim();
        if (string.IsNullOrEmpty(t)) return;
        var p = pictureUrl?.Trim();
        var a = about?.Trim();
        DispatchToRust(new AppAction.UpdateProfileMetadata(
            t,
            string.IsNullOrEmpty(p) ? null : p,
            string.IsNullOrEmpty(a) ? null : a));
    }

    public void UploadProfilePicture(string sourceFilePath)
    {
        try
        {
            var staged = _cache.StageOutgoing(sourceFilePath);
            TrackStagedOutgoing(DispatchToRust(new AppAction.UploadProfilePicture(staged.Path)), new[] { staged.Path });
        }
        catch
        {
            ShowToast("Image could not be opened");
        }
    }

    public void Logout()
    {
        ResetHistoryPaging();
        Calls.Update(null);
        AudioMessagePlayback.DisposeAll();
        _automaticRevocationLogoutInFlight = true;
        _logoutPersistBlocked = true;
        bool accountCleared;
        bool pendingCleared;
        lock (_secretLock)
        {
            accountCleared = _secretStore.Clear();
            pendingCleared = _pendingDeviceLinkSecretStore.Clear();
        }
        if (!accountCleared || !pendingCleared)
        {
            _logoutPersistBlocked = false;
            _automaticRevocationLogoutInFlight = false;
            _deviceRemovalNoticePending = false;
            ShowToast("Could not clear secret key.");
            return;
        }
        var nextGeneration = Interlocked.Increment(ref _coreGeneration);
        StopNearbySafely(showToastOnFailure: false);
        _notificationNavigation.ClearPending();
        _notifier.Clear();
        _cache.Invalidate();
        Chrome.Avatar.ClearImageCache();
        Chrome.MessageBubble.ClearImageCache();

        var previousFfi = _ffi;
        try { previousFfi.Dispatch(new AppAction.Logout()); } catch { }
        try { previousFfi.ShutdownAndWait(); }
        catch
        {
            try { previousFfi.Shutdown(); } catch { }
        }
        _pendingOutgoingFiles.Clear();
        _inFlightOutgoingFiles.Clear();
        _cache.SweepOutgoing();
        try { Directory.Delete(_dataDir, recursive: true); } catch { }
        Directory.CreateDirectory(_dataDir);
        _notificationNavigation.Invalidate();
        _lastSyncedDeviceLabelsKey = null;
        _deferredSecretStoreRestore = false;
        _persistedRestoreInFlight = false;
        BootstrapInFlight = false;
        Notify(nameof(BootstrapInFlight));

        var revOffset = _lastRevApplied + 1;
        _ffi = new FfiApp(_dataDir, "", _appVersion);
        _nearby = CreateNearbySafely();
        _nearbySnapshot = SafeNearbySnapshot();
        ListenForUpdatesSafely(nextGeneration, revOffset);
        _logoutPersistBlocked = false;

        var loggedOutState = SafeState() with { rev = revOffset };
        _ui.BeginInvoke(new Action(() => ApplySafely(new AppUpdate.FullState(loggedOutState), nextGeneration)));
    }

    public void Shutdown()
    {
        ResetHistoryPaging();
        Calls.Dispose();
        AudioMessagePlayback.DisposeAll();
        StopDesktopUpdateChecks();
        StopNearbySafely(showToastOnFailure: false);
        try { _ffi.ShutdownAndWait(); }
        catch
        {
            try { _ffi.Shutdown(); } catch { }
        }
        _pendingOutgoingFiles.Clear();
        _inFlightOutgoingFiles.Clear();
        _cache.SweepOutgoing();
    }

    public void AppForegrounded()
    {
        if (_deferredSecretStoreRestore && _state.account == null)
        {
            TryRestorePersistedSession();
        }
        DispatchToRust(new AppAction.AppForegrounded(), showToastOnFailure: false);
        StartDesktopUpdateChecks();
    }

    public void AppWindowActivated()
    {
        RecordUserActivity();
        AppForegrounded();
        Notify(nameof(CanMarkActiveChatSeen));
    }

    public void AppWindowDeactivated()
    {
        DispatchToRust(new AppAction.AppBackgrounded(), showToastOnFailure: false);
        Notify(nameof(CanMarkActiveChatSeen));
    }

    public void RecordUserActivity()
    {
        var now = DateTimeOffset.UtcNow;
        if (now - _lastUserActivityUtc < TimeSpan.FromMilliseconds(250)) return;
        var wasEligible = CanMarkActiveChatSeen;
        _lastUserActivityUtc = now;
        if (!wasEligible)
        {
            Notify(nameof(CanMarkActiveChatSeen));
        }
    }

    public bool CanMarkActiveChatSeen =>
        IsMainWindowForeground() &&
        DateTimeOffset.UtcNow - _lastUserActivityUtc <= ActiveChatSeenIdleLimit;

    private static bool IsMainWindowForeground()
    {
        var mainWindow = Application.Current?.MainWindow;
        return mainWindow is { IsVisible: true, IsActive: true } &&
               mainWindow.WindowState != WindowState.Minimized;
    }

    // ───────────────────────── linked devices ─────────────────────────────────

    public void StartLinkedDevice(string ownerInput)
    {
        DispatchToRust(new AppAction.StartLinkedDevice(ownerInput.Trim()));
    }

    public void AddAuthorizedDevice(string deviceInput)
    {
        var t = deviceInput.Trim();
        if (string.IsNullOrEmpty(t)) return;
        DispatchToRust(new AppAction.AddAuthorizedDevice(t));
    }

    public void AddAuthorizedDevice(string deviceInput, bool includeMessageHistory)
    {
        var t = deviceInput.Trim();
        if (string.IsNullOrEmpty(t)) return;
        DispatchToRust(new AppAction.AddAuthorizedDeviceWithHistory(t, includeMessageHistory));
    }

    public void RemoveAuthorizedDevice(string devicePubkeyHex)
    {
        var t = devicePubkeyHex.Trim();
        if (string.IsNullOrEmpty(t)) return;
        DispatchToRust(new AppAction.RemoveAuthorizedDevice(t));
    }

    public void AcknowledgeRevokedDevice() =>
        DispatchToRust(new AppAction.AcknowledgeRevokedDevice());

    // ───────────────────────────── chats ──────────────────────────────────────

    public void CreateChat(string peerInput)
    {
        var t = peerInput.Trim();
        if (string.IsNullOrEmpty(t)) return;
        DispatchToRust(new AppAction.CreateChat(t));
    }

    public void OpenChat(string chatId)
    {
        var trimmed = chatId.Trim();
        if (string.IsNullOrEmpty(trimmed)) return;
        ChatOpenVersion++;
        _notificationNavigation.ClearPending();
        NavigateOptimistically(
            new Screen[] { new Screen.Chat(trimmed) },
            new AppAction.OpenChat(trimmed)
        );
    }

    public void OpenNotification(string payload)
    {
        if (_notificationNavigation.Accept(payload)) TryOpenPendingNotification();
    }

    private void TryOpenPendingNotification()
    {
        if (_state.account?.authorizationState == DeviceAuthorizationState.Revoked) return;
        var chatId = _notificationNavigation.TakeForAccount(_state.account?.publicKeyHex,
            (_state.chatList ?? Array.Empty<ChatThreadSnapshot>()).Select(chat => chat.chatId));
        if (chatId != null) OpenChat(chatId);
    }

    public void RetryDirectChatCapability(string chatId)
    {
        var trimmed = chatId.Trim();
        if (string.IsNullOrEmpty(trimmed)) return;
        DispatchToRust(new AppAction.RetryDirectChatCapability(trimmed));
    }

    public void SendMessage(string chatId, string text)
    {
        var c = chatId.Trim();
        var t = text.Trim();
        if (string.IsNullOrEmpty(c) || string.IsNullOrEmpty(t)) return;
        DispatchToRust(new AppAction.SendMessage(c, t));
    }

    public void SendDisappearing(string chatId, string text, ulong expiresAtSecs) =>
        DispatchToRust(new AppAction.SendDisappearingMessage(chatId, text, expiresAtSecs));

    public void SetChatMessageTtl(string chatId, ulong? ttlSeconds) =>
        DispatchToRust(new AppAction.SetChatMessageTtl(chatId, ttlSeconds));

    public void SetChatMuted(string chatId, bool muted) =>
        DispatchToRust(new AppAction.SetChatMuted(chatId, muted));

    public void SetChatMentionNotifications(string chatId, bool enabled) =>
        DispatchToRust(new AppAction.SetChatMentionNotifications(chatId, enabled));

    public void SetChatMuteUntil(string chatId, ulong untilSecs) =>
        DispatchToRust(new AppAction.SetChatMuteUntil(chatId, untilSecs));

    public void SetContactDetails(string ownerPubkeyHex, string nickname, string note) =>
        DispatchToRust(new AppAction.SetContactDetails(ownerPubkeyHex.Trim(), nickname, note));

    public void SetChatPinned(string chatId, bool pinned) =>
        DispatchToRust(new AppAction.SetChatPinned(chatId, pinned));

    public void SetChatUnread(string chatId, bool unread) =>
        DispatchToRust(new AppAction.SetChatUnread(chatId, unread));

    public void ToggleReaction(string chatId, string messageId, string emoji) =>
        DispatchToRust(new AppAction.ToggleReaction(chatId, messageId, emoji));

    public void DeleteLocalMessage(string chatId, string messageId) =>
        DispatchToRust(new AppAction.DeleteLocalMessage(chatId, messageId));

    public void MarkMessagesSeen(string chatId, string[] messageIds) =>
        DispatchToRust(new AppAction.MarkMessagesSeen(chatId, messageIds));

    public void SendTyping(string chatId) =>
        DispatchToRust(new AppAction.SendTyping(chatId));

    public void StopTyping(string chatId) =>
        DispatchToRust(new AppAction.StopTyping(chatId));

    public void SendAttachments(string chatId, IList<string> sourceFilePaths, string caption)
    {
        var c = chatId.Trim();
        if (string.IsNullOrEmpty(c) || sourceFilePaths == null || sourceFilePaths.Count == 0) return;
        var stagedPaths = new List<string>();
        try
        {
            var staged = new List<OutgoingAttachment>(sourceFilePaths.Count);
            foreach (var p in sourceFilePaths)
            {
                var item = _cache.StageOutgoing(p);
                stagedPaths.Add(item.Path);
                staged.Add(new OutgoingAttachment(item.Path, item.Filename));
            }
            TrackStagedOutgoing(
                DispatchToRust(new AppAction.SendAttachments(c, staged.ToArray(), caption?.Trim() ?? string.Empty)),
                stagedPaths);
        }
        catch
        {
            _cache.RemoveOutgoing(stagedPaths);
            ShowToast("Attachment could not be opened");
        }
    }

    public Task<byte[]?> DownloadAttachmentAsync(MessageAttachmentSnapshot attachment) =>
        _cache.ResolveAttachmentAsync(attachment);

    public async Task<bool> OpenAttachmentAsync(MessageAttachmentSnapshot attachment)
    {
        var generation = _cache.Generation;
        var data = await DownloadAttachmentAsync(attachment);
        if (!_cache.IsCurrent(generation)) return false;
        if (data == null) { ShowToast("Attachment could not be opened"); return false; }
        try
        {
            var path = _cache.GetCachedAttachmentPath(attachment, data, generation);
            if (path == null) return false;
            if (!PlatformDocumentOpener.Open(path))
            {
                ShowToast("Attachment could not be opened");
                return false;
            }
            return true;
        }
        catch
        {
            ShowToast("Attachment could not be opened");
            return false;
        }
    }

    public Task<byte[]?> ResolveProfilePictureAsync(string nhash) =>
        _cache.ResolvePictureAsync(nhash);

    // ─────────────────────────── invites / groups ─────────────────────────────

    public void SetInviteOpenOnJoin(bool enabled) =>
        DispatchToRust(new AppAction.SetInviteOpenOnJoin(enabled));

    public void CreateGroupInvite(string groupId, uint? maxUses, ulong? expiresInSeconds) =>
        DispatchToRust(new AppAction.CreateGroupInvite(groupId, maxUses, expiresInSeconds));

    public void RevokeGroupInvite(string groupId, string inviteId) =>
        DispatchToRust(new AppAction.RevokeGroupInvite(groupId, inviteId));

    public void CreatePublicInvite() =>
        DispatchToRust(new AppAction.CreatePublicInvite());

    public void AcceptInvite(string inviteInput)
    {
        var t = inviteInput.Trim();
        if (string.IsNullOrEmpty(t)) return;
        DispatchToRust(new AppAction.AcceptInvite(t));
    }

    public void CreateGroup(string name, IList<string> memberInputs, string? sourcePicturePath = null)
    {
        var n = name.Trim();
        if (string.IsNullOrEmpty(n) || memberInputs == null || memberInputs.Count == 0) return;
        var members = memberInputs.Select(s => s.Trim()).Where(s => s.Length > 0).ToArray();
        if (!string.IsNullOrWhiteSpace(sourcePicturePath))
        {
            try
            {
                var staged = _cache.StageOutgoing(sourcePicturePath);
                TrackStagedOutgoing(
                    DispatchToRust(new AppAction.CreateGroupWithPicture(n, members, staged.Path, staged.Filename)),
                    new[] { staged.Path });
                return;
            }
            catch
            {
                ShowToast("Image could not be opened");
            }
        }
        DispatchToRust(new AppAction.CreateGroup(n, members));
    }

    public void UpdateGroupName(string groupId, string name) =>
        DispatchToRust(new AppAction.UpdateGroupName(groupId, name.Trim()));

    public void UpdateGroupAbout(string groupId, string? about)
    {
        var normalized = about?.Trim();
        DispatchToRust(new AppAction.UpdateGroupAbout(
            groupId,
            string.IsNullOrEmpty(normalized) ? null : normalized
        ));
    }

    public void UpdateGroupPicture(string groupId, string sourceFilePath)
    {
        try
        {
            var staged = _cache.StageOutgoing(sourceFilePath);
            TrackStagedOutgoing(
                DispatchToRust(new AppAction.UpdateGroupPicture(groupId, staged.Path, staged.Filename)),
                new[] { staged.Path });
        }
        catch
        {
            ShowToast("Image could not be opened");
        }
    }

    public void AddGroupMembers(string groupId, IList<string> memberInputs) =>
        DispatchToRust(new AppAction.AddGroupMembers(
            groupId,
            memberInputs.Select(s => s.Trim()).Where(s => s.Length > 0).ToArray()
        ));

    public void SetGroupAdmin(string groupId, string ownerPubkeyHex, bool isAdmin) =>
        DispatchToRust(new AppAction.SetGroupAdmin(groupId, ownerPubkeyHex, isAdmin));

    public void RemoveGroupMember(string groupId, string ownerPubkeyHex) =>
        DispatchToRust(new AppAction.RemoveGroupMember(groupId, ownerPubkeyHex));

    public void DeleteChat(string chatId) =>
        DispatchToRust(new AppAction.DeleteChat(chatId));

    // ─────────────────────────────── settings ─────────────────────────────────

    public void SetTypingIndicatorsEnabled(bool enabled) =>
        DispatchToRust(new AppAction.SetTypingIndicatorsEnabled(enabled));

    public void SetReadReceiptsEnabled(bool enabled) =>
        DispatchToRust(new AppAction.SetReadReceiptsEnabled(enabled));

    public void SetDesktopNotificationsEnabled(bool enabled) =>
        DispatchToRust(new AppAction.SetDesktopNotificationsEnabled(enabled));

    public void SetDesktopNotificationSoundEnabled(bool enabled) =>
        DispatchToRust(new AppAction.SetDesktopNotificationSoundEnabled(enabled));

    public void SetStartupAtLoginEnabled(bool enabled)
    {
        try
        {
            PlatformStartupAtLogin.SetEnabled(enabled);
            DispatchToRust(new AppAction.SetStartupAtLoginEnabled(enabled));
        }
        catch
        {
            ShowToast("Startup setting unavailable");
        }
    }

    private void SyncStartupAtLoginPreference()
    {
        if (_isIsolatedTestRun || !PlatformStartupAtLogin.IsSupported) return;
        try { PlatformStartupAtLogin.SetEnabled(_state.preferences.startupAtLoginEnabled); }
        catch { }
    }

    public void SetNearbyLanEnabled(bool enabled)
    {
        if (enabled)
        {
            if (_state.preferences.nearbyEnabled)
                StartNearbySafely(showToastOnFailure: true);
        }
        else
        {
            StopNearbySafely(showToastOnFailure: true);
        }

        DispatchToRust(new AppAction.SetNearbyLanEnabled(enabled));
    }

    public void SetNearbyEnabled(bool enabled)
    {
        if (!enabled)
            StopNearbySafely(showToastOnFailure: false);

        DispatchToRust(new AppAction.SetNearbyEnabled(enabled));
    }

    public void SetNearbyMailbagEnabled(bool enabled) =>
        DispatchToRust(new AppAction.SetNearbyMailbagEnabled(enabled));

    public void SetNearbyShowInChatList(bool enabled) =>
        DispatchToRust(new AppAction.SetNearbyShowInChatList(enabled));

    public void AddNostrRelay(string url) =>
        DispatchToRust(new AppAction.AddNostrRelay(url.Trim()));

    public void UpdateNostrRelay(string oldUrl, string newUrl) =>
        DispatchToRust(new AppAction.UpdateNostrRelay(oldUrl.Trim(), newUrl.Trim()));

    public void RemoveNostrRelay(string url) =>
        DispatchToRust(new AppAction.RemoveNostrRelay(url.Trim()));

    public void ResetNostrRelays() =>
        DispatchToRust(new AppAction.ResetNostrRelays());

    // ────────────────────── support / build metadata ─────────────────────────

    public string SupportBundleJson() => SafeSupportBundleJson();
    public string BuildSummary() => Native.BuildSummary();
    public string AppVersion() => BuildSummary().Split(' ', StringSplitOptions.RemoveEmptyEntries).FirstOrDefault() ?? "";
    public string RelaySetIdText() => Native.RelaySetId();
    public bool TrustedTestBuildEnabled() => Native.IsTrustedTestBuild();
    public string? ExportOwnerNsec() => _secretStore.Load()?.OwnerNsec;

    public void CopyToClipboard(string value)
    {
        PlatformClipboard.SetString(value);
        ShowToast("Copied");
    }

    // ───────────────────────────── plumbing ───────────────────────────────────

    private void Apply(AppUpdate update)
    {
        switch (update)
        {
            case AppUpdate.PersistAccountBundle p:
                PersistAccountBundleSynchronously(p);
                break;

            case AppUpdate.PersistPendingDeviceLink p:
                PersistPendingDeviceLinkSynchronously(p);
                break;

            case AppUpdate.ClearPendingDeviceLink:
                ClearPendingDeviceLinkSynchronously();
                break;
            case AppUpdate.SignerLoginSignEvent request:
                DispatchToRust(new AppAction.CancelSignerLogin(request.requestId));
                break;

            case AppUpdate.CallMedia frame:
                Calls.Receive(frame);
                break;
            case AppUpdate.GroupCallMedia:
                break;
            case AppUpdate.FullState f:
                // Updates queued before Logout must not revive calls or post
                // notifications while waiting for its logged-out acknowledgement.
                if (_automaticRevocationLogoutInFlight && f.v1.account != null) return;
                if (f.v1.rev <= _lastRevApplied) return;
                var prev = _state;
                var next = ReconcileHistory(prev, StateByReconcilingPendingNavigation(f.v1));
                _state = next;
                ReconcileOutgoingAttachments(prev, next);
                Calls.Update(next.account != null ? next.call : null);
                var isAppForeground = IsMainWindowForeground();
                if (ShouldPostIncomingCallNotification(prev, next, isAppForeground))
                {
                    try
                    {
                        _notifier.Post(
                            next.call!.peerName,
                            next.call.videoCapable ? "Incoming video call" : "Incoming voice call",
                            _notificationNavigation.Target(next.account!.publicKeyHex, next.call.chatId) with { Kind = "call" },
                            playSound: next.preferences.desktopNotificationSoundEnabled);
                    }
                    catch { }
                }
                _lastRevApplied = f.v1.rev;
                if (next.account == null)
                {
                    _automaticRevocationLogoutInFlight = false;
                }
                if (LogoutIfCurrentDeviceRevoked(next))
                {
                    NotifyAll();
                    break;
                }
                SettleBootstrapIfNeeded(next);
                SyncCurrentDeviceLabels(next);
                SyncNearbyPreference(prev, next);
                PostDesktopNotifications(prev, next);
                TryOpenPendingNotification();
                NotifyAll();
                if (next.account == null && _deviceRemovalNoticePending)
                {
                    _deviceRemovalNoticePending = false;
                    ShowToast("This device was removed. You’ve been logged out.");
                }
                else if (!string.IsNullOrEmpty(next.toast))
                {
                    ShowToast(next.toast!);
                }
                break;

            case AppUpdate.NearbyPublishedEvent:
                break;
            case AppUpdate.NearbyLanAdvertisementChanged:
                break;
            case AppUpdate.NearbyPeersChanged nearby:
                ApplyNearbySnapshot(nearby.snapshot);
                break;
        }
    }

    private bool LogoutIfCurrentDeviceRevoked(AppState next)
    {
        if (next.account?.authorizationState != DeviceAuthorizationState.Revoked ||
            _automaticRevocationLogoutInFlight)
        {
            return false;
        }

        _deviceRemovalNoticePending = true;
        Logout();
        return true;
    }

    private void SettleBootstrapIfNeeded(AppState next)
    {
        if (_deferredSecretStoreRestore)
        {
            BootstrapInFlight = true;
            return;
        }
        if (!_persistedRestoreInFlight)
        {
            BootstrapInFlight = false;
            return;
        }
        var restoredAccount = next.account != null;
        var finishedWithoutAccount = !next.busy.restoringSession
            && (next.linkDevice != null || !string.IsNullOrEmpty(next.toast));
        if (!restoredAccount && !finishedWithoutAccount)
        {
            BootstrapInFlight = true;
            return;
        }
        _persistedRestoreInFlight = false;
        BootstrapInFlight = false;
    }

    private void SyncCurrentDeviceLabels(AppState state)
    {
        var currentDevice = state.deviceRoster?.devices.FirstOrDefault(d => d.isCurrentDevice);
        var savedName = currentDevice?.deviceLabel?.Trim();
        var deviceLabel = string.IsNullOrWhiteSpace(savedName)
            || new[] { "linked device", "this device", "unnamed device" }.Contains(savedName.ToLowerInvariant())
            ? PlatformDeviceLabels.CurrentDeviceLabel
            : savedName;
        var clientLabel = PlatformDeviceLabels.CurrentClientLabel;
        var key = $"{deviceLabel}\u001F{clientLabel}";
        if (key == _lastSyncedDeviceLabelsKey) return;
        _lastSyncedDeviceLabelsKey = key;

        DispatchToRust(
            new AppAction.SetCurrentDeviceLabels(deviceLabel, clientLabel),
            showToastOnFailure: false
        );
    }

    private void ApplyNearbySnapshot(DesktopNearbySnapshot snapshot)
    {
        _nearbySnapshot = snapshot;
        Notify(nameof(NearbySnapshot));
    }

    // The Nearby service reports visibility only. Peers come from the core's
    // NearbyPeersChanged updates, so its empty peer list must not erase them.
    private void ApplyNearbyServiceSnapshot(DesktopNearbySnapshot snapshot)
    {
        ApplyNearbySnapshot(snapshot with
        {
            peers = snapshot.visible ? _nearbySnapshot.peers : Array.Empty<DesktopNearbyPeerSnapshot>(),
        });
    }

    private void SyncNearbyPreference(AppState old, AppState next)
    {
        var wasVisible = old.preferences.nearbyEnabled && old.preferences.nearbyLanEnabled;
        var shouldBeVisible = next.preferences.nearbyEnabled && next.preferences.nearbyLanEnabled;
        if (shouldBeVisible && !NearbySnapshot.visible)
            StartNearbySafely(showToastOnFailure: false);
        else if (!shouldBeVisible && (wasVisible || NearbySnapshot.visible))
            StopNearbySafely(showToastOnFailure: false);
    }

    private bool NavigateOptimistically(Screen[] stack, AppAction action, bool showToastOnFailure = true)
    {
        _pendingNavigationOverride = new PendingNavigationOverride(
            stack,
            DateTimeOffset.UtcNow.Add(NavigationOverrideTtl)
        );
        ApplyLocalScreenStack(stack);
        var dispatched = DispatchToRust(
            action,
            showToastOnFailure: showToastOnFailure,
            preservesPendingNavigation: true
        );
        if (!dispatched)
        {
            _pendingNavigationOverride = null;
        }
        return dispatched;
    }

    private AppState StateByReconcilingPendingNavigation(AppState next)
    {
        var pending = _pendingNavigationOverride;
        if (pending == null) return next;
        if (Native.PendingNavigationSettled(
                next.account != null,
                pending.Stack,
                next.router.screenStack ?? Array.Empty<Screen>(),
                DateTimeOffset.UtcNow >= pending.ExpiresAt))
        {
            _pendingNavigationOverride = null;
            return next;
        }
        return StateByApplyingLocalScreenStack(pending.Stack, next);
    }

    private void ApplyLocalScreenStack(Screen[] stack)
    {
        _state = StateByApplyingLocalScreenStack(stack, _state);
        UpdateHistoryScope();
        NotifyAll();
    }

    private AppState StateByApplyingLocalScreenStack(Screen[] stack, AppState baseState)
    {
        var active = stack.LastOrDefault() ?? baseState.router.defaultScreen;
        var currentChat = baseState.currentChat;
        var groupDetails = baseState.groupDetails;
        switch (active)
        {
            case Screen.Chat chat:
                if (currentChat?.chatId != chat.chatId)
                {
                    currentChat = SafeChatSnapshot(chat.chatId, RouteChatSnapshotLimit);
                }
                groupDetails = null;
                break;
            case Screen.DirectChatInfo info:
                if (currentChat?.chatId != info.chatId)
                {
                    currentChat = SafeChatSnapshot(info.chatId, RouteChatSnapshotLimit);
                }
                groupDetails = null;
                break;
            case Screen.GroupDetails details:
                if (groupDetails?.groupId != details.groupId) groupDetails = null;
                break;
            default:
                currentChat = null;
                groupDetails = null;
                break;
        }
        return baseState with
        {
            router = new Router(baseState.router.defaultScreen, stack),
            currentChat = currentChat,
            groupDetails = groupDetails
        };
    }

    private void ApplySafely(AppUpdate update, long generation)
    {
        if (Interlocked.Read(ref _coreGeneration) != generation)
        {
            return;
        }
        try
        {
            Apply(update);
        }
        catch (Exception error)
        {
            LogFfiFailure("ffi.update_callback.failed", error, update.GetType().Name);
            ShowToast(DispatchFailureToast);
        }
    }

    private void PersistAccountBundleSynchronously(AppUpdate.PersistAccountBundle p)
    {
        bool saved;
        lock (_secretLock)
        {
            if (_logoutPersistBlocked) return;
            saved = _secretStore.TrySave(new WindowsCredentialStore.StoredAccountBundle(
                p.ownerNsec,
                p.ownerPubkeyHex,
                p.deviceNsec
            ));
            if (saved)
            {
                _pendingDeviceLinkSecretStore.Clear();
            }
        }
        if (!saved)
        {
            _ui.BeginInvoke(new Action(() => ShowToast("Could not save sign-in credentials on this device.")));
        }
    }

    private void PersistPendingDeviceLinkSynchronously(AppUpdate.PersistPendingDeviceLink p)
    {
        lock (_secretLock)
        {
            if (_logoutPersistBlocked) return;
            _pendingDeviceLinkSecretStore.TrySavePendingDeviceLink(
                new WindowsCredentialStore.StoredPendingDeviceLink(
                    p.deviceNsec,
                    p.approvalBootstrapJson
                )
            );
        }
    }

    private void ClearPendingDeviceLinkSynchronously()
    {
        lock (_secretLock)
        {
            _pendingDeviceLinkSecretStore.Clear();
        }
    }

    private AppState SafeState()
    {
        try
        {
            return _ffi.State();
        }
        catch (Exception error)
        {
            LogFfiFailure("ffiapp.state", error);
            return FallbackState(CoreRestartToast);
        }
    }

    private FfiDesktopNearby? CreateNearbySafely()
    {
        try
        {
            return new FfiDesktopNearby(_ffi, new NearbyObserver(this));
        }
        catch (Exception error)
        {
            LogFfiFailure("desktop_nearby.new", error);
            return null;
        }
    }

    private DesktopNearbySnapshot SafeNearbySnapshot()
    {
        if (_nearby is null) return EmptyNearbySnapshot();
        try
        {
            return _nearby.Snapshot();
        }
        catch (Exception error)
        {
            LogFfiFailure("desktop_nearby.snapshot", error);
            return EmptyNearbySnapshot();
        }
    }

    private void ListenForUpdatesSafely(long generation, ulong revOffset)
    {
        try
        {
            _ffi.ListenForUpdates(new Reconciler(this, generation, revOffset));
        }
        catch (Exception error)
        {
            LogFfiFailure("ffiapp.listen_for_updates", error);
            ShowToast(CoreRestartToast);
        }
    }

    private CurrentChatSnapshot? SafeChatSnapshot(string chatId, uint limit)
    {
        try
        {
            return _ffi.ChatSnapshot(chatId, limit);
        }
        catch (Exception error)
        {
            LogFfiFailure("ffiapp.chat_snapshot", error);
            ShowToast(DispatchFailureToast);
            return null;
        }
    }

    private string SafeSupportBundleJson()
    {
        string rustJson;
        try
        {
            rustJson = _ffi.ExportSupportBundleJson();
        }
        catch (Exception error)
        {
            LogFfiFailure("ffiapp.export_support_bundle_json", error);
            rustJson = "{}";
        }
        return SupportBundleJsonWithClientLog(rustJson);
    }

    private bool StartNearbySafely(bool showToastOnFailure)
    {
        if (_nearby is null)
        {
            if (showToastOnFailure) ShowToast(DispatchFailureToast);
            return false;
        }
        try
        {
            _nearby.Start(LocalDeviceName());
            return true;
        }
        catch (Exception error)
        {
            LogFfiFailure("desktop_nearby.start", error);
            if (showToastOnFailure) ShowToast(DispatchFailureToast);
            return false;
        }
    }

    private bool StopNearbySafely(bool showToastOnFailure)
    {
        if (_nearby is null) return true;
        try
        {
            _nearby.Stop();
            return true;
        }
        catch (Exception error)
        {
            LogFfiFailure("desktop_nearby.stop", error);
            if (showToastOnFailure) ShowToast(DispatchFailureToast);
            return false;
        }
    }

    private void PostDesktopNotifications(AppState old, AppState next)
    {
        if (next.account == null) return;
        try { _notifier.ClearRead(_dataDir, next.account.publicKeyHex,
            next.chatList.Where(chat => chat.unreadCount == 0).Select(chat => chat.chatId).ToHashSet()); } catch { }
        if (old.account == null || old.account.publicKeyHex != next.account.publicKeyHex) return;

        var appForeground = IsMainWindowForeground();
        var openChatId = Native.RouterOpenChatId(next.router);

        var candidates = Native.DecidePendingNotifications(
            previousChats: old.chatList ?? Array.Empty<ChatThreadSnapshot>(),
            nextChats: next.chatList ?? Array.Empty<ChatThreadSnapshot>(),
            preferences: next.preferences,
            appForeground: appForeground,
            openChatId: openChatId
        );
        var playSound = next.preferences.desktopNotificationSoundEnabled;
        foreach (var candidate in candidates)
        {
            if (candidate.messageId != null && Native.ReadDesktopNotificationIndexes(dataDir: _dataDir,
                ownerPubkeyHex: next.account.publicKeyHex,
                messages: new[] { new DesktopNotificationMessage(candidate.chatId, candidate.messageId) }).Length > 0) continue;
            try { _notifier.Post(candidate.title, candidate.body,
                _notificationNavigation.Target(next.account.publicKeyHex, candidate.chatId) with { MessageId = candidate.messageId, Kind = "message" },
                playSound: playSound); } catch { }
        }
    }

    private void TrackStagedOutgoing(bool dispatched, IEnumerable<string> stagedPaths)
    {
        if (!dispatched)
        {
            _cache.RemoveOutgoing(stagedPaths);
            return;
        }
        foreach (var path in stagedPaths)
        {
            if (!string.IsNullOrWhiteSpace(path)) _pendingOutgoingFiles.Add(path);
        }
    }

    private void ReconcileOutgoingAttachments(AppState prev, AppState next)
    {
        if (next.busy.uploadingAttachment)
        {
            if (_pendingOutgoingFiles.Count > 0)
            {
                foreach (var path in _pendingOutgoingFiles) _inFlightOutgoingFiles.Add(path);
                _pendingOutgoingFiles.Clear();
            }
            return;
        }
        if (!prev.busy.uploadingAttachment) return;
        if (_inFlightOutgoingFiles.Count > 0)
        {
            _cache.RemoveOutgoing(_inFlightOutgoingFiles);
            _inFlightOutgoingFiles.Clear();
        }
        if (_pendingOutgoingFiles.Count == 0 && !next.busy.creatingGroup && !next.busy.updatingGroup)
        {
            _cache.SweepOutgoing();
        }
    }

    internal static bool IsChatMuted(AppState state, string chatId, ulong? nowSecs = null)
    {
        if (string.IsNullOrWhiteSpace(chatId)) return false;
        if (state.chatList != null && state.chatList.Any(chat =>
                string.Equals(chat.chatId, chatId, StringComparison.OrdinalIgnoreCase) && chat.isMuted))
        {
            return true;
        }
        var prefs = state.preferences;
        if (prefs.mutedChatIds != null && prefs.mutedChatIds.Contains(chatId, StringComparer.OrdinalIgnoreCase))
        {
            return true;
        }
        if (prefs.timedChatMutes != null && prefs.timedChatMutes.Length > 0)
        {
            var now = nowSecs ?? (ulong)Math.Max(0L, DateTimeOffset.UtcNow.ToUnixTimeSeconds());
            if (prefs.timedChatMutes.Any(mute =>
                    string.Equals(mute.chatId, chatId, StringComparison.OrdinalIgnoreCase) && mute.untilSecs > now))
            {
                return true;
            }
        }
        return false;
    }

    internal static bool ShouldPostIncomingCallNotification(AppState prev, AppState next, bool appForeground, ulong? nowSecs = null)
    {
        if (next.account == null || next.call?.phase != "incoming") return false;
        var isNewIncoming = prev.call?.callId != next.call.callId || prev.call.phase != "incoming";
        if (!isNewIncoming) return false;
        if (!next.preferences.desktopNotificationsEnabled) return false;
        if (appForeground) return false;
        if (IsChatMuted(next, next.call.chatId, nowSecs)) return false;
        return true;
    }

    private void NotifyAll()
    {
        Notify(nameof(State));
        Notify(nameof(ProfileRevision));
        Notify(nameof(BootstrapInFlight));
        Notify(nameof(ActiveScreen));
        Notify(nameof(CanNavigateBack));
        Notify(nameof(Account));
        Notify(nameof(DeviceRoster));
        Notify(nameof(ChatList));
        Notify(nameof(CurrentChat));
        Notify(nameof(GroupDetails));
        Notify(nameof(PublicInvite));
        Notify(nameof(NetworkStatus));
        Notify(nameof(Preferences));
        Notify(nameof(Busy));
    }

    private bool DispatchToRust(
        AppAction action,
        bool showToastOnFailure = true,
        bool preservesPendingNavigation = false
    )
    {
        if (BlocksRemovedGroupAction(action)) return false;
        if (!preservesPendingNavigation && ActionClearsPendingNavigation(action))
        {
            _pendingNavigationOverride = null;
        }
        try
        {
            _ffi.Dispatch(action);
            return true;
        }
        catch (Exception error)
        {
            LogFfiFailure("ffi.dispatch.failed", error, ActionLogName(action));
            if (showToastOnFailure)
            {
                ShowToast(DispatchFailureToast);
            }
            return false;
        }
    }

    private static bool ActionClearsPendingNavigation(AppAction action) =>
        action is AppAction.OpenChat ||
        action is AppAction.PushScreen ||
        action is AppAction.UpdateScreenStack ||
        action is AppAction.NavigateBack ||
        action is AppAction.CreateChat ||
        action is AppAction.CreateGroup ||
        action is AppAction.CreateGroupWithPicture ||
        action is AppAction.AcceptInvite ||
        action is AppAction.Logout ||
        action is AppAction.RestoreSession ||
        action is AppAction.RestoreAccountBundle ||
        action is AppAction.RestorePendingDeviceLink;

    private static string ActionLogName(AppAction action) =>
        action.GetType().Name;

    public void ShowToast(string text)
    {
        if (!_ui.CheckAccess())
        {
            _ui.BeginInvoke(new Action(() => ShowToast(text)));
            return;
        }
        long generation;
        lock (_toastLock)
        {
            _activeToast = text;
            generation = ++_toastGeneration;
        }
        Notify(nameof(ToastMessage));

        var timer = new DispatcherTimer(DispatcherPriority.Normal, _ui) { Interval = TimeSpan.FromSeconds(3) };
        timer.Tick += (_, _) =>
        {
            timer.Stop();
            bool cleared;
            lock (_toastLock)
            {
                cleared = _toastGeneration == generation;
                if (cleared) _activeToast = null;
            }
            if (cleared) Notify(nameof(ToastMessage));
        };
        timer.Start();
    }

    private void Notify([CallerMemberName] string? name = null) =>
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(name));

    private bool SetField<T>(ref T field, T value, [CallerMemberName] string? name = null)
    {
        if (EqualityComparer<T>.Default.Equals(field, value)) return false;
        field = value;
        Notify(name);
        return true;
    }

    private static AppState FallbackState(string? toast) => new(
        0, null,
        new Router(new Screen.Welcome(), Array.Empty<Screen>()),
        null,
        null,
        null,
        new BusyState(
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            null
        ),
        Array.Empty<ChatThreadSnapshot>(),
        Array.Empty<FollowedUserSearchResult>(),
        0,
        null,
        null,
        null,
        null,
        null,
        null,
        new MobilePushSyncSnapshot(
            null, null,
            Array.Empty<string>(), Array.Empty<MobilePushDelayedAuthor>(), Array.Empty<string>(),
            Array.Empty<string>(),
            Array.Empty<MobilePushSessionSnapshot>()
        ),
        new PreferencesSnapshot(
            voiceCallsEnabled: true, videoCallsEnabled: true,
            callQuality: "auto", callMaxBitrateBps: 2_000_000,
            sendTypingIndicators: true,
            sendReadReceipts: true,
            desktopNotificationsEnabled: true,
            desktopNotificationSoundEnabled: false,
            inviteAcceptanceNotificationsEnabled: true,
            startupAtLoginEnabled: true,
            nearbyEnabled: true,
            nearbyBluetoothEnabled: false,
            nearbyLanEnabled: false,
            nearbyShowInChatList: true,
            nearbyMailbagEnabled: true,
            nostrRelayUrls: new[]
            {
                "wss://relay.damus.io",
                "wss://nos.lol",
                "wss://relay.primal.net",
                "wss://relay.snort.social",
                "wss://temp.iris.to"
            },
            imageProxyEnabled: true,
            imageProxyFallbackEnabled: false,
            imageProxyUrl: "https://imgproxy.iris.to",
            imageProxyKeyHex: "f66233cb160ea07078ff28099bfa3e3e654bc10aa4a745e12176c433d79b8996",
            imageProxySaltHex: "5e608e60945dcd2a787e8465d76ba34149894765061d39287609fb9d776caa0c",
            mutedChatIds: Array.Empty<string>(),
            timedChatMutes: Array.Empty<ChatMuteDeadline>(),
            pinnedChatIds: Array.Empty<string>(),
            blockedOwnerPubkeys: Array.Empty<string>(),
            acceptedOwnerPubkeys: Array.Empty<string>(),
            debugLoggingEnabled: false,
            acceptUnknownDirectMessages: true,
            acceptSocialGraphDirectMessages: true,
            acceptOvermutedDirectMessages: false,
            mobilePushServerUrl: ""
        ),
        0, false,
        toast
    );

    private static DesktopNearbySnapshot EmptyNearbySnapshot() =>
        new(false, "Off", Array.Empty<DesktopNearbyPeerSnapshot>());

    private sealed class Reconciler : AppReconciler
    {
        private readonly AppManager _owner;
        private readonly long _generation;
        private readonly ulong _revOffset;

        public Reconciler(AppManager owner, long generation, ulong revOffset)
        {
            _owner = owner;
            _generation = generation;
            _revOffset = revOffset;
        }

        public void Reconcile(AppUpdate update)
        {
            if (Interlocked.Read(ref _owner._coreGeneration) != _generation)
            {
                return;
            }
            // Persist credentials synchronously on the FFI callback thread so an
            // abrupt exit before the WPF dispatcher drains cannot drop sign-in keys.
            switch (update)
            {
                case AppUpdate.PersistAccountBundle p:
                    _owner.PersistAccountBundleSynchronously(p);
                    return;
                case AppUpdate.PersistPendingDeviceLink p:
                    _owner.PersistPendingDeviceLinkSynchronously(p);
                    return;
                case AppUpdate.ClearPendingDeviceLink:
                    _owner.ClearPendingDeviceLinkSynchronously();
                    return;
                case AppUpdate.FullState f when _revOffset > 0:
                    update = new AppUpdate.FullState(f.v1 with { rev = f.v1.rev + _revOffset });
                    break;
            }
            _owner._ui.BeginInvoke(new Action(() => _owner.ApplySafely(update, _generation)));
        }
    }

    private sealed class NearbyObserver : DesktopNearbyObserver
    {
        private readonly AppManager _owner;
        public NearbyObserver(AppManager owner) { _owner = owner; }

        public void DesktopNearbyChanged(DesktopNearbySnapshot snapshot)
        {
            _owner._ui.BeginInvoke(new Action(() => _owner.ApplyNearbyServiceSnapshot(snapshot)));
        }
    }

    private static string LocalDeviceName()
    {
        var name = Environment.MachineName?.Trim();
        return string.IsNullOrEmpty(name) ? "Iris" : name;
    }
}
