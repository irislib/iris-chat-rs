using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Linq;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Media;
using IrisChat.Bindings;

namespace IrisChat.Views;

public partial class GroupDetailsView : UserControl
{
    private readonly HashSet<string> _selectedAddOwners = new(StringComparer.OrdinalIgnoreCase);
    private bool _knownUsersVisible = true;

    public string? GroupId { get; set; }

    public GroupDetailsView()
    {
        InitializeComponent();
        Loaded += (_, _) =>
        {
            App.CurrentManager.PropertyChanged += OnChanged;
            Refresh();
        };
        Unloaded += (_, _) => App.CurrentManager.PropertyChanged -= OnChanged;
    }

    private void OnChanged(object? sender, PropertyChangedEventArgs e)
    {
        if (string.IsNullOrEmpty(e.PropertyName) || e.PropertyName == nameof(AppManager.State))
            Refresh();
    }

    private void Refresh()
    {
        var details = App.CurrentManager.GroupDetails;
        if (details == null || (GroupId != null && details.groupId != GroupId)) return;

        GroupAvatar.Label = details.name;
        GroupAvatar.PictureUrl = details.pictureUrl;
        if (!GroupNameInput.IsKeyboardFocused)
            GroupNameInput.Text = details.name;
        GroupSubtitle.Text = $"{details.members.Length} members · created by {details.createdByDisplayName}";
        SaveNameButton.IsEnabled = details.canManage;
        AddMemberInput.IsEnabled = details.canManage;
        MuteChatText.Text = "Mute notifications…";
        PinChatButton.Content = App.CurrentManager.Preferences.pinnedChatIds.Contains($"group:{details.groupId}") ? "Unpin chat" : "Pin chat";

        var about = details.about ?? string.Empty;
        if (details.canManage)
        {
            if (!GroupAboutInput.IsKeyboardFocused)
                GroupAboutInput.Text = about;
            GroupAboutInput.Visibility = Visibility.Visible;
            SaveAboutButton.Visibility = Visibility.Visible;
            GroupAboutDisplay.Visibility = Visibility.Collapsed;
            AboutSection.Visibility = Visibility.Visible;
        }
        else
        {
            GroupAboutInput.Visibility = Visibility.Collapsed;
            SaveAboutButton.Visibility = Visibility.Collapsed;
            GroupAboutDisplay.Text = about;
            GroupAboutDisplay.Visibility = string.IsNullOrWhiteSpace(about)
                ? Visibility.Collapsed
                : Visibility.Visible;
            AboutSection.Visibility = string.IsNullOrWhiteSpace(about)
                ? Visibility.Collapsed
                : Visibility.Visible;
        }

        RefreshInviteLinks(details);
        MembersList.Items.Clear();
        foreach (var m in details.members)
        {
            MembersList.Items.Add(BuildMember(details, m));
        }

        RebuildKnownUsers();
        UpdateAddMemberButton(details);
    }

    private string _inviteFingerprint = "";

    private void RefreshInviteLinks(GroupDetailsSnapshot details)
    {
        InviteLinksSection.Visibility = details.canManage ? Visibility.Visible : Visibility.Collapsed;
        CreateInviteButton.IsEnabled = !App.CurrentManager.Busy.creatingInvite;
        CreateInviteButton.Content = App.CurrentManager.Busy.creatingInvite ? "Creating…" : "Create link";
        var fingerprint = details.groupId + details.name + string.Join(";", details.inviteLinks.Select(i => $"{i.id}:{i.useCount}:{i.expiresAt}"));
        if (_inviteFingerprint == fingerprint) return;
        _inviteFingerprint = fingerprint;
        InviteLinksList.Children.Clear();
        foreach (var invite in details.inviteLinks)
        {
            var panel = new StackPanel { Margin = new Thickness(0, 16, 0, 0) };
            panel.Children.Add(new TextBlock { Text = invite.title, FontWeight = FontWeights.SemiBold, TextWrapping = TextWrapping.Wrap });
            var uses = invite.maxUses is uint limit ? $"{invite.useCount} of {limit} joined" : $"{invite.useCount} joined";
            if (invite.expiresAt is ulong expiry) uses += " · Expires " + SafeUnixTime.FromUnixTimeSeconds(expiry).LocalDateTime.ToShortDateString();
            panel.Children.Add(new TextBlock { Text = uses, Margin = new Thickness(0, 4, 0, 8), TextWrapping = TextWrapping.Wrap });
            var qr = new IrisChat.Chrome.QrCodeView { Text = invite.url, Visibility = Visibility.Collapsed };
            panel.Children.Add(qr);
            var buttons = new StackPanel { Orientation = Orientation.Horizontal };
            var copy = new Button { Content = "Copy", Margin = new Thickness(0, 0, 8, 0) };
            copy.Click += (_, _) => App.CurrentManager.CopyToClipboard(invite.url);
            buttons.Children.Add(copy);
            var show = new Button { Content = "Show code", Margin = new Thickness(0, 0, 8, 0) };
            show.Click += (_, _) => { qr.Visibility = qr.Visibility == Visibility.Visible ? Visibility.Collapsed : Visibility.Visible; show.Content = qr.Visibility == Visibility.Visible ? "Hide code" : "Show code"; };
            buttons.Children.Add(show);
            var revoke = new Button { Content = "Revoke" };
            revoke.Click += (_, _) => App.CurrentManager.RevokeGroupInvite(details.groupId, invite.id);
            buttons.Children.Add(revoke);
            panel.Children.Add(buttons);
            InviteLinksList.Children.Add(panel);
        }
    }

