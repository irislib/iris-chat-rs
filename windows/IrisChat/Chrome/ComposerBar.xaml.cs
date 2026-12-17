using System;
using System.Collections.Generic;
using System.Collections.ObjectModel;
using System.IO;
using System.Linq;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Controls.Primitives;
using System.Windows.Input;

namespace IrisChat.Chrome;

public partial class ComposerBar : UserControl
{
    public event Action<string, IList<string>>? Submitted;
    public event Action<string, string>? EditSubmitted;
    public string? EditingMessageId { get; private set; }
    private string _savedDraft = string.Empty;
    public event Action<bool>? AttachRequested;
    public event Action? Typing;
    public event Action? StoppedTyping;
    public event Action<string>? DraftChanged;
    public Func<AttachmentPasteDestination?>? AttachmentPasteScope { get; set; }
    private readonly ClipboardAttachmentFiles _clipboardFiles = new();
    private long _draftGeneration;
    private readonly ComposerEmojiCompletion _emojiCompletion;

    private readonly MentionDraft _mentions = new();
    private ComposerMentionCompletion? _mentionCompletion;
    public IReadOnlyList<IrisChat.Bindings.ChatParticipantSnapshot> MentionParticipants
    {
        set => _mentionCompletion?.SetPeople(value);
    }
    private string WireText => _mentions.WireText(Input.Text);
    private bool _wasTyping;
    private bool _restoringDraft;
    private bool _directSendAllowed;
    public bool DirectSendAllowed
    {
        get => _directSendAllowed;
        set { _directSendAllowed = value; if (!value) DirectMode.IsChecked = false; UpdateStagedVisibility(); }
    }
    public bool SendDirectly => DirectSendAllowed && DirectMode.IsChecked == true;
    private readonly ObservableCollection<StagedAttachmentItem> _staged = new();

    public ComposerBar()
    {
        InitializeComponent();
        _emojiCompletion = new ComposerEmojiCompletion(Input, () => !_restoringDraft);
        _mentionCompletion = new ComposerMentionCompletion(Input, () => !_restoringDraft, (start, label, token) => {
            _mentions.Insert(start, label, token);
            if (EditingMessageId == null) DraftChanged?.Invoke(WireText);
        });
        StagedAttachmentsList.ItemsSource = _staged;
        _ = new AttachmentPasteTarget(Input, () => EditingMessageId == null && AttachmentPasteScope?.Invoke() is {} destination
                ? new AttachmentPasteContext(destination, _draftGeneration, SendDirectly) : null,
            () => _draftGeneration, paths => AddAttachments(paths), _clipboardFiles,
            () => App.CurrentManager.ShowToast("Could not paste files."));
        Unloaded += (_, _) => Clear();
    }

    public bool SendAllowed
    {
        get => SendButton.IsEnabled;
        set => SendButton.IsEnabled = value;
    }

    public void Clear()
    {
        EditingMessageId = null;
        _savedDraft = string.Empty;
        EditBanner.Visibility = Visibility.Collapsed;
        SendLabel.Text = "Send";
        AttachButton.IsEnabled = true;
        _draftGeneration++;
        RestoreDraft(string.Empty);
        _clipboardFiles.Dispose();
        _staged.Clear();
        UpdateStagedVisibility();
        _wasTyping = false;
    }

    public void RestoreDraft(string text)
    {
        _draftGeneration++;
        // Clipboard providers can re-enter while WPF has an undo unit open.
        // Finish that native operation before resetting text/identity history.
        if (NativePasteScope.DeferRestore(Input, () => ApplyRestoredDraft(text))) return;
        ApplyRestoredDraft(text);
    }

    private void ApplyRestoredDraft(string text)
    {
        _emojiCompletion?.Dismiss();
        _restoringDraft = true;
        var undoEnabled = Input.IsUndoEnabled;
        try
        {
            Input.IsUndoEnabled = false;
            _mentionCompletion?.Dismiss();
            Input.Text = _mentions.Restore(text);
            Input.CaretIndex = Input.Text.Length;
        }
        finally { Input.IsUndoEnabled = undoEnabled; _restoringDraft = false; }
    }

