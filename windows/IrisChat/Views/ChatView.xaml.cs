using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Linq;
using System.Text.RegularExpressions;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Documents;
using System.Windows.Input;
using System.Windows.Media;
using IrisChat.Bindings;
using IrisChat.Chrome;

namespace IrisChat.Views;

public partial class ChatView : UserControl
{
    public void FocusComposer() => Composer.FocusInput();

    private const string IrisSupportEmail = "irismessenger@pm.me";

    public string? ChatId { get; set; }

    private DateTime? _checkingSince;
    private readonly System.Windows.Threading.DispatcherTimer _capabilityTimer = new() { Interval = TimeSpan.FromSeconds(2) };
    private readonly System.Windows.Threading.DispatcherTimer _draftTimer = new() { Interval = TimeSpan.FromMilliseconds(500) };
    private (string ChatId, string Text)? _pendingDraft;
    private Window? _hostWindow;
    private string? _focusedChatId;
    private string? _lastMarkedSeenChatId;
    private HashSet<string>? _lastMarkedSeenIds;
    private MessageTimeline? _timeline;

    public ChatView()
    {
        InitializeComponent();
        _timeline = new MessageTimeline(ScrollHost, MessagesList, () =>
        {
            if (_focusedChatId is { } id) _ = App.CurrentManager.LoadOlderMessagesAsync(id);
        }, BeginEdit);
        Composer.EditSubmitted += OnEditSubmitted;
        Composer.AttachmentPasteScope = () => CanAttachFiles() &&
            App.CurrentManager.Account is {} account && _focusedChatId is {} chatId
                ? new AttachmentPasteDestination(account.publicKeyHex, chatId) : null;
        _ = new AttachmentDropTarget(this, CanAttachFiles,
            files => Composer.AddAttachments(files),
            active => FileDropHighlight.Visibility = active ? Visibility.Visible : Visibility.Collapsed);
        _capabilityTimer.Tick += (_, _) => { _capabilityTimer.Stop(); Refresh(); };
        _draftTimer.Tick += (_, _) => FlushDraft();
        PreviewKeyDown += OnUserActivity;
        PreviewMouseDown += OnUserActivity;
        PreviewMouseMove += OnUserActivity;
        PreviewMouseWheel += OnUserActivity;
        TouchDown += OnUserActivity;
        Loaded += (_, _) =>
        {
            var hostWindow = Window.GetWindow(this);
            if (_hostWindow != hostWindow)
            {
                if (_hostWindow != null) _hostWindow.Closing -= OnWindowClosing;
                _hostWindow = hostWindow;
                if (_hostWindow != null) _hostWindow.Closing += OnWindowClosing;
            }
            App.CurrentManager.PropertyChanged += OnChanged;
            Composer.Submitted += OnSubmit;
            Composer.AttachRequested += OnAttach;
            Composer.Typing += OnTyping;
            Composer.StoppedTyping += OnStoppedTyping;
            Composer.DraftChanged += OnDraftChanged;
            Refresh();
        };
        Unloaded += (_, _) =>
        {
            FlushDraft();
            if (_hostWindow != null) _hostWindow.Closing -= OnWindowClosing;
            _hostWindow = null;
            _capabilityTimer.Stop();
            _checkingSince = null;
            _focusedChatId = null;
            _lastMarkedSeenChatId = null;
            _lastMarkedSeenIds = null;
            _timeline?.Reset();
            DirectCapabilityPanel.Visibility = Visibility.Collapsed;
            App.CurrentManager.PropertyChanged -= OnChanged;
            Composer.Submitted -= OnSubmit;
            Composer.AttachRequested -= OnAttach;
            Composer.Typing -= OnTyping;
            Composer.StoppedTyping -= OnStoppedTyping;
            Composer.DraftChanged -= OnDraftChanged;
        };
    }

    private void OnVoiceCall(object sender, RoutedEventArgs e) { if (App.CurrentManager.CurrentChat is {} c) App.CurrentManager.DispatchCall(new AppAction.StartCall(c.chatId, false)); }
    private void OnVideoCall(object sender, RoutedEventArgs e) { if (App.CurrentManager.CurrentChat is {} c) App.CurrentManager.DispatchCall(new AppAction.StartCall(c.chatId, true)); }
    private void OnChanged(object? sender, PropertyChangedEventArgs e)
    {
        if (e.PropertyName == nameof(AppManager.CanMarkActiveChatSeen))
        {
            if (!App.CurrentManager.CanMarkActiveChatSeen)
            {
                _lastMarkedSeenChatId = null;
                _lastMarkedSeenIds = null;
            }
            else if (App.CurrentManager.CurrentChat is { } chat && (ChatId == null || chat.chatId == ChatId))
            {
                MarkVisibleMessagesSeen(chat);
            }
            return;
        }
        if (string.IsNullOrEmpty(e.PropertyName) || e.PropertyName == nameof(AppManager.State))
        {
            Refresh();
        }
    }

