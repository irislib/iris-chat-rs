using System;
using System.Collections.Generic;
using System.Linq;
using System.Reflection;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Documents;
using System.Windows.Media;
using System.Windows.Threading;
using IrisChat;
using IrisChat.Bindings;
using IrisChat.Chrome;
using IrisChat.Views;

internal static class MessageActionsTests
{
    public static void Run(Window window)
    {
        var composer = new ComposerBar();
        window.Content = composer;
        var input = (TextBox)composer.FindName("Input");
        var send = (Button)composer.FindName("SendButton");
        input.Text = "Unsent draft";
        composer.AddAttachments(new[] { "draft.txt" });
        string? savedId = null;
        string? savedBody = null;
        composer.EditSubmitted += (id, body) => { savedId = id; savedBody = body; };
        composer.BeginEdit("original", "Before");
        Check(input.Text == "Before" && composer.EditingMessageId == "original", "Edit loads original text");
        Check(!((Button)composer.FindName("AttachButton")).IsEnabled, "Editing disables attachments");
        composer.AddAttachments(new[] { "not-an-edit.txt" });
        Check(composer.StagedFilePaths.SequenceEqual(new[] { "draft.txt" }), "Editing preserves the draft's attachments");
        input.Text = "   ";
        send.RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
        Check(savedId == null && composer.EditingMessageId == "original", "Blank edits remain in composer");
        input.Text = "After";
        send.RaiseEvent(new RoutedEventArgs(Button.ClickEvent));
        Check(savedId == "original" && savedBody == "After", "Save submits the edit target and new text");
        Check(input.Text == "Unsent draft" && composer.EditingMessageId == null, "Save restores the unsent draft");
        Check(composer.StagedFilePaths.SequenceEqual(new[] { "draft.txt" }), "Save retains staged draft files");
        composer.BeginEdit("original", "After");
        input.Text = "Discard this change";
        composer.CancelEdit();
        Check(input.Text == "Unsent draft" && savedBody == "After", "Cancel restores draft without saving");

        var message = new ChatMessageSnapshot("message", "chat", ChatMessageKind.User,
            "You", null, null, "Current body", [], [], [], true, 100, null, DeliveryState.Sent,
            [], new MessageDeliveryTraceSnapshot([], [], [], [], null), null,
            editHistory: [new MessageEditSnapshot("message", "Original body", 100),
                new MessageEditSnapshot("edit", "Current body", 101)]);
        var bubble = new MessageBubble();
        bubble.Bind(message, showFooter: false);
        Check(((Button)bubble.FindName("EditedButton")).Visibility == Visibility.Visible,
            "Edited is visible even in a grouped message");
        Check(bubble.ContextMenu.Items.OfType<MenuItem>().Any(item => Equals(item.Header, "Edit message")), "Own text offers editing");
        Check(bubble.ContextMenu.Items.OfType<MenuItem>().Any(item => Equals(item.Header, "Edit history")), "Edited text offers history in the menu");
        bubble.Bind(message with { isOutgoing = false });
        Check(bubble.ContextMenu.Items.OfType<MenuItem>().Any(item => Equals(item.Header, "Edit history")), "Received messages offer history too");
        bubble.Bind(message with { deletedForEveryone = true, body = "", editHistory = [] });
        var body = (RichTextBox)bubble.FindName("BodyText");
        Check(new TextRange(body.Document.ContentStart, body.Document.ContentEnd).Text.TrimEnd() == "Message deleted",
            "Deleted content is a tombstone");
        Check(((Button)bubble.FindName("EditedButton")).Visibility == Visibility.Collapsed, "Deleted message has no history link");
        Check(!bubble.ContextMenu.Items.OfType<MenuItem>().Any(item =>
            Equals(item.Header, "Edit message") || Equals(item.Header, "React") || Equals(item.Header, "Edit history")),
            "Deleted messages cannot be edited, reacted to, or expose history");
        composer.Clear();
        EditHistoryTests.Run(window, IrisChat.App.CurrentManager);
        AttachmentInfoTests.Run(window, IrisChat.App.CurrentManager);
        VerifyDirectChatInfoLiveUpdates(window, IrisChat.App.CurrentManager);
        Console.WriteLine("PASS: message edit Save/Cancel, draft and attachment preservation, history and deleted-message controls");
    }

    private static void VerifyDirectChatInfoLiveUpdates(Window owner, AppManager manager)
    {
        var original = manager.State;
        var chat = original.currentChat!;
        var previousContent = owner.Content;
        var chatView = new ChatView { ChatId = chat.chatId };
        owner.Content = chatView;
        Pump();
        Window? info = null;
        try
        {
            info = chatView.BuildDirectChatInfoWindow(chat);
            info.Show();
            Pump();
            info.UpdateLayout();
            Check(Descendants<Button>(info).Any(b => Equals(b.Content, "Block user")), "Direct info initially offers Block user");

            var updated = original with
            {
                preferences = original.preferences with { blockedOwnerPubkeys = new[] { chat.chatId } },
                currentChat = chat with { nickname = "Bestie", contactNote = "Met at conf" },
            };
            SetState(manager, updated);
            info.UpdateLayout();
            Check(Descendants<Button>(info).Any(b => Equals(b.Content, "Unblock user")), "Direct info flips Block button live to Unblock user");
            Check(Descendants<TextBlock>(info).Any(t => t.Text == "Bestie")
                && Descendants<TextBlock>(info).Any(t => t.Text == "Met at conf"),
                "Direct info refreshes nickname and note live");

            SetState(manager, updated with { account = null });
            Check(!info.IsVisible, "Direct info closes when account changes or logs out");
        }
        finally
        {
            if (info is { IsVisible: true }) info.Close();
            SetState(manager, original);
            owner.Content = previousContent;
            Pump();
        }
    }

    private static void SetState(AppManager manager, AppState state)
    {
        const BindingFlags flags = BindingFlags.Instance | BindingFlags.NonPublic;
        typeof(AppManager).GetField("_state", flags)!.SetValue(manager, state);
        typeof(AppManager).GetMethod("Notify", flags)!.Invoke(manager, new object[] { nameof(AppManager.State) });
        Pump();
    }

    private static IEnumerable<T> Descendants<T>(DependencyObject parent) where T : DependencyObject
    {
        for (var i = 0; i < VisualTreeHelper.GetChildrenCount(parent); i++)
        {
            var child = VisualTreeHelper.GetChild(parent, i);
            if (child is T match) yield return match;
            foreach (var nested in Descendants<T>(child)) yield return nested;
        }
    }

    private static void Pump()
    {
        var frame = new DispatcherFrame();
        Dispatcher.CurrentDispatcher.BeginInvoke(DispatcherPriority.ApplicationIdle, new Action(() => frame.Continue = false));
        Dispatcher.PushFrame(frame);
    }

    private static void Check(bool value, string context) { if (!value) throw new Exception(context); }
}
