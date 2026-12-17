using System;
using System.ComponentModel;
using System.Collections.Generic;
using System.Linq;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Threading;
using IrisChat.Bindings;
using IrisChat.Views;

namespace IrisChat.Chrome;

public partial class DesktopShell : UserControl
{
    private const double NearbyRowContentHeight = 64;
    private readonly AppManager _manager;
    private Screen _activeScreen;
    private string? _renderedChatId;
    private string? _renderedScreenKey;
    private bool _showingNearby;
    private long _lastChatOpenVersion;
    private bool _syncingSearchText;
    private string _searchQuery = string.Empty;
    private readonly HashSet<string> _expandedSearchSections = new();

    public DesktopShell(AppManager manager, Screen activeScreen)
    {
        InitializeComponent();
        KeyboardList.Install(ChatRows);
        PreviewKeyDown += (_, e) =>
        {
            if (e.Key != Key.T) return;
            if (Keyboard.Modifiers == ModifierKeys.Control)
                e.Handled = KeyboardList.Focus(ChatRows);
            else if (Keyboard.Modifiers == (ModifierKeys.Control | ModifierKeys.Shift)
                && MainHost.Content is ChatView chat)
            {
                chat.FocusComposer();
                e.Handled = true;
            }
        };
        _manager = manager;
        _activeScreen = activeScreen;
        _lastChatOpenVersion = manager.ChatOpenVersion;

        Loaded += (_, _) =>
        {
            _manager.PropertyChanged += OnManagerChanged;
            Refresh();
        };
        Unloaded += (_, _) => _manager.PropertyChanged -= OnManagerChanged;
    }

    public void SetActiveScreen(Screen screen)
    {
        if (screen is Screen.Chat or Screen.DirectChatInfo) _showingNearby = false;
        _activeScreen = screen;
        _lastChatOpenVersion = _manager.ChatOpenVersion;
        Refresh();
    }

    private void OnManagerChanged(object? sender, PropertyChangedEventArgs e)
    {
        if (!string.IsNullOrEmpty(e.PropertyName)
            && e.PropertyName is not (nameof(AppManager.State) or nameof(AppManager.NearbySnapshot)))
        {
            return;
        }
        // Always pull the freshest active screen from the manager so back-pops
        // and pushes drive the right-pane content even without explicit shell
        // recreation by RootView.
        var nextScreen = _manager.ActiveScreen;
        var openedChat = _manager.ChatOpenVersion != _lastChatOpenVersion;
        _lastChatOpenVersion = _manager.ChatOpenVersion;
        if (_showingNearby && (openedChat
            || (nextScreen is Screen.Chat or Screen.DirectChatInfo
                && RootView.ScreenKey(nextScreen) != RootView.ScreenKey(_activeScreen))))
        {
            _showingNearby = false;
        }
        _activeScreen = nextScreen;
        Refresh();
    }

    private void Refresh()
    {
        // Sidebar profile
        var account = _manager.Account;
        if (account != null)
        {
            ProfileAvatar.Label = string.IsNullOrEmpty(account.displayName)
                ? "Iris user"
                : account.displayName;
            ProfileAvatar.PictureUrl = account.pictureUrl;
        }

        SyncSearchChrome();

        // Sidebar chat list
        var chats = _manager.ChatList ?? Array.Empty<ChatThreadSnapshot>();
        var activeChatId = _activeScreen is Screen.Chat c ? c.chatId : null;
        RefreshChatRows(chats, activeChatId);

        if (_showingNearby)
        {
            if (_renderedScreenKey != "nearby")
            {
                _renderedScreenKey = "nearby";
                MainHost.Content = new NearbyView(OpenNearbyPeer);
            }
            return;
        }

        // Main pane: keep ChatView mounted across state ticks for the same
        // chat to preserve scroll/composer state.
        var key = RootView.ScreenKey(_activeScreen);
        if (_renderedScreenKey != key)
        {
            _renderedScreenKey = key;
            MainHost.Content = BuildMainPane(_activeScreen);
        }
        else if (_activeScreen is Screen.Chat c2 && _renderedChatId != c2.chatId)
        {
            _renderedChatId = c2.chatId;
        }
    }