    private void OnUserActivity(object? sender, InputEventArgs e)
    {
        App.CurrentManager.RecordUserActivity();
    }

    private void Refresh()
    {
        var chat = App.CurrentManager.CurrentChat;
        if (chat == null || (ChatId != null && chat.chatId != ChatId)) return;

        var chatChanged = _focusedChatId != chat.chatId;
        var removedFromGroup = App.CurrentManager.IsRemovedFromGroup(chat.chatId);
        var userBlocked = chat.kind == ChatKind.Direct && App.CurrentManager.IsUserBlocked(chat.chatId);
        var messageRequest = chat.kind == ChatKind.Direct && chat.isRequest && !userBlocked;
        var directCapability = chat.kind == ChatKind.Direct ? chat.directChatCapability : null;
        var capabilityBlocked = directCapability != null && directCapability != DirectChatCapabilityState.Available;
        if (chatChanged)
        {
            FlushDraft();
            Composer.Clear();
            Composer.RestoreDraft(chat.draft);
            _checkingSince = null;
            _capabilityTimer.Stop();
            _focusedChatId = chat.chatId;
            _lastMarkedSeenChatId = null;
            _lastMarkedSeenIds = null;
            _timeline!.Reset();
            if (!userBlocked && !messageRequest && !removedFromGroup)
            {
                Dispatcher.BeginInvoke(new Action(() => Composer.FocusInput()));
            }
        }

        var callable = chat.kind == ChatKind.Direct && !userBlocked && !messageRequest && !capabilityBlocked;
        VoiceCall.Visibility = callable && App.CurrentManager.Preferences.voiceCallsEnabled ? Visibility.Visible : Visibility.Collapsed;
        VideoCall.Visibility = callable && App.CurrentManager.Preferences.videoCallsEnabled ? Visibility.Visible : Visibility.Collapsed;
        VoiceCall.IsEnabled = VideoCall.IsEnabled = !App.CurrentManager.Calls.Visible;
        var name = PersonNames.Present(chat.displayName, chat.kind == ChatKind.Direct ? chat.chatId : null,
            PersonNames.Explicit(chat.nickname, chat.profileName));
        HeaderTitle.Text = name.name;
        HeaderTitle.FontStyle = PersonNames.Style(name);
        // Header subtitle priority: disappearing-message timeout (clock + ttl)
        // > muted (bell-slash + muted) > group subtitle text. Hide the others
        // when one wins so we don't stack indicators.
        var hasTtl = chat.messageTtlSeconds.HasValue && chat.messageTtlSeconds.Value > 0;
        if (hasTtl)
        {
            HeaderDisappearingText.Text = DisappearingLabel(chat.messageTtlSeconds!.Value);
            HeaderDisappearingStatus.Visibility = Visibility.Visible;
            HeaderMutedStatus.Visibility = Visibility.Collapsed;
            HeaderSubtitle.Visibility = Visibility.Collapsed;
        }
        else if (chat.isMuted)
        {
            HeaderDisappearingStatus.Visibility = Visibility.Collapsed;
            HeaderMutedStatus.Visibility = Visibility.Visible;
            HeaderSubtitle.Visibility = Visibility.Collapsed;
        }
        else
        {
            HeaderDisappearingStatus.Visibility = Visibility.Collapsed;
            HeaderMutedStatus.Visibility = Visibility.Collapsed;
            HeaderSubtitle.Text = chat.subtitle ?? string.Empty;
            HeaderSubtitle.Visibility = Visibility.Visible;
        }
        NameChangeNotice.ChatId = chat.chatId;
        HeaderAvatar.SocialConnection = chat.socialConnection;
        HeaderAvatar.OwnerPubkeyHex = chat.kind == ChatKind.Direct ? chat.chatId : null;
        HeaderAvatar.Label = chat.displayName;
        HeaderAvatar.PictureUrl = chat.pictureUrl;
        MuteChatButton.Visibility = Visibility.Visible;
        MuteChatText.Text = "Mute notifications…";
        GroupDetailsButton.Visibility = chat.kind == ChatKind.Group ? Visibility.Visible : Visibility.Collapsed;
        DeleteChatButton.Visibility = chat.kind == ChatKind.Direct ? Visibility.Visible : Visibility.Collapsed;
        BlockedPanel.Visibility = userBlocked ? Visibility.Visible : Visibility.Collapsed;
        MessageRequestPanel.Visibility = messageRequest ? Visibility.Visible : Visibility.Collapsed;
        MessageRequestText.Text = $"Message request from {chat.displayName}";
        var showCapability = !userBlocked && !messageRequest && capabilityBlocked;
        if (showCapability && directCapability == DirectChatCapabilityState.Checking)
        {
            if (_checkingSince == null)
            {
                _checkingSince = DateTime.UtcNow;
                _capabilityTimer.Start();
            }
            showCapability = DateTime.UtcNow - _checkingSince.Value >= TimeSpan.FromSeconds(2);
        }
        else { _checkingSince = null; _capabilityTimer.Stop(); }
        DirectCapabilityPanel.Visibility = showCapability ? Visibility.Visible : Visibility.Collapsed;
        DirectCapabilityProgress.Visibility = directCapability == DirectChatCapabilityState.Checking
            ? Visibility.Visible
            : Visibility.Collapsed;
        DirectCapabilityRetryButton.Visibility = directCapability == DirectChatCapabilityState.Checking
            ? Visibility.Collapsed
            : Visibility.Visible;
        DirectCapabilityText.Text = directCapability switch
        {
            DirectChatCapabilityState.Checking => "Checking messaging…",
            DirectChatCapabilityState.Unavailable => "This person can’t receive Iris messages yet.",
            DirectChatCapabilityState.CheckFailed => "Couldn’t check messaging availability.",
            _ => string.Empty,
        };
        RemovedGroupPanel.Visibility = removedFromGroup ? Visibility.Visible : Visibility.Collapsed;
        Composer.SendAllowed = !capabilityBlocked && !removedFromGroup && !userBlocked && !messageRequest &&
            !App.CurrentManager.Busy.sendingMessage && !App.CurrentManager.Busy.uploadingAttachment;
        if (Composer.EditingMessageId is { } editingId &&
            !chat.messages.Any(message => message.id == editingId && MessageBubble.CanEdit(message)))
            Composer.CancelEdit();
        Composer.MentionParticipants = chat?.kind == ChatKind.Group ? chat.participants : Array.Empty<ChatParticipantSnapshot>();
        Composer.DirectSendAllowed = chat.kind == ChatKind.Direct;
        Composer.Visibility = userBlocked || messageRequest || removedFromGroup
            ? Visibility.Collapsed
            : Visibility.Visible;

        // Typing indicator
        if (!userBlocked && !messageRequest && chat.typingIndicators != null && chat.typingIndicators.Length > 0)
        {
            var names = string.Join(", ", chat.typingIndicators.Select(t => t.displayName));
            TypingText.Text = $"{names} typing…";
            TypingText.Visibility = Visibility.Visible;
        }
        else
        {
            TypingText.Visibility = Visibility.Collapsed;
        }

        _timeline!.Update(chat, message => AuthorLabel(chat, message));

        MarkVisibleMessagesSeen(chat);
    }