    private void OnCreateInvite(object sender, RoutedEventArgs e)
    {
        var details = App.CurrentManager.GroupDetails;
        if (details == null) return;
        uint?[] limits = { null, 1, 10, 100 };
        ulong?[] expiry = { 30 * 86400, 7 * 86400, null };
        App.CurrentManager.CreateGroupInvite(details.groupId, limits[InviteUses.SelectedIndex], expiry[InviteExpiry.SelectedIndex]);
    }

    private void OnAddMemberTextChanged(object sender, TextChangedEventArgs e)
    {
        _knownUsersVisible = true;
        RebuildKnownUsers();
        var details = App.CurrentManager.GroupDetails;
        if (details != null) UpdateAddMemberButton(details);
    }

    private void RebuildKnownUsers()
    {
        var details = App.CurrentManager.GroupDetails;
        if (details == null || !details.canManage || !_knownUsersVisible)
        {
            KnownUsersList.Items.Clear();
            KnownUsersHeaderRow.Visibility = Visibility.Collapsed;
            return;
        }

        var localOwnerHex = App.CurrentManager.Account?.publicKeyHex ?? string.Empty;
        var memberHexes = new HashSet<string>(
            details.members.Select(m => m.ownerPubkeyHex),
            StringComparer.OrdinalIgnoreCase
        );
        _selectedAddOwners.RemoveWhere(owner => memberHexes.Contains(owner));
        var query = (AddMemberInput.Text ?? string.Empty).Trim().ToLowerInvariant();

        var candidates = App.CurrentManager.ChatList
            .Where(c => c.kind == ChatKind.Direct
                && c.chatId != localOwnerHex
                && !memberHexes.Contains(c.chatId))
            .Where(c => query.Length == 0
                || (c.displayName ?? string.Empty).ToLowerInvariant().Contains(query)
                || (c.chatId ?? string.Empty).ToLowerInvariant().Contains(query)
                || (c.subtitle ?? string.Empty).ToLowerInvariant().Contains(query))
            .ToList();

        KnownUsersList.Items.Clear();
        foreach (var chat in candidates)
        {
            KnownUsersList.Items.Add(BuildKnownUserRow(chat));
        }
        KnownUsersHeader.Text = query.Length == 0 ? "Known users" : "Search results";
        KnownUsersHeaderRow.Visibility = candidates.Count > 0 ? Visibility.Visible : Visibility.Collapsed;
    }