    private void RefreshChatRows(ChatThreadSnapshot[] chats, string? activeChatId)
    {
        using var focus = KeyboardList.PreserveFocus(ChatRows);
        ChatRows.Items.Clear();
        var query = _searchQuery.Trim();

        if (query.Length == 0)
        {
            var showNearby = _manager.Preferences.nearbyShowInChatList;
            var pinned = chats.Where(chat => chat.isPinned).ToArray();
            var unpinned = chats.Where(chat => !chat.isPinned).ToArray();
            var sectionCount = (showNearby ? 1 : 0)
                + (pinned.Length > 0 ? 1 : 0)
                + ((unpinned.Length > 0 || chats.Length == 0) ? 1 : 0);

            if (showNearby)
            {
                AddSidebarSectionHeader("Nearby", sectionCount);
                ChatRows.Items.Add(BuildNearbyRow());
            }

            if (pinned.Length > 0)
            {
                AddSidebarSectionHeader("Pinned", sectionCount);
                foreach (var chat in pinned)
                    ChatRows.Items.Add(BuildChatRow(chat, activeChatId));
            }

            if (chats.Length == 0)
            {
                AddSidebarSectionHeader("Chats", sectionCount);
                ChatRows.Items.Add(BuildEmptyChatsRow());
            }
            else if (unpinned.Length > 0)
            {
                AddSidebarSectionHeader("Chats", sectionCount);
                foreach (var chat in unpinned)
                    ChatRows.Items.Add(BuildChatRow(chat, activeChatId));
            }
            return;
        }

        var results = _manager.Search(query);
        var wroteAny = false;
        if (_manager.State.userDiscoverySyncing && results.people.Length == 0)
        {
            ChatRows.Items.Add(BuildSidebarSectionHeader("People"));
            ChatRows.Items.Add(BuildFindingPeopleRow());
            wroteAny = true;
        }
        if (results.people.Length > 0)
        {
            AddSearchSection("People", results.people, "people", BuildPersonRow);
            wroteAny = true;
        }
        if (results.contacts.Length > 0)
        {
            AddSearchSection(
                "Contacts",
                results.contacts,
                "contacts",
                chat => BuildChatRow(chat, activeChatId)
            );
            wroteAny = true;
        }
        if (results.groups.Length > 0)
        {
            AddSearchSection(
                "Groups",
                results.groups,
                "groups",
                chat => BuildChatRow(chat, activeChatId)
            );
            wroteAny = true;
        }

        if (!wroteAny)
        {
            ChatRows.Items.Add(BuildSearchEmptyRow());
        }
    }

    private void AddSearchSection<T>(
        string title,
        T[] rows,
        string key,
        Func<T, FrameworkElement> buildRow)
    {
        ChatRows.Items.Add(BuildSidebarSectionHeader(title));
        IEnumerable<T> visible = _expandedSearchSections.Contains(key) ? rows : rows.Take(7);
        foreach (var row in visible) ChatRows.Items.Add(buildRow(row));
        if (!_expandedSearchSections.Contains(key) && rows.Length > 7)
        {
            var more = new Button
            {
                Content = "View more",
                Uid = "more:" + key,
                Style = (Style)FindResource("GhostButton"),
                HorizontalContentAlignment = HorizontalAlignment.Left,
                Margin = new Thickness(8, 2, 8, 4),
            };
            more.Click += (_, _) =>
            {
                _expandedSearchSections.Add(key);
                Refresh();
            };
            ChatRows.Items.Add(more);
        }
    }

    private void AddSidebarSectionHeader(string title, int sectionCount)
    {
        if (sectionCount <= 1) return;
        ChatRows.Items.Add(BuildSidebarSectionHeader(title));
    }

    private FrameworkElement BuildSidebarSectionHeader(string title) =>
        new TextBlock
        {
            Text = title,
            Foreground = (System.Windows.Media.Brush)FindResource("TextMuted"),
            FontSize = 12,
            FontWeight = FontWeights.SemiBold,
            Margin = new Thickness(12, 12, 12, 4),
        };

    private ChatRow BuildChatRow(ChatThreadSnapshot chat, string? activeChatId)
    {
        var row = new ChatRow { Chat = chat, IsActive = chat.chatId == activeChatId,
            TabIndex = chat.chatId == activeChatId ? 0 : 1 };
        row.Activated += chosen =>
        {
            _showingNearby = false;
            ClearSidebarSearch(focus: false, refresh: false);
            _manager.OpenChat(chosen.chatId);
        };
        row.ContextMenu = BuildChatContextMenu(chat);
        return row;
    }