    private void MarkVisibleMessagesSeen(CurrentChatSnapshot chat)
    {
        if (!App.CurrentManager.CanMarkActiveChatSeen)
        {
            _lastMarkedSeenChatId = null;
            _lastMarkedSeenIds = null;
            return;
        }

        var messages = chat.messages ?? Array.Empty<ChatMessageSnapshot>();
        var unread = messages
            .Where(m => !m.isOutgoing && m.kind == ChatMessageKind.User && m.delivery != DeliveryState.Seen)
            .Select(m => m.id)
            .ToArray();
        if (unread.Length == 0)
        {
            _lastMarkedSeenChatId = null;
            _lastMarkedSeenIds = null;
            return;
        }
        if (_lastMarkedSeenChatId == chat.chatId
            && _lastMarkedSeenIds != null
            && unread.All(id => _lastMarkedSeenIds.Contains(id)))
        {
            return;
        }
        _lastMarkedSeenChatId = chat.chatId;
        _lastMarkedSeenIds = new HashSet<string>(unread, StringComparer.Ordinal);
        App.CurrentManager.MarkMessagesSeen(chat.chatId, unread);
    }

    internal static string AuthorLabel(CurrentChatSnapshot chat, ChatMessageSnapshot message)
    {
        var author = (message.author ?? string.Empty).Trim();
        if (!string.IsNullOrEmpty(author)) return author;
        if (!string.IsNullOrWhiteSpace(message.authorOwnerPubkeyHex) && chat.participants != null)
        {
            var participant = chat.participants.FirstOrDefault(p =>
                string.Equals(p.ownerPubkeyHex, message.authorOwnerPubkeyHex, StringComparison.OrdinalIgnoreCase));
            var participantName = participant?.displayName?.Trim();
            if (!string.IsNullOrEmpty(participantName)) return participantName;
        }
        return string.Empty;
    }

    private void OnSubmit(string text, IList<string> stagedAttachments)
    {
        if (!CanAttachFiles()) return;
        var chatId = App.CurrentManager.CurrentChat?.chatId;
        if (string.IsNullOrEmpty(chatId)) return;
        FlushDraft();
        _timeline!.FollowLatest();
        if (stagedAttachments != null && stagedAttachments.Count > 0)
        {
            if (Composer.SendDirectly) App.CurrentManager.SendDirectFiles(chatId, stagedAttachments, text);
            else App.CurrentManager.SendAttachments(chatId, stagedAttachments, text);
            // ComposerBar clears locally without DraftChanged. Consume this
            // submitted draft now; completion must preserve any later typing.
            App.CurrentManager.SetChatDraft(chatId, string.Empty);
            return;
        }
        if (!string.IsNullOrEmpty(text))
        {
            App.CurrentManager.SendMessage(chatId, text);
        }
    }

