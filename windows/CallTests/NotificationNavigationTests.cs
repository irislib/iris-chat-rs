using System;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Threading;
using IrisChat;
using IrisChat.Bindings;

internal static class NotificationNavigationTests
{
    internal static void Run(AppManager manager, string output, Program.RecordingNotifications notifications, Window window)
    {
        DesktopReadNotificationTests.Run();
        var directory = Path.Combine(output, "notification-routing");
        Directory.CreateDirectory(directory);
        var owner = new string('a', 64);
        var first = new string('b', 64);
        var second = "group:" + new string('c', 64);
        var router = new DesktopNotificationNavigation(directory);
        var firstPayload = DesktopNotificationNavigation.Encode(router.Target(owner, first));
        var secondPayload = DesktopNotificationNavigation.Encode(router.Target(owner, second));
        Check(router.Accept(firstPayload), "valid notification accepted");
        Check(router.TakeForAccount(null, Array.Empty<string>()) == null, "waits for session restoration");
        Check(router.TakeForAccount(owner, Array.Empty<string>()) == null, "waits for chat restoration");
        Check(router.TakeForAccount(owner, new[] { first, second }) == first, "opens original notification's chat");
        Check(router.TakeForAccount(owner, new[] { first }) == null, "one click navigates once");
        router.Accept(firstPayload); router.Accept(secondPayload);
        Check(router.TakeForAccount(owner, new[] { first, second }) == second, "latest deliberate click wins");
        var restarted = new DesktopNotificationNavigation(directory);
        Check(restarted.Accept(firstPayload) && restarted.TakeForAccount(owner, new[] { first }) == first,
            "cold-start activation survives a normal process restart");
        restarted.Accept(firstPayload);
        Check(restarted.TakeForAccount(new string('d', 64), new[] { first }) == null &&
              restarted.TakeForAccount(owner, new[] { first }) == null, "different account consumes stale activation");
        restarted.Accept(firstPayload); restarted.Invalidate();
        Check(!restarted.Accept(firstPayload) && !new DesktopNotificationNavigation(directory).Accept(firstPayload),
            "logout invalidates both queued and persisted old notifications");
        Check(!restarted.Accept("{}") && !restarted.Accept("not json") &&
              !restarted.Accept("{\"Owner\":null,\"Chat\":null,\"Session\":null}"), "malformed activation ignored");

        // Exercise the real AppManager method and its optimistic navigation,
        // backed by the actual Rust app, not a second routing implementation.
        manager.CreateAccount("Notification test");
        PumpUntil(() => manager.Account != null);
        const string peer = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
        manager.CreateChat(peer);
        PumpUntil(() => Array.Exists(manager.State.chatList, chat => chat.chatId == peer));
        var liveRouter = (DesktopNotificationNavigation)typeof(AppManager)
            .GetField("_notificationNavigation", BindingFlags.Instance | BindingFlags.NonPublic)!.GetValue(manager)!;
        var payload = DesktopNotificationNavigation.Encode(liveRouter.Target(manager.Account!.publicKeyHex, peer));
        manager.OpenNotification(payload);
        Check(Native.RouterOpenChatId(manager.State.router) == peer, "real AppManager opens matching notification chat");

        // Bug 4: ShowToast from a background thread marshals cleanly to the UI dispatcher.
        Task.Run(() => manager.ShowToast("Background toast")).GetAwaiter().GetResult();
        PumpUntil(() => manager.ToastMessage == "Background toast");

        // Bug 7: incoming call notifications respect desktopNotificationsEnabled, mute state, foreground, and sound preference.
        VerifyIncomingCallNotifications(manager, peer, notifications, window);

        var beforeLogout = manager.State;
        manager.Logout();
        var stale = beforeLogout with {
            rev = beforeLogout.rev + 1,
            toast = "Queued before logout",
            call = new CallSnapshot(false,150000,0,false,1200000,"stale-logout-call",peer,"Alex","incoming",true,true,false,true,false,0,null,null)
        };
        typeof(AppManager).GetMethod("Apply", BindingFlags.Instance | BindingFlags.NonPublic)!
            .Invoke(manager, new object[] { new AppUpdate.FullState(stale) });
        Check(manager.State.rev == beforeLogout.rev, "queued authorized snapshot cannot replace state while logout is pending");
        Check(manager.Calls.Call == null && manager.ToastMessage != stale.toast,
            "queued snapshot cannot revive a call or toast after logout");
        var logoutPending = typeof(AppManager).GetField("_automaticRevocationLogoutInFlight", BindingFlags.Instance | BindingFlags.NonPublic)!;
        Check((bool)logoutPending.GetValue(manager)!, "authorized snapshot cannot acknowledge logout");
        PumpUntil(() => manager.Account == null);
        Check(!(bool)logoutPending.GetValue(manager)!, "logged-out core snapshot acknowledges logout");
        Check(manager.Calls.Call == null, "logout acknowledgement keeps the call closed");
        var apply = typeof(AppManager).GetMethod("Apply", BindingFlags.Instance | BindingFlags.NonPublic)!;
        var revoked = beforeLogout with {
            rev = manager.State.rev + 1,
            account = beforeLogout.account! with { authorizationState = DeviceAuthorizationState.Revoked },
            toast = null,
            call = null
        };
        var staleFile = Path.Combine(output, "data", "revoked-data.txt");
        File.WriteAllText(staleFile, "private fixture data");
        File.WriteAllText(Path.Combine(output, "secret.json"), "private fixture secret");
        apply.Invoke(manager, new object[] { new AppUpdate.FullState(revoked) });
        Check(!File.Exists(staleFile), "revocation runs normal local file cleanup");
        Check(!File.Exists(Path.Combine(output, "secret.json")), "revocation clears the stored secret");
        apply.Invoke(manager, new object[] { new AppUpdate.FullState(revoked with { rev = revoked.rev + 1, account = null }) });
        Check(manager.Account == null && manager.ToastMessage == "This device was removed. You’ve been logged out.",
            "revocation explains logout after the core confirms the account is gone");
        var credPath = Path.Combine(output, "cred-validation.json");
        var credStore = new WindowsCredentialStore(filePath: credPath);
        File.WriteAllText(credPath, "{\"OwnerNsec\":null,\"OwnerPubkeyHex\":\"\",\"DeviceNsec\":\"\"}");
        Check(credStore.LoadResult().Status == WindowsCredentialStore.CredentialLoadStatus.Missing,
            "blank credential fields must not be treated as a valid stored bundle");
        Check(credStore.TrySave(new WindowsCredentialStore.StoredAccountBundle(null, owner, "nsec1device")),
            "credential store saves valid bundle");
        Check(credStore.LoadResult().Status == WindowsCredentialStore.CredentialLoadStatus.Found,
            "credential store loads valid bundle");
        manager.CreateAccount("After logout");
        PumpUntil(() => manager.Account != null);
        Check(manager.Account != null, "fresh core after logout accepts a subsequent account creation");
        Console.WriteLine("PASS: Windows device removal clears local data and explains logout");
        Console.WriteLine("PASS: Windows notification warm/cold routing, pending auth, exact target, stale-account/logout safeguards");
    }