    private FrameworkElement BuildKnownUserRow(ChatThreadSnapshot chat)
    {
        var grid = new Grid { Margin = new Thickness(0, 4, 0, 4) };
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });

        var avatar = new IrisChat.Chrome.Avatar
        {
            Label = chat.displayName ?? string.Empty,
            OwnerPubkeyHex = chat.chatId,
            SocialConnection = chat.socialConnection,
            PictureUrl = chat.pictureUrl,
            Size = 32,
            VerticalAlignment = VerticalAlignment.Center,
        };
        Grid.SetColumn(avatar, 0);

        var info = new StackPanel
        {
            Margin = new Thickness(10, 0, 0, 0),
            VerticalAlignment = VerticalAlignment.Center,
        };
        var name = IrisChat.Chrome.PersonNames.Present(chat.displayName, chat.chatId,
            IrisChat.Chrome.PersonNames.Explicit(chat.nickname, chat.profileName));
        info.Children.Add(new TextBlock
        {
            Text = name.name,
            FontStyle = IrisChat.Chrome.PersonNames.Style(name),
            FontWeight = FontWeights.SemiBold,
            Foreground = (Brush)Application.Current.Resources["TextPrimary"],
        });
        if (!string.IsNullOrWhiteSpace(chat.subtitle))
        {
            info.Children.Add(new TextBlock
            {
                Text = chat.subtitle,
                FontSize = 12,
                Foreground = (Brush)Application.Current.Resources["TextMuted"],
                TextTrimming = TextTrimming.CharacterEllipsis,
            });
        }
        Grid.SetColumn(info, 1);

        var selected = _selectedAddOwners.Contains(chat.chatId);
        var checkbox = new CheckBox
        {
            IsChecked = selected,
            VerticalAlignment = VerticalAlignment.Center,
        };
        checkbox.Click += (_, e) =>
        {
            e.Handled = true;
            ToggleKnownUserSelection(chat.chatId);
        };
        Grid.SetColumn(checkbox, 2);

        grid.Children.Add(avatar);
        grid.Children.Add(info);
        grid.Children.Add(checkbox);

        var border = new Border
        {
            Background = Brushes.Transparent,
            Padding = new Thickness(6),
            Cursor = Cursors.Hand,
            Child = grid,
        };
        border.MouseLeftButtonUp += (_, _) => ToggleKnownUserSelection(chat.chatId);
        return border;
    }

    private void ToggleKnownUserSelection(string ownerHex)
    {
        if (string.IsNullOrEmpty(ownerHex)) return;
        if (!_selectedAddOwners.Add(ownerHex))
        {
            _selectedAddOwners.Remove(ownerHex);
        }
        RebuildKnownUsers();
        var details = App.CurrentManager.GroupDetails;
        if (details != null) UpdateAddMemberButton(details);
    }

    private void UpdateAddMemberButton(GroupDetailsSnapshot details)
    {
        var pendingCount = PendingAddMemberInputs(details).Count;
        AddMemberButton.IsEnabled = details.canManage && pendingCount > 0;
        AddMemberButtonText.Text = pendingCount > 1 ? $"Add {pendingCount}" : "Add";
    }

    private List<string> PendingAddMemberInputs(GroupDetailsSnapshot details)
    {
        var memberHexes = new HashSet<string>(
            details.members.Select(m => m.ownerPubkeyHex),
            StringComparer.OrdinalIgnoreCase
        );
        var localOwnerHex = App.CurrentManager.Account?.publicKeyHex ?? string.Empty;
        var inputs = _selectedAddOwners
            .Where(owner => !string.Equals(owner, localOwnerHex, StringComparison.OrdinalIgnoreCase)
                && !memberHexes.Contains(owner))
            .ToHashSet(StringComparer.OrdinalIgnoreCase);

        var typedInput = AddMemberInput.Text?.Trim();
        if (!string.IsNullOrEmpty(typedInput)
            && !string.Equals(typedInput, localOwnerHex, StringComparison.OrdinalIgnoreCase)
            && !memberHexes.Contains(typedInput))
        {
            inputs.Add(typedInput!);
        }

        return inputs.OrderBy(owner => owner).ToList();
    }

    private void OnCloseKnownUsers(object sender, RoutedEventArgs e)
    {
        _knownUsersVisible = false;
        RebuildKnownUsers();
    }

    private FrameworkElement BuildMember(GroupDetailsSnapshot details, GroupMemberSnapshot m)
    {
        var grid = new Grid();
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });

        var avatar = new IrisChat.Chrome.Avatar
        {
            Label = m.displayName,
            OwnerPubkeyHex = m.ownerPubkeyHex,
            SocialConnection = m.socialConnection,
            PictureUrl = m.pictureUrl,
            Size = 36,
            VerticalAlignment = VerticalAlignment.Center,
            Margin = new Thickness(0, 0, 10, 0),
        };
        Grid.SetColumn(avatar, 0);

        var name = IrisChat.Chrome.PersonNames.Present(m.displayName, m.ownerPubkeyHex, IrisChat.Chrome.PersonNames.Explicit(m.ownerPubkeyHex));
        var info = new StackPanel { VerticalAlignment = VerticalAlignment.Center };
        info.Children.Add(new TextBlock
        {
            Text = name.name + (m.isLocalOwner ? " (you)" : string.Empty),
            FontStyle = IrisChat.Chrome.PersonNames.Style(name),
            Foreground = (Brush)Application.Current.Resources["TextPrimary"],
            FontWeight = FontWeights.SemiBold,
        });
        info.Children.Add(new TextBlock
        {
            Text = m.isCreator ? "creator" : (m.isAdmin ? "admin" : "member"),
            Foreground = (Brush)Application.Current.Resources["TextMuted"],
            FontSize = 12,
            Margin = new Thickness(0, 2, 0, 0),
        });
        Grid.SetColumn(info, 1);

        var actions = new StackPanel
        {
            Orientation = Orientation.Horizontal,
            VerticalAlignment = VerticalAlignment.Center,
        };

        if (details.canManage && !m.isLocalOwner)
        {
            var toggleAdmin = new Button
            {
                Style = (Style)FindResource("CompactSecondaryButton"),
                Content = new TextBlock { Text = m.isAdmin ? "Remove admin" : "Make admin" },
                Margin = new Thickness(0, 0, 6, 0),
            };
            toggleAdmin.Click += (_, _) =>
                App.CurrentManager.SetGroupAdmin(details.groupId, m.ownerPubkeyHex, !m.isAdmin);
            actions.Children.Add(toggleAdmin);

            var remove = new Button
            {
                Style = (Style)FindResource("CompactSecondaryButton"),
                Content = new TextBlock
                {
                    Text = "Remove",
                    Foreground = (Brush)Application.Current.Resources["Danger"],
                },
            };
            remove.Click += (_, _) =>
                App.CurrentManager.RemoveGroupMember(details.groupId, m.ownerPubkeyHex);
            actions.Children.Add(remove);
        }

        Grid.SetColumn(actions, 2);

        grid.Children.Add(avatar);
        grid.Children.Add(info);
        grid.Children.Add(actions);

        var border = new Border
        {
            Background = Brushes.Transparent,
            Padding = new Thickness(8, 8, 8, 8),
            BorderBrush = (Brush)Application.Current.Resources["Border"],
            BorderThickness = new Thickness(0, 0, 0, 1),
            Child = grid,
        };

        if (!m.isLocalOwner)
        {
            border.Cursor = System.Windows.Input.Cursors.Hand;
            border.MouseLeftButtonUp += (_, _) =>
                App.CurrentManager.CreateChat(m.ownerPubkeyHex);
        }

        return border;
    }

    private void OnSaveName(object sender, RoutedEventArgs e)
    {
        var details = App.CurrentManager.GroupDetails;
        if (details == null) return;
        var newName = GroupNameInput.Text?.Trim();
        if (string.IsNullOrEmpty(newName) || newName == details.name) return;
        App.CurrentManager.UpdateGroupName(details.groupId, newName!);
    }

    private void OnSaveAbout(object sender, RoutedEventArgs e)
    {
        var details = App.CurrentManager.GroupDetails;
        if (details == null) return;
        var typed = GroupAboutInput.Text?.Trim();
        var current = details.about ?? string.Empty;
        if ((typed ?? string.Empty) == current) return;
        App.CurrentManager.UpdateGroupAbout(details.groupId, typed);
    }

    private void OnPickPicture(object sender, RoutedEventArgs e)
    {
        var details = App.CurrentManager.GroupDetails;
        if (details == null) return;
        var file = PlatformFilePicker.PickImage("Choose group picture");
        if (string.IsNullOrEmpty(file)) return;
        App.CurrentManager.UpdateGroupPicture(details.groupId, file!);
    }

    private void OnAddMember(object sender, RoutedEventArgs e)
    {
        var details = App.CurrentManager.GroupDetails;
        if (details == null) return;
        var inputs = PendingAddMemberInputs(details);
        if (inputs.Count == 0) return;
        App.CurrentManager.AddGroupMembers(details.groupId, inputs);
        _selectedAddOwners.Clear();
        AddMemberInput.Clear();
        _knownUsersVisible = true;
        RebuildKnownUsers();
        UpdateAddMemberButton(details);
    }

    private void OnDeleteChat(object sender, RoutedEventArgs e)
    {
        var details = App.CurrentManager.GroupDetails;
        if (details == null) return;
        App.CurrentManager.DeleteChat($"group:{details.groupId}");
    }

    private void OnTogglePin(object sender, RoutedEventArgs e)
    {
        if (App.CurrentManager.GroupDetails is not { } details) return;
        var chatId = $"group:{details.groupId}";
        App.CurrentManager.SetChatPinned(chatId, !App.CurrentManager.Preferences.pinnedChatIds.Contains(chatId));
    }

    private void OnToggleMute(object sender, RoutedEventArgs e)
    {
        var details = App.CurrentManager.GroupDetails;
        if (details == null) return;
        ChatMuteMenu.Show(this, App.CurrentManager, $"group:{details.groupId}", details.isMuted);
    }
}