    private FrameworkElement BuildSearchEmptyRow() =>
        new Border
        {
            Padding = new Thickness(12, 28, 12, 28),
            Child = new TextBlock
            {
                Text = "No matches",
                Foreground = (System.Windows.Media.Brush)FindResource("TextMuted"),
                FontSize = 13,
                HorizontalAlignment = HorizontalAlignment.Center,
            },
        };

    private FrameworkElement BuildFindingPeopleRow() =>
        new TextBlock
        {
            Text = "Finding people…",
            Foreground = (System.Windows.Media.Brush)FindResource("TextMuted"),
            FontSize = 13,
            Margin = new Thickness(12, 10, 12, 10),
        };

    private FrameworkElement BuildPersonRow(FollowedUserSearchResult person)
    {
        var avatar = new Avatar
        {
            SocialConnection = person.socialConnection,
            OwnerPubkeyHex = person.ownerPubkeyHex,
            Label = person.displayLabel,
            PictureUrl = person.pictureUrl,
            Size = 44,
        };
        var profile = string.IsNullOrWhiteSpace(person.profileLabel)
            || string.Equals(person.profileLabel, person.displayLabel, StringComparison.OrdinalIgnoreCase)
            ? null
            : person.profileLabel;
        var subtitle = profile ?? person.about ?? person.userId;
        var text = new StackPanel
        {
            Margin = new Thickness(12, 0, 0, 0),
            VerticalAlignment = VerticalAlignment.Center,
        };
        text.Children.Add(new TextBlock
        {
            Text = person.displayLabel,
            Foreground = (System.Windows.Media.Brush)FindResource("TextPrimary"),
            FontSize = 15,
            FontWeight = FontWeights.SemiBold,
            TextTrimming = TextTrimming.CharacterEllipsis,
        });
        text.Children.Add(new TextBlock
        {
            Text = subtitle,
            Foreground = (System.Windows.Media.Brush)FindResource("TextMuted"),
            FontSize = 13,
            TextTrimming = TextTrimming.CharacterEllipsis,
            Margin = new Thickness(0, 2, 0, 0),
        });
        var content = new StackPanel
        {
            Orientation = Orientation.Horizontal,
            Margin = new Thickness(2),
        };
        content.Children.Add(avatar);
        content.Children.Add(text);
        var button = new Button
        {
            Content = content,
            Uid = "person:" + person.ownerPubkeyHex,
            Style = (Style)FindResource("GhostButton"),
            HorizontalContentAlignment = HorizontalAlignment.Stretch,
            Padding = new Thickness(8),
        };
        button.Click += (_, _) =>
        {
            _showingNearby = false;
            ClearSidebarSearch(focus: false, refresh: false);
            _manager.CreateChat(person.ownerPubkeyHex);
        };
        return button;
    }

    private FrameworkElement BuildEmptyChatsRow() =>
        new Border
        {
            Padding = new Thickness(12, 20, 12, 20),
            Child = new TextBlock
            {
                Text = "No chats yet",
                Foreground = (System.Windows.Media.Brush)FindResource("TextMuted"),
                FontSize = 13,
                HorizontalAlignment = HorizontalAlignment.Center,
            },
        };

    private FrameworkElement BuildMainPane(Screen screen) => screen switch
    {
        Screen.Chat c => CreateChatPane(c.chatId),
        Screen.DirectChatInfo c => CreateChatPane(c.chatId),
        Screen.GroupDetails g => new GroupDetailsView { GroupId = g.groupId },
        Screen.NewChat => new NewChatView(),
        Screen.NewGroup => new NewGroupView(),
        Screen.CreateInvite => new CreateInviteView(),
        Screen.JoinInvite => new JoinInviteView(),
        Screen.Settings => new SettingsView(),
        Screen.DeviceRoster => new DeviceRosterView(),
        // No chat selected (default route) → land on the new-chat surface so the
        // user always has invite + paste-link affordances visible.
        Screen.ChatList => new NewChatView(),
        _ => new NewChatView(),
    };

    private void SyncSearchChrome()
    {
        var hasQuery = _searchQuery.Length > 0;
        SearchPlaceholder.Visibility = hasQuery ? Visibility.Collapsed : Visibility.Visible;
        ClearSearchButton.Visibility = hasQuery ? Visibility.Visible : Visibility.Collapsed;
        if (SearchInput.Text == _searchQuery) return;

        _syncingSearchText = true;
        try
        {
            SearchInput.Text = _searchQuery;
        }
        finally
        {
            _syncingSearchText = false;
        }
    }