    private static void VerifyIncomingCallNotifications(
        AppManager manager,
        string peer,
        Program.RecordingNotifications notifications,
        Window window)
    {
        var baseState = manager.State;
        var basePrefs = baseState.preferences with
        {
            desktopNotificationsEnabled = true,
            desktopNotificationSoundEnabled = false,
            mutedChatIds = Array.Empty<string>(),
            timedChatMutes = Array.Empty<ChatMuteDeadline>(),
        };
        var unmutedChats = baseState.chatList.Select(c => c with { isMuted = false }).ToArray();
        var prev = baseState with { call = null, preferences = basePrefs, chatList = unmutedChats };
        var incoming = new CallSnapshot(false, 150000, 0, false, 1200000, "notify-call-1", peer, "Alex", "incoming", true, true, false, true, false, 0, null, null);
        var enabled = prev with { call = incoming };

        Check(AppManager.ShouldPostIncomingCallNotification(prev, enabled, appForeground: false, nowSecs: 1000),
            "Background unmuted call with notifications enabled posts");
        Check(!AppManager.ShouldPostIncomingCallNotification(prev, enabled, appForeground: true, nowSecs: 1000),
            "Foreground app suppresses incoming call desktop toast");
        Check(!AppManager.ShouldPostIncomingCallNotification(prev, enabled with { preferences = basePrefs with { desktopNotificationsEnabled = false } }, appForeground: false, nowSecs: 1000),
            "Disabled desktop notifications suppress incoming call toast");
        Check(!AppManager.ShouldPostIncomingCallNotification(prev, enabled with { chatList = unmutedChats.Select(c => c.chatId == peer ? c with { isMuted = true } : c).ToArray() }, appForeground: false, nowSecs: 1000),
            "Muted chatList entry suppresses incoming call toast");
        Check(!AppManager.ShouldPostIncomingCallNotification(prev, enabled with { preferences = basePrefs with { mutedChatIds = new[] { peer } } }, appForeground: false, nowSecs: 1000),
            "mutedChatIds suppresses incoming call toast");
        Check(!AppManager.ShouldPostIncomingCallNotification(prev, enabled with { preferences = basePrefs with { timedChatMutes = new[] { new ChatMuteDeadline(peer, 2000) } } }, appForeground: false, nowSecs: 1000),
            "Active timed mute suppresses incoming call toast");
        Check(AppManager.ShouldPostIncomingCallNotification(prev, enabled with { preferences = basePrefs with { timedChatMutes = new[] { new ChatMuteDeadline(peer, 500) } } }, appForeground: false, nowSecs: 1000),
            "Expired timed mute allows incoming call toast");

        var apply = typeof(AppManager).GetMethod("Apply", BindingFlags.Instance | BindingFlags.NonPublic)!;
        var rev = manager.State.rev;
        var mainWindow = Application.Current?.MainWindow;
        var wasVisible = window.IsVisible;
        var mainWasVisible = mainWindow is { IsVisible: true };
        window.Hide();
        if (mainWindow != null && !ReferenceEquals(mainWindow, window)) mainWindow.Hide();
        try
        {
            notifications.Clear();
            apply.Invoke(manager, new object[] { new AppUpdate.FullState(prev with {
                rev = ++rev,
                preferences = basePrefs with { desktopNotificationsEnabled = false },
                call = incoming with { callId = "call-disabled" },
            }) });
            Check(notifications.Posted.Count == 0, "Disabled preference posts zero call notifications via Apply");

            apply.Invoke(manager, new object[] { new AppUpdate.FullState(prev with {
                rev = ++rev,
                preferences = basePrefs with { mutedChatIds = new[] { peer } },
                call = incoming with { callId = "call-muted" },
            }) });
            Check(notifications.Posted.Count == 0, "Muted chat posts zero call notifications via Apply");

            apply.Invoke(manager, new object[] { new AppUpdate.FullState(prev with {
                rev = ++rev,
                preferences = basePrefs with { desktopNotificationSoundEnabled = false },
                call = incoming with { callId = "call-silent" },
            }) });
            Check(notifications.Posted.Count == 1 && !notifications.Posted[0].PlaySound && notifications.Posted[0].Target.Kind == "call",
                "Silent sound preference propagates playSound=false to call notification");

            apply.Invoke(manager, new object[] { new AppUpdate.FullState(prev with {
                rev = ++rev,
                preferences = basePrefs with { desktopNotificationSoundEnabled = true },
                call = incoming with { callId = "call-audible" },
            }) });
            Check(notifications.Posted.Count == 2 && notifications.Posted[1].PlaySound,
                "Audible sound preference propagates playSound=true to call notification");

            apply.Invoke(manager, new object[] { new AppUpdate.FullState(baseState with { rev = ++rev, call = null }) });
            manager.Calls.Update(null);
            notifications.Clear();
        }
        finally
        {
            if (mainWindow != null && !ReferenceEquals(mainWindow, window) && mainWasVisible) mainWindow.Show();
            if (wasVisible) window.Show();
        }
    }

    private static void PumpUntil(Func<bool> ready)
    {
        var end = DateTime.UtcNow.AddSeconds(10);
        while (!ready())
        {
            if (DateTime.UtcNow > end) throw new Exception("Notification routing fixture timed out");
            var frame = new DispatcherFrame();
            Dispatcher.CurrentDispatcher.BeginInvoke(DispatcherPriority.Background, new Action(() => frame.Continue = false));
            Dispatcher.PushFrame(frame);
            Thread.Sleep(5);
        }
    }
    private static void Check(bool condition, string message)
    { if (!condition) throw new Exception(message); }
}