    public void AddAttachments(IEnumerable<string> filePaths)
    {
        if (EditingMessageId != null) return;
        foreach (var path in filePaths)
        {
            if (string.IsNullOrWhiteSpace(path)) continue;
            if (_staged.Any(a => a.FilePath == path)) continue;
            _staged.Add(new StagedAttachmentItem(path));
        }
        UpdateStagedVisibility();
    }

    public IList<string> StagedFilePaths => _staged.Select(a => a.FilePath).ToList();

    public void BeginEdit(string messageId, string text)
    {
        if (EditingMessageId == null) _savedDraft = WireText;
        _draftGeneration++;
        EditingMessageId = messageId;
        EditBanner.Visibility = Visibility.Visible;
        SendLabel.Text = "Save";
        AttachButton.IsEnabled = false;
        UpdateStagedVisibility();
        RestoreDraft(text);
        FocusInput();
    }

    public void CancelEdit()
    {
        if (EditingMessageId == null) return;
        EditingMessageId = null;
        _draftGeneration++;
        EditBanner.Visibility = Visibility.Collapsed;
        SendLabel.Text = "Send";
        AttachButton.IsEnabled = true;
        RestoreDraft(_savedDraft);
        _savedDraft = string.Empty;
        if (string.IsNullOrWhiteSpace(Input.Text)) StopTyping();
        UpdateStagedVisibility();
        FocusInput();
    }

    private void OnCancelEdit(object sender, RoutedEventArgs e) => CancelEdit();

    public void FocusInput()
    {
        Input.Focus();
        Keyboard.Focus(Input);
    }

    private void OnInputKeyDown(object sender, KeyEventArgs e)
    {
        if (_emojiCompletion.HandleKey(e)) { e.Handled = true; return; }
        if (_mentionCompletion?.Handle(e) == true) return;
        if (e.Key == Key.Escape && EditingMessageId != null)
        {
            e.Handled = true;
            CancelEdit();
            return;
        }
        if (e.Key == Key.Enter && (Keyboard.Modifiers & ModifierKeys.Shift) == 0)
        {
            e.Handled = true;
            Submit();
        }
    }

    private void OnInputTextChanged(object sender, TextChangedEventArgs e)
    {
        var timing = PastePhaseDiagnostics.For(Input);
        timing?.TextChangedStarted();
        try
        {
            var text = Input.Text;
            ComposerTextLayout.Update(Input, text.Length);
            if (_restoringDraft) return;
            _mentions.Changed(text, e.Changes, e.UndoAction, Input.UndoLimit);
            if (EditingMessageId == null) DraftChanged?.Invoke(WireText);
            var hasText = !string.IsNullOrWhiteSpace(text);
            if (hasText && !_wasTyping) { _wasTyping = true; Typing?.Invoke(); }
            else if (!hasText) StopTyping();
        }
        finally { timing?.Mark("composer_text_changed_callback"); }
    }

    private void OnSend(object sender, RoutedEventArgs e) => Submit();

    private void OnAttach(object sender, RoutedEventArgs e)
    {
        if (EditingMessageId != null) return;
        var menu = new ContextMenu { PlacementTarget = AttachButton, Placement = PlacementMode.Top };
        var media = new MenuItem { Header = "Photos and videos", Icon = AttachmentMenuIcon(true) };
        media.Click += (_, _) => AttachRequested?.Invoke(true);
        var file = new MenuItem { Header = "File", Icon = AttachmentMenuIcon(false) };
        file.Click += (_, _) => AttachRequested?.Invoke(false);
        menu.Items.Add(media);
        menu.Items.Add(file);
        menu.IsOpen = true;
    }

    private System.Windows.Shapes.Path AttachmentMenuIcon(bool media)
    {
        var icon = new System.Windows.Shapes.Path
        {
            Data = System.Windows.Media.Geometry.Parse(media
                ? "M2,3 L18,3 18,17 2,17 Z M2,14 L7,9 11,13 14,10 18,14 M12,7 A1,1 0 1 0 14,7 A1,1 0 1 0 12,7"
                : "M4,1 L12,1 17,6 17,19 4,19 Z M12,1 L12,6 17,6"),
            Width = 16, Height = 16, StrokeThickness = 1.5,
            Stretch = System.Windows.Media.Stretch.Uniform,
        };
        icon.SetResourceReference(System.Windows.Shapes.Shape.StrokeProperty, "TextPrimary");
        return icon;
    }