    private void OnSearchTextChanged(object sender, TextChangedEventArgs e)
    {
        if (_syncingSearchText) return;
        _searchQuery = SearchInput.Text ?? string.Empty;
        _expandedSearchSections.Clear();
        var trimmed = _searchQuery.Trim();
        if (TryDispatchSearchShortcut(trimmed)) return;
        Refresh();
    }

    private bool TryDispatchSearchShortcut(string trimmed)
    {
        if (trimmed.Length == 0) return false;

        ChatInputShortcut? shortcut;
        try
        {
            shortcut = Native.ClassifyChatInput(trimmed);
        }
        catch
        {
            return false;
        }

        switch (shortcut)
        {
            case ChatInputShortcut.DirectPeer peer:
                _showingNearby = false;
                ClearSidebarSearch(focus: false, refresh: true);
                _manager.CreateChat(peer.peerInput);
                return true;

            case ChatInputShortcut.Invite invite:
                _showingNearby = false;
                ClearSidebarSearch(focus: false, refresh: true);
                _manager.AcceptInvite(invite.inviteInput);
                return true;

            default:
                return false;
        }
    }

    private void OnSearchKeyDown(object sender, KeyEventArgs e)
    {
        if (e.Key != Key.Escape) return;
        ClearSidebarSearch(focus: true, refresh: true);
        e.Handled = true;
    }

    private void OnClearSearch(object sender, RoutedEventArgs e) =>
        ClearSidebarSearch(focus: true, refresh: true);

    private void ClearSidebarSearch(bool focus, bool refresh)
    {
        _searchQuery = string.Empty;
        _expandedSearchSections.Clear();
        if (SearchInput.Text.Length > 0)
        {
            _syncingSearchText = true;
            try
            {
                SearchInput.Clear();
            }
            finally
            {
                _syncingSearchText = false;
            }
        }
        SyncSearchChrome();
        if (focus) SearchInput.Focus();
        if (refresh) Refresh();
    }

    private FrameworkElement CreateChatPane(string chatId)
    {
        _renderedChatId = chatId;
        return new ChatView { ChatId = chatId };
    }