    private void BeginEdit(ChatMessageSnapshot message)
    {
        if (!CanAttachFiles() || !MessageBubble.CanEdit(message)) return;
        Composer.BeginEdit(message.id, message.body);
    }

    private void OnEditSubmitted(string messageId, string text)
    {
        var chat = App.CurrentManager.CurrentChat;
        if (!Composer.SendAllowed || chat == null || chat.chatId != _focusedChatId ||
            !chat.messages.Any(message => message.id == messageId && MessageBubble.CanEdit(message))) return;
        App.CurrentManager.EditMessage(chat.chatId, messageId, text);
    }

    private bool CanAttachFiles()
    {
        var manager = App.CurrentManager;
        var chat = manager.CurrentChat;
        return Composer.EditingMessageId == null && IsLoaded && chat != null && !manager.IsRemovedFromGroup(chat.chatId) && chat.chatId == _focusedChatId &&
            (ChatId == null || ChatId == chat.chatId) &&
            !manager.Busy.sendingMessage && !manager.Busy.uploadingAttachment &&
            !(chat.kind == ChatKind.Direct && (chat.isRequest || manager.IsUserBlocked(chat.chatId))) &&
            (chat.directChatCapability == null || chat.directChatCapability == DirectChatCapabilityState.Available);
    }

    private void OnAttach(bool mediaOnly)
    {
        var chatId = App.CurrentManager.CurrentChat?.chatId;
        if (!CanAttachFiles()) return;
        var files = PlatformFilePicker.PickFiles(
            mediaOnly ? "Photos and videos" : "Attach files", multiselect: true,
            filter: mediaOnly ? PlatformFilePicker.MediaFilter : null);
        if (files == null || files.Length == 0 || !CanAttachFiles() ||
            App.CurrentManager.CurrentChat?.chatId != chatId) return;
        Composer.AddAttachments(files);
    }

    private void OnDirectCapabilityRetry(object sender, RoutedEventArgs e)
    {
        var chatId = App.CurrentManager.CurrentChat?.chatId;
        if (!string.IsNullOrEmpty(chatId))
        {
            App.CurrentManager.RetryDirectChatCapability(chatId);
        }
    }

    private void OnTyping()
    {
        var chatId = App.CurrentManager.CurrentChat?.chatId;
        if (!string.IsNullOrEmpty(chatId)) App.CurrentManager.SendTyping(chatId);
    }

    private void OnDraftChanged(string text)
    {
        if (_focusedChatId is not { } chatId) return;
        _pendingDraft = (chatId, text);
        _draftTimer.Stop();
        _draftTimer.Start();
    }

    private void FlushDraft()
    {
        _draftTimer.Stop();
        if (_pendingDraft is not { } draft) return;
        _pendingDraft = null;
        App.CurrentManager.SetChatDraft(draft.ChatId, draft.Text);
    }

    private void OnWindowClosing(object? sender, CancelEventArgs e) => FlushDraft();

    private void OnStoppedTyping()
    {
        var chatId = App.CurrentManager.CurrentChat?.chatId;
        if (!string.IsNullOrEmpty(chatId)) App.CurrentManager.StopTyping(chatId);
    }

    private void OnGroupDetails(object sender, RoutedEventArgs e)
    {
        var chat = App.CurrentManager.CurrentChat;
        if (chat?.groupId is { } gid)
        {
            App.CurrentManager.Push(new Screen.GroupDetails(gid));
        }
    }

    private void OnHeaderTap(object sender, System.Windows.Input.MouseButtonEventArgs e)
    {
        var chat = App.CurrentManager.CurrentChat;
        if (chat?.groupId is { } gid)
        {
            App.CurrentManager.Push(new Screen.GroupDetails(gid));
        }
        else if (chat?.kind == ChatKind.Direct)
        {
            ShowDirectChatInfo(chat);
        }
        e.Handled = true;
    }

    private void OnDeleteChat(object sender, RoutedEventArgs e)
    {
        var chat = App.CurrentManager.CurrentChat;
        if (chat == null) return;
        App.CurrentManager.DeleteChat(chat.chatId);
    }

    private void OnBlockedDeleteChat(object sender, RoutedEventArgs e)
    {
        var chat = App.CurrentManager.CurrentChat;
        if (chat == null) return;
        App.CurrentManager.DeleteChat(chat.chatId);
        App.CurrentManager.NavigateBack();
    }

    private void OnBlockedUnblock(object sender, RoutedEventArgs e)
    {
        var chat = App.CurrentManager.CurrentChat;
        if (chat == null) return;
        App.CurrentManager.SetUserBlocked(chat.chatId, false);
    }

    private void OnMessageRequestAccept(object sender, RoutedEventArgs e)
    {
        var chat = App.CurrentManager.CurrentChat;
        if (chat == null) return;
        App.CurrentManager.AcceptMessageRequest(chat.chatId);
        Dispatcher.BeginInvoke(new Action(() => Composer.FocusInput()));
    }