    private Popup? _emojiPopup;

    private void OnEmoji(object sender, RoutedEventArgs e)
    {
        _emojiCompletion.Dismiss();
        if (_emojiPopup != null && _emojiPopup.IsOpen)
        {
            _emojiPopup.IsOpen = false;
            return;
        }
        var picker = new EmojiPicker
        {
            RecentEmojis = MessageBubble.RecentReactionEmojiSnapshot(),
        };
        var popup = new Popup
        {
            PlacementTarget = EmojiButton,
            Placement = PlacementMode.Top,
            StaysOpen = false,
            AllowsTransparency = true,
            PopupAnimation = PopupAnimation.Fade,
        };
        var border = new Border
        {
            Background = (System.Windows.Media.Brush)FindResource("Background"),
            BorderBrush = (System.Windows.Media.Brush)FindResource("Border"),
            BorderThickness = new Thickness(1),
            CornerRadius = new CornerRadius(10),
            Child = picker,
        };
        popup.Child = border;
        picker.EmojiPicked += emoji =>
        {
            InsertAtCaret(emoji);
            popup.IsOpen = false;
            FocusInput();
        };
        _emojiPopup = popup;
        popup.IsOpen = true;
    }

    internal void InsertAtCaret(string text)
    {
        if (string.IsNullOrEmpty(text)) return;
        var start = Input.SelectionStart;
        var length = Input.SelectionLength;
        Input.BeginChange();
        try
        {
            Input.Select(start, length);
            Input.SelectedText = text;
            Input.Select(start + text.Length, 0);
        }
        finally
        {
            Input.EndChange();
        }
    }

    private void OnRemoveAttachment(object sender, RoutedEventArgs e)
    {
        if (sender is Button btn && btn.Tag is string path)
        {
            var match = _staged.FirstOrDefault(a => a.FilePath == path);
            if (match != null) _staged.Remove(match);
            _clipboardFiles.Remove(path);
            UpdateStagedVisibility();
        }
    }

    private void Submit()
    {
        if (!SendAllowed) return;
        var text = WireText.Trim();
        if (EditingMessageId is { } messageId)
        {
            if (text.Length == 0) return;
            EditSubmitted?.Invoke(messageId, text);
            CancelEdit();
            return;
        }
        var paths = StagedFilePaths;
        if (string.IsNullOrEmpty(text) && paths.Count == 0) return;
        _draftGeneration++;
        Submitted?.Invoke(text, paths);
        _clipboardFiles.HandOff(paths);
        RestoreDraft(string.Empty);
        _staged.Clear();
        UpdateStagedVisibility();
        StopTyping();
    }

    private void StopTyping()
    {
        if (!_wasTyping) return;
        _wasTyping = false;
        StoppedTyping?.Invoke();
    }

    private void UpdateStagedVisibility()
    {
        StagedAttachmentsList.Visibility = _staged.Count == 0 || EditingMessageId != null ? Visibility.Collapsed : Visibility.Visible;
        DirectMode.Visibility = _staged.Count > 0 && DirectSendAllowed && EditingMessageId == null ? Visibility.Visible : Visibility.Collapsed;
        if (_staged.Count == 0) DirectMode.IsChecked = false;
    }
}

public sealed class StagedAttachmentItem
{
    public string FilePath { get; }
    public string Filename { get; }
    public string Icon { get; }

    public StagedAttachmentItem(string filePath)
    {
        FilePath = filePath;
        Filename = Path.GetFileName(filePath);
        Icon = IconForExtension(Path.GetExtension(filePath));
    }

    private static string IconForExtension(string ext)
    {
        ext = (ext ?? string.Empty).TrimStart('.').ToLowerInvariant();
        return ext switch
        {
            "jpg" or "jpeg" or "png" or "gif" or "webp" or "bmp" or "heic" or "heif" => "🖼",
            "mp4" or "mov" or "mkv" or "webm" or "avi" => "🎬",
            "mp3" or "wav" or "ogg" or "flac" or "m4a" or "aac" => "🎵",
            "zip" or "tar" or "gz" or "rar" or "7z" => "🗜",
            "pdf" => "📕",
            "doc" or "docx" or "txt" or "md" => "📄",
            _ => "📎",
        };
    }
}