    private FrameworkElement BuildNearbyRow()
    {
        var snapshot = _manager.NearbySnapshot;
        var nearbyEnabled = _manager.Preferences.nearbyEnabled;
        var active = nearbyEnabled && snapshot.visible;
        var peers = nearbyEnabled
            ? NearbyPeerNames.Sort(_manager, snapshot.peers)
            : Array.Empty<DesktopNearbyPeerSnapshot>();

        var grid = new Grid
        {
            Margin = new Thickness(10, 8, 10, 8),
            Height = NearbyRowContentHeight,
            VerticalAlignment = VerticalAlignment.Top,
        };
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });

        if (peers.Length > 0)
        {
            var iconButton = BuildWirelessIconButton(active);
            Grid.SetColumn(iconButton, 0);
            var strip = BuildNearbyAvatarStrip(peers);
            Grid.SetColumn(strip, 1);
            grid.Children.Add(iconButton);
            grid.Children.Add(strip);
            return grid;
        }

        var leading = BuildWirelessIcon(active);
        Grid.SetColumn(leading, 0);
        grid.Children.Add(leading);

        var text = new TextBlock
        {
            Text = !nearbyEnabled ? "Off" : active ? "No users nearby" : "Tap to enable",
            Foreground = (System.Windows.Media.Brush)FindResource("TextMuted"),
            FontSize = 13,
            Margin = new Thickness(12, 0, 0, 0),
            VerticalAlignment = VerticalAlignment.Center,
            TextTrimming = TextTrimming.CharacterEllipsis,
        };
        Grid.SetColumn(text, 1);
        grid.Children.Add(text);

        var button = new Button
        {
            Style = (Style)FindResource("GhostButton"),
            HorizontalContentAlignment = HorizontalAlignment.Stretch,
            Padding = new Thickness(0),
            BorderThickness = new Thickness(0),
            Content = grid,
        };
        button.Click += OnNearby;
        AttachLongPress(button, ToggleNearbyMaster);
        return button;
    }

    // 44px round wireless badge that always occupies the leading slot of
    // the Nearby chat-list row, so the row visually lines up with regular
    // chat avatars.
    private FrameworkElement BuildWirelessIcon(bool active)
    {
        const double Size = 44;
        return new System.Windows.Controls.Border
        {
            Width = Size,
            Height = Size,
            CornerRadius = new CornerRadius(Size / 2),
            Background = active ? NearbyActiveBrush() : (System.Windows.Media.Brush)FindResource("PanelAlt"),
            VerticalAlignment = VerticalAlignment.Top,
            Child = new TextBlock
            {
                // Segoe MDL2 Assets E701 = wireless / wifi fan
                Text = "\uE701",
                FontFamily = new System.Windows.Media.FontFamily("Segoe MDL2 Assets"),
                FontSize = 20,
                Foreground = active
                    ? System.Windows.Media.Brushes.White
                    : (System.Windows.Media.Brush)FindResource("TextMuted"),
                HorizontalAlignment = HorizontalAlignment.Center,
                VerticalAlignment = VerticalAlignment.Center,
            },
        };
    }

    private static System.Windows.Media.Brush NearbyActiveBrush() =>
        new System.Windows.Media.SolidColorBrush(System.Windows.Media.Color.FromRgb(0x22, 0x67, 0xF5));

    private Button BuildWirelessIconButton(bool active)
    {
        var button = new Button
        {
            Style = (Style)FindResource("GhostButton"),
            Padding = new Thickness(0),
            Width = 44,
            Height = 44,
            Content = BuildWirelessIcon(active),
            ToolTip = "Nearby",
            VerticalAlignment = VerticalAlignment.Top,
        };
        button.Click += OnNearby;
        AttachLongPress(button, ToggleNearbyMaster);
        return button;
    }

    private void ToggleNearbyMaster() =>
        _manager.SetNearbyEnabled(!_manager.Preferences.nearbyEnabled);

    private static void AttachLongPress(Button button, Action action)
    {
        DispatcherTimer? timer = null;
        var fired = false;

        void Cancel()
        {
            timer?.Stop();
            timer = null;
            fired = false;
        }

        button.PreviewMouseLeftButtonDown += (_, _) =>
        {
            fired = false;
            timer?.Stop();
            var activeTimer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(500) };
            timer = activeTimer;
            activeTimer.Tick += (_, _) =>
            {
                activeTimer.Stop();
                if (!ReferenceEquals(timer, activeTimer)) return;
                timer = null;
                fired = true;
                action();
            };
            activeTimer.Start();
        };
        button.PreviewMouseLeftButtonUp += (_, e) =>
        {
            var wasFired = fired;
            Cancel();
            if (wasFired) e.Handled = true;
        };
        button.MouseLeave += (_, _) => Cancel();
        button.LostMouseCapture += (_, _) => Cancel();
        button.Unloaded += (_, _) => Cancel();
    }

    private FrameworkElement BuildNearbyAvatarStrip(DesktopNearbyPeerSnapshot[] peers)
    {
        const double AvatarSize = 44;
        var panel = new StackPanel
        {
            Orientation = Orientation.Horizontal,
            VerticalAlignment = VerticalAlignment.Top,
        };

        foreach (var peer in peers)
        {
            var name = NearbyPeerNames.Resolve(_manager, peer);
            var stack = new StackPanel
            {
                Orientation = Orientation.Vertical,
                Width = 64,
                VerticalAlignment = VerticalAlignment.Top,
            };
            stack.Children.Add(new Avatar
            {
                Size = AvatarSize,
                SocialConnection = NearbyPeerNames.KnownChat(_manager, peer.ownerPubkeyHex)?.socialConnection,
                Label = name,
                PictureUrl = peer.pictureUrl,
                OwnerPubkeyHex = peer.ownerPubkeyHex,
                ShowsNearbyBadge = false,
                HorizontalAlignment = HorizontalAlignment.Center,
            });
            stack.Children.Add(new TextBlock
            {
                Text = NearbyPeerNames.Short(name),
                Foreground = (System.Windows.Media.Brush)FindResource("TextMuted"),
                FontSize = 11,
                TextTrimming = TextTrimming.CharacterEllipsis,
                TextAlignment = TextAlignment.Center,
                Margin = new Thickness(0, 4, 0, 0),
            });
            var button = new Button
            {
                Style = (Style)FindResource("GhostButton"),
                Padding = new Thickness(0),
                Margin = new Thickness(0, 0, 10, 0),
                Width = 64,
                ToolTip = name,
                IsEnabled = !string.IsNullOrWhiteSpace(peer.ownerPubkeyHex),
                Content = stack,
                VerticalAlignment = VerticalAlignment.Top,
            };
            if (!string.IsNullOrWhiteSpace(peer.ownerPubkeyHex))
            {
                var peerForClick = peer;
                button.Click += (_, _) => OpenNearbyPeer(peerForClick);
                AttachLongPress(button, () => ShowNearbyPeerProfile(peerForClick));
            }
            panel.Children.Add(button);
        }

        return new ScrollViewer
        {
            Content = panel,
            HorizontalScrollBarVisibility = ScrollBarVisibility.Auto,
            VerticalScrollBarVisibility = ScrollBarVisibility.Disabled,
            Margin = new Thickness(12, 0, 0, 0),
            Height = NearbyRowContentHeight,
            VerticalAlignment = VerticalAlignment.Top,
        };
    }

    private void OpenNearbyPeer(DesktopNearbyPeerSnapshot peer)
    {
        var owner = peer.ownerPubkeyHex;
        if (string.IsNullOrWhiteSpace(owner)) return;

        if (IsKnownDirectChat(owner))
        {
            _showingNearby = false;
            _manager.OpenChat(owner);
            return;
        }

        ShowNearbyPeerProfile(peer);
    }

    private void ShowNearbyPeerProfile(DesktopNearbyPeerSnapshot peer) =>
        PeerProfileWindow.Show(
            Window.GetWindow(this),
            _manager,
            peer,
            owner =>
            {
                _showingNearby = false;
                _manager.OpenChat(owner);
            }
        );

    private bool IsKnownDirectChat(string ownerPubkeyHex) =>
        _manager.ChatList.Any(chat =>
            chat.kind == ChatKind.Direct &&
            string.Equals(chat.chatId, ownerPubkeyHex, StringComparison.OrdinalIgnoreCase)
        );

    private ContextMenu BuildChatContextMenu(ChatThreadSnapshot chat)
    {
        var menu = new ContextMenu();
        menu.Items.Add(MenuItem(
            chat.unreadCount > 0 ? "Mark read" : "Mark as unread",
            () => _manager.SetChatUnread(chat.chatId, chat.unreadCount == 0)
        ));
        menu.Items.Add(MenuItem(
            chat.isPinned ? "Unpin chat" : "Pin chat",
            () => _manager.SetChatPinned(chat.chatId, !chat.isPinned)
        ));
        menu.Items.Add(ChatMuteMenu.Create(_manager, chat.chatId, chat.isMuted));
        menu.Items.Add(new Separator());
        menu.Items.Add(MenuItem("Delete", () => ConfirmDeleteChat(chat)));
        return menu;
    }

    private void ConfirmDeleteChat(ChatThreadSnapshot chat)
    {
        var result = MessageBox.Show(
            Window.GetWindow(this),
            "This removes messages from this device.",
            "Delete chat?",
            MessageBoxButton.OKCancel,
            MessageBoxImage.Warning
        );
        if (result == MessageBoxResult.OK)
            _manager.DeleteChat(chat.chatId);
    }

    private static MenuItem MenuItem(string header, Action action)
    {
        var item = new MenuItem { Header = header };
        item.Click += (_, _) => action();
        return item;
    }

    private void OnNearby(object sender, RoutedEventArgs e)
    {
        _showingNearby = true;
        _renderedScreenKey = null;
        Refresh();
    }

    private void OnProfile(object sender, RoutedEventArgs e) =>
        PushMain(new Screen.Settings());

    private void OnNewChat(object sender, RoutedEventArgs e) =>
        PushMain(new Screen.NewChat());

    private void OnNewGroup(object sender, RoutedEventArgs e) =>
        PushMain(new Screen.NewGroup());

    private void OnInvite(object sender, RoutedEventArgs e) =>
        PushMain(new Screen.CreateInvite());

    private void OnSettings(object sender, RoutedEventArgs e) =>
        PushMain(new Screen.Settings());

    private void PushMain(Screen screen)
    {
        _showingNearby = false;
        _manager.Push(screen);
    }
}