    private void OnMessageRequestBlock(object sender, RoutedEventArgs e)
    {
        var chat = App.CurrentManager.CurrentChat;
        if (chat == null) return;
        ShowBlockUserDialog(chat.chatId, chat.displayName);
    }

    private void OnMessageRequestReport(object sender, RoutedEventArgs e)
    {
        var chat = App.CurrentManager.CurrentChat;
        if (chat == null) return;
        ShowBlockAndReportUserDialog(chat.chatId, chat.displayName);
    }

    private void OnToggleMute(object sender, RoutedEventArgs e)
    {
        var chat = App.CurrentManager.CurrentChat;
        if (chat == null) return;
        ChatMuteMenu.Show(this, App.CurrentManager, chat.chatId, chat.isMuted);
    }

    private void ShowDirectChatInfo(CurrentChatSnapshot chat) =>
        BuildDirectChatInfoWindow(chat).ShowDialog();

    internal Window BuildDirectChatInfoWindow(CurrentChatSnapshot chat)
    {
        var manager = App.CurrentManager;
        var chatId = chat.chatId;
        var accountAtOpen = manager.Account?.publicKeyHex;
        var latestChat = chat;
        CurrentChatSnapshot LiveChat()
        {
            if (manager.CurrentChat is { } current && current.chatId == chatId)
                latestChat = current;
            return latestChat;
        }

        var window = new Window
        {
            Title = chat.displayName,
            Width = 420,
            Height = 520,
            WindowStartupLocation = WindowStartupLocation.CenterOwner,
            ShowInTaskbar = false,
            ResizeMode = ResizeMode.CanResize,
            Owner = Window.GetWindow(this),
            Background = ResourceBrush("Background"),
        };

        var scroll = new ScrollViewer
        {
            VerticalScrollBarVisibility = ScrollBarVisibility.Auto,
            HorizontalScrollBarVisibility = ScrollBarVisibility.Disabled,
            Padding = new Thickness(20, 18, 20, 18),
        };
        var stack = new StackPanel { Orientation = Orientation.Vertical };
        var liveHeader = new StackPanel();
        object? renderedHeader = null;
        stack.Children.Add(liveHeader);

        if (!string.IsNullOrWhiteSpace(chat.about))
        {
            stack.Children.Add(BuildAboutSection(chat.about!));
        }
        var commonGroups = manager.MutualGroups(chatId);
        if (commonGroups.Length > 0)
        {
            stack.Children.Add(BuildCommonGroupsSection(commonGroups, window));
        }

        stack.Children.Add(new ContactActions { ChatId = chatId, ShowProfileActions = true });
        var nicknameHost = new ContentControl();
        object? renderedNickname = null;
        stack.Children.Add(nicknameHost);

        var pin = new Button { Margin = new Thickness(0, 0, 0, 8), HorizontalAlignment = HorizontalAlignment.Left };
        pin.Click += (_, _) => manager.SetChatPinned(chatId, !manager.Preferences.pinnedChatIds.Contains(chatId));
        stack.Children.Add(pin);

        stack.Children.Add(BuildDirectInfoButton(
            "Mute notifications…",
            () =>
            {
                var isMuted = manager.CurrentChat is { } current && current.chatId == chatId
                    ? current.isMuted
                    : AppManager.IsChatMuted(manager.State, chatId);
                ChatMuteMenu.Show(window, manager, chatId, isMuted);
            }
        ));

        var blockButton = new Button
        {
            Padding = new Thickness(12, 8, 12, 8),
            HorizontalAlignment = HorizontalAlignment.Left,
            Margin = new Thickness(0, 0, 0, 8),
        };
        blockButton.Click += (_, _) =>
        {
            if (manager.IsUserBlocked(chatId))
                manager.SetUserBlocked(chatId, false);
            else
                ShowBlockUserDialog(chatId, LiveChat().displayName);
        };
        stack.Children.Add(blockButton);

        stack.Children.Add(BuildDirectInfoButton(
            "Report user",
            () => ShowReportUserDialog(chatId, LiveChat().displayName),
            destructive: true
        ));
        stack.Children.Add(BuildDirectInfoButton(
            "Delete chat",
            () =>
            {
                manager.DeleteChat(chatId);
                window.Close();
            },
            destructive: true
        ));

        void RefreshDialog(bool allowClose)
        {
            if (allowClose && (accountAtOpen == null || manager.Account?.publicKeyHex != accountAtOpen))
            {
                window.Close();
                return;
            }
            var current = LiveChat();
            var headerKey = (current.displayName, current.nickname, current.profileName, current.pictureUrl,
                current.subtitle, current.socialConnection?.badge, current.socialConnection?.description);
            if (!object.Equals(renderedHeader, headerKey))
            {
                renderedHeader = headerKey;
                window.Title = current.displayName;
                liveHeader.Children.Clear();
                liveHeader.Children.Add(BuildDirectInfoHeader(current));
                if (current.socialConnection is { } connection)
                {
                    var relationship = new DockPanel { Margin = new Thickness(0, 0, 0, 12) };
                    if (connection.badge is not null)
                    {
                        var badgeBackground = Avatar.SocialBadgeBackground(connection.badge, ResourceBrush("AccentAlt"));
                        relationship.Children.Add(new Border
                        {
                            Width = 16, Height = 16, CornerRadius = new CornerRadius(8),
                            Margin = new Thickness(0, 0, 6, 0), VerticalAlignment = VerticalAlignment.Center,
                            Background = badgeBackground,
                            Child = new TextBlock
                            {
                                Text = Avatar.SocialBadgeGlyph(connection.badge), Foreground = Avatar.ContrastForeground(badgeBackground),
                                FontSize = 11, FontWeight = FontWeights.Bold,
                                HorizontalAlignment = HorizontalAlignment.Center,
                                VerticalAlignment = VerticalAlignment.Center,
                            },
                        });
                    }
                    relationship.Children.Add(new TextBlock
                    {
                        Text = connection.description,
                        Foreground = ResourceBrush("TextMuted"), TextWrapping = TextWrapping.Wrap,
                        VerticalAlignment = VerticalAlignment.Center,
                    });
                    liveHeader.Children.Add(relationship);
                }
            }

            var nicknameKey = (current.nickname, current.contactNote, current.profileName, current.displayName);
            if (!object.Equals(renderedNickname, nicknameKey))
            {
                renderedNickname = nicknameKey;
                nicknameHost.Content = BuildNicknameSection(current);
            }

            pin.Content = manager.Preferences.pinnedChatIds.Contains(chatId) ? "Unpin chat" : "Pin chat";
            var isBlocked = manager.IsUserBlocked(chatId);
            blockButton.Content = isBlocked ? "Unblock user" : "Block user";
            blockButton.Foreground = ResourceBrush(isBlocked ? "TextPrimary" : "Danger");
        }

        PropertyChangedEventHandler updateDialog = (_, e) =>
        {
            if (string.IsNullOrEmpty(e.PropertyName) || e.PropertyName == nameof(AppManager.State))
                RefreshDialog(allowClose: true);
        };
        RefreshDialog(allowClose: false);
        window.Loaded += (_, _) =>
        {
            manager.PropertyChanged += updateDialog;
            RefreshDialog(allowClose: true);
        };
        window.Closed += (_, _) => manager.PropertyChanged -= updateDialog;

        scroll.Content = stack;
        window.Content = scroll;
        return window;
    }

    private static FrameworkElement BuildDirectInfoHeader(CurrentChatSnapshot chat)
    {
        var row = new Grid { Margin = new Thickness(0, 0, 0, 14) };
        row.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        row.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });

        var avatar = new Avatar
        {
            Label = chat.displayName,
            OwnerPubkeyHex = chat.chatId,
            SocialConnection = chat.socialConnection,
            PictureUrl = chat.pictureUrl,
            Size = 64,
            Margin = new Thickness(0, 0, 14, 0),
        };
        Grid.SetColumn(avatar, 0);
        row.Children.Add(avatar);

        var text = new StackPanel
        {
            Orientation = Orientation.Vertical,
            VerticalAlignment = VerticalAlignment.Center,
        };
        var presentedName = PersonNames.Present(chat.displayName, chat.chatId, PersonNames.Explicit(chat.nickname, chat.profileName));
        text.Children.Add(new TextBlock
        {
            Text = presentedName.name,
            FontStyle = PersonNames.Style(presentedName),
            FontSize = 20,
            FontWeight = FontWeights.SemiBold,
            Foreground = ResourceBrush("TextPrimary"),
            TextTrimming = TextTrimming.CharacterEllipsis,
        });
        if (!string.IsNullOrWhiteSpace(chat.subtitle))
        {
            text.Children.Add(new TextBlock
            {
                Text = chat.subtitle,
                FontSize = 13,
                Foreground = ResourceBrush("TextMuted"),
                TextTrimming = TextTrimming.CharacterEllipsis,
                Margin = new Thickness(0, 4, 0, 0),
            });
        }
        Grid.SetColumn(text, 1);
        row.Children.Add(text);
        return row;
    }

    private static FrameworkElement BuildAboutSection(string about)
    {
        var border = new Border
        {
            Background = ResourceBrush("Panel"),
            CornerRadius = new CornerRadius(12),
            Padding = new Thickness(14, 12, 14, 12),
            Margin = new Thickness(0, 0, 0, 12),
        };
        var row = new Grid();
        row.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        row.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });

        row.Children.Add(new TextBlock
        {
            Text = "✎",
            FontSize = 18,
            Foreground = ResourceBrush("TextPrimary"),
            Margin = new Thickness(0, 0, 12, 0),
            VerticalAlignment = VerticalAlignment.Top,
        });

        var text = new TextBlock
        {
            TextWrapping = TextWrapping.Wrap,
            TextTrimming = TextTrimming.CharacterEllipsis,
            MaxHeight = 66,
            Foreground = ResourceBrush("TextPrimary"),
        };
        AddLinkHighlightedRuns(text, about.Trim());
        Grid.SetColumn(text, 1);
        row.Children.Add(text);

        border.Child = row;
        return border;
    }

    private static void AddLinkHighlightedRuns(TextBlock block, string text)
    {
        var cursor = 0;
        foreach (Match match in Regex.Matches(text, @"\b(?:https?://|www\.)\S+"))
        {
            if (match.Index > cursor)
            {
                block.Inlines.Add(new Run(text[cursor..match.Index]));
            }
            block.Inlines.Add(new Run(match.Value)
            {
                Foreground = ResourceBrush("AccentText"),
                TextDecorations = TextDecorations.Underline,
            });
            cursor = match.Index + match.Length;
        }
        if (cursor < text.Length)
        {
            block.Inlines.Add(new Run(text[cursor..]));
        }
    }

    private static FrameworkElement BuildCommonGroupsSection(
        IEnumerable<ChatThreadSnapshot> groups,
        Window window
    )
    {
        var border = new Border
        {
            Background = ResourceBrush("Panel"),
            CornerRadius = new CornerRadius(12),
            Padding = new Thickness(14, 12, 14, 10),
            Margin = new Thickness(0, 0, 0, 12),
        };
        var stack = new StackPanel { Orientation = Orientation.Vertical };
        stack.Children.Add(new TextBlock
        {
            Text = "Groups in common",
            FontWeight = FontWeights.SemiBold,
            Foreground = ResourceBrush("TextPrimary"),
            Margin = new Thickness(0, 0, 0, 8),
        });

        foreach (var group in groups)
        {
            stack.Children.Add(BuildCommonGroupRow(group, window));
        }

        border.Child = stack;
        return border;
    }

    private static FrameworkElement BuildCommonGroupRow(ChatThreadSnapshot group, Window window)
    {
        var button = new Button
        {
            Style = Application.Current.TryFindResource("GhostButton") as Style,
            HorizontalContentAlignment = HorizontalAlignment.Stretch,
            Padding = new Thickness(0),
            Margin = new Thickness(0, 2, 0, 2),
            Cursor = Cursors.Hand,
        };

        var row = new Grid { MinHeight = 42 };
        row.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        row.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        row.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });

        var title = string.IsNullOrWhiteSpace(group.displayName) ? "Group" : group.displayName;
        var avatar = new Avatar
        {
            Label = title,
            PictureUrl = group.pictureUrl,
            Size = 34,
            Margin = new Thickness(0, 0, 10, 0),
        };
        Grid.SetColumn(avatar, 0);
        row.Children.Add(avatar);

        var labels = new StackPanel
        {
            Orientation = Orientation.Vertical,
            VerticalAlignment = VerticalAlignment.Center,
        };
        labels.Children.Add(new TextBlock
        {
            Text = title,
            Foreground = ResourceBrush("TextPrimary"),
            FontWeight = FontWeights.SemiBold,
            TextTrimming = TextTrimming.CharacterEllipsis,
        });
        labels.Children.Add(new TextBlock
        {
            Text = $"{group.memberCount} people",
            Foreground = ResourceBrush("TextMuted"),
            FontSize = 12,
            TextTrimming = TextTrimming.CharacterEllipsis,
        });
        Grid.SetColumn(labels, 1);
        row.Children.Add(labels);

        var chevron = new TextBlock
        {
            Text = "\uE974",
            FontFamily = new FontFamily("Segoe MDL2 Assets"),
            Foreground = ResourceBrush("TextMuted"),
            VerticalAlignment = VerticalAlignment.Center,
            Margin = new Thickness(10, 0, 0, 0),
        };
        Grid.SetColumn(chevron, 2);
        row.Children.Add(chevron);

        button.Content = row;
        button.Click += (_, _) =>
        {
            var groupId = GroupIdFromChatId(group.chatId);
            if (string.IsNullOrEmpty(groupId)) return;
            window.Close();
            App.CurrentManager.Push(new Screen.GroupDetails(groupId));
        };
        return button;
    }

    private static FrameworkElement BuildDirectInfoButton(
        string title,
        Action action,
        bool destructive = false
    )
    {
        var button = new Button
        {
            Content = title,
            Padding = new Thickness(12, 8, 12, 8),
            HorizontalAlignment = HorizontalAlignment.Left,
            Margin = new Thickness(0, 0, 0, 8),
        };
        if (destructive)
        {
            button.Foreground = ResourceBrush("Danger");
        }
        button.Click += (_, _) => action();
        return button;
    }

    private void ShowBlockUserDialog(string chatId, string displayName)
    {
        ShowSafetyActionDialog(
            $"Block {displayName}?",
            "Their new messages and calls will be blocked. Your chat history will be kept.",
            ("Block", true, () => App.CurrentManager.SetUserBlocked(chatId, true)),
            ("Block and report", true, () => ReportUser(chatId, displayName, block: true)),
            ("Delete chat", true, () =>
            {
                App.CurrentManager.DeleteChat(chatId);
                App.CurrentManager.NavigateBack();
            })
        );
    }

    private void ShowReportUserDialog(string chatId, string displayName)
    {
        ShowSafetyActionDialog(
            $"Report {displayName}?",
            "This prepares a report for support.",
            ("Report", true, () => ReportUser(chatId, displayName, block: false)),
            ("Block and report", true, () => ReportUser(chatId, displayName, block: true)),
            ("Delete chat", true, () =>
            {
                App.CurrentManager.DeleteChat(chatId);
                App.CurrentManager.NavigateBack();
            })
        );
    }

    private void ShowBlockAndReportUserDialog(string chatId, string displayName)
    {
        ShowSafetyActionDialog(
            $"Block and report {displayName}?",
            "Their new messages and calls will be blocked, and a report prepared for support. Your chat history will be kept.",
            ("Block and report", true, () => ReportUser(chatId, displayName, block: true)),
            ("Delete chat", true, () =>
            {
                App.CurrentManager.DeleteChat(chatId);
                App.CurrentManager.NavigateBack();
            })
        );
    }

    private void ShowSafetyActionDialog(
        string title,
        string message,
        params (string Title, bool Destructive, Action Action)[] actions
    )
    {
        var window = new Window
        {
            Title = title,
            Width = 360,
            SizeToContent = SizeToContent.Height,
            WindowStartupLocation = WindowStartupLocation.CenterOwner,
            ShowInTaskbar = false,
            ResizeMode = ResizeMode.NoResize,
            Owner = Window.GetWindow(this),
            Background = ResourceBrush("Background"),
        };

        var stack = new StackPanel
        {
            Orientation = Orientation.Vertical,
            Margin = new Thickness(18),
        };
        stack.Children.Add(new TextBlock
        {
            Text = message,
            Foreground = ResourceBrush("TextMuted"),
            TextWrapping = TextWrapping.Wrap,
            Margin = new Thickness(0, 0, 0, 12),
        });

        foreach (var action in actions)
        {
            stack.Children.Add(BuildDialogActionButton(window, action.Title, action.Destructive, action.Action));
        }
        stack.Children.Add(BuildDialogActionButton(window, "Cancel", false, () => { }));

        window.Content = stack;
        window.ShowDialog();
    }

    private static FrameworkElement BuildDialogActionButton(
        Window window,
        string title,
        bool destructive,
        Action action
    )
    {
        var button = new Button
        {
            Content = title,
            Padding = new Thickness(12, 8, 12, 8),
            HorizontalAlignment = HorizontalAlignment.Stretch,
            Margin = new Thickness(0, 0, 0, 8),
        };
        if (destructive)
        {
            button.Foreground = ResourceBrush("Danger");
        }
        button.Click += (_, _) =>
        {
            window.Close();
            action();
        };
        return button;
    }

    private static void ReportUser(string chatId, string displayName, bool block)
    {
        if (block)
        {
            App.CurrentManager.SetUserBlocked(chatId, true);
        }

        var userId = chatId;
        try
        {
            var npub = Native.PeerInputToNpub(chatId);
            if (!string.IsNullOrWhiteSpace(npub))
            {
                userId = npub;
            }
        }
        catch { }

        var body =
            $"Reported user: {displayName}\n" +
            $"User ID: {userId}\n" +
            "App: Iris Chat Windows\n\n" +
            "What happened:\n";
        var uri =
            $"mailto:{IrisSupportEmail}?subject={Uri.EscapeDataString("Iris Chat user report")}" +
            $"&body={Uri.EscapeDataString(body)}";
        if (!PlatformDocumentOpener.OpenUrl(uri))
        {
            PlatformClipboard.SetString(
                $"To: {IrisSupportEmail}\nSubject: Iris Chat user report\n\n{body}"
            );
            App.CurrentManager.ShowToast("Report details copied");
        }
    }

    private static string? GroupIdFromChatId(string chatId)
    {
        var trimmed = chatId.Trim();
        const string prefix = "group:";
        if (!trimmed.StartsWith(prefix, StringComparison.OrdinalIgnoreCase)) return null;
        var groupId = trimmed[prefix.Length..].Trim();
        return string.IsNullOrEmpty(groupId) ? null : groupId;
    }

    private static Brush ResourceBrush(string key) =>
        (Brush)Application.Current.Resources[key];

    private static string DisappearingLabel(ulong seconds)
    {
        return seconds switch
        {
            300 => "5 minutes",
            3_600 => "1 hour",
            86_400 => "24 hours",
            604_800 => "1 week",
            2_592_000 => "1 month",
            7_776_000 => "3 months",
            < 3_600 => $"{seconds / 60} min",
            < 86_400 => $"{seconds / 3_600} h",
            < 604_800 => $"{seconds / 86_400} d",
            < 2_592_000 => $"{seconds / 604_800} wk",
            _ => $"{seconds / 2_592_000} mo",
        };
    }
}
