use std::collections::HashMap;
use std::time::{Duration, Instant};

use iris_chat_core::OutgoingAttachment;
use tempfile::TempPath;

const SUBMITTED_IMAGE_IDLE_TTL: Duration = Duration::from_secs(30);

struct SubmittedImage {
    _path: TempPath,
    seen_busy: bool,
    submitted_at: Instant,
}

#[derive(Default)]
pub(super) struct AttachmentDrafts {
    chats: HashMap<String, Vec<OutgoingAttachment>>,
    generation: u64,
    images: HashMap<String, TempPath>,
    // Core ingestion is asynchronous. Hold only the unlinked TempPaths (no open
    // FDs or pixel buffers) until Core finishes uploading/preparing or logout clears them.
    submitted_images: Vec<SubmittedImage>,
}

impl AttachmentDrafts {
    pub fn for_application() -> std::rc::Rc<std::cell::RefCell<Self>> {
        use gtk::gio::prelude::ApplicationExt;
        let drafts = std::rc::Rc::new(std::cell::RefCell::new(Self::default()));
        if let Some(application) = gtk::gio::Application::default() {
            let drafts = drafts.clone();
            application.connect_shutdown(move |_| *drafts.borrow_mut() = Self::default());
        }
        drafts
    }

    pub fn get(&self, chat: &str) -> Vec<OutgoingAttachment> {
        self.chats.get(chat).cloned().unwrap_or_default()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn stage(&mut self, chat: &str, attachment: OutgoingAttachment) {
        let files = self.chats.entry(chat.into()).or_default();
        if !files
            .iter()
            .any(|file| file.file_path == attachment.file_path)
        {
            files.push(attachment);
        }
    }

    pub fn stage_image(&mut self, chat: &str, image: TempPath) {
        let path = image.to_string_lossy().into_owned();
        self.stage(
            chat,
            OutgoingAttachment {
                filename: "Image.png".into(),
                file_path: path.clone(),
            },
        );
        self.images.insert(path, image);
    }

    pub fn remove(&mut self, chat: &str, path: &str) {
        if let Some(files) = self.chats.get_mut(chat) {
            files.retain(|file| file.file_path != path);
        }
        self.images.remove(path); // Original copied files are never owned here.
    }

    pub fn take(&mut self, chat: &str) -> Vec<OutgoingAttachment> {
        // Even a text-only Send ends this draft. An asynchronous clipboard read
        // started before it must not add files to the next message.
        self.generation = self.generation.wrapping_add(1);
        let files = self.chats.remove(chat).unwrap_or_default();
        let now = Instant::now();
        for file in &files {
            if let Some(image) = self.images.remove(&file.file_path) {
                self.submitted_images.push(SubmittedImage {
                    _path: image,
                    seen_busy: false,
                    submitted_at: now,
                });
            }
        }
        files
    }

    pub fn reconcile_busy(&mut self, busy: bool) {
        if busy {
            for image in &mut self.submitted_images {
                image.seen_busy = true;
            }
        } else {
            let now = Instant::now();
            self.submitted_images.retain(|image| {
                !image.seen_busy
                    && now.saturating_duration_since(image.submitted_at) < SUBMITTED_IMAGE_IDLE_TTL
            });
        }
    }

    pub fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.chats.clear();
        self.images.clear();
        self.submitted_images.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[test]
    fn send_and_clear_end_the_draft_even_without_attachments() {
        let mut drafts = AttachmentDrafts::default();
        let before_send = drafts.generation();
        assert!(drafts.take("text-only-chat").is_empty());
        assert_ne!(drafts.generation(), before_send);
        let before_clear = drafts.generation();
        drafts.clear();
        assert_ne!(drafts.generation(), before_clear);
    }

    #[test]
    fn owns_only_generated_images_and_prunes_submitted_temp_paths_after_upload_or_clear() {
        let original = NamedTempFile::new().unwrap();
        let image = NamedTempFile::new().unwrap().into_temp_path();
        let image_path = image.to_path_buf();
        let mut drafts = AttachmentDrafts::default();
        drafts.stage(
            "a",
            OutgoingAttachment {
                filename: "original".into(),
                file_path: original.path().to_string_lossy().into(),
            },
        );
        drafts.stage_image("a", image);
        drafts.remove("a", original.path().to_str().unwrap());
        assert!(original.path().exists());
        assert_eq!(drafts.take("a").len(), 1);
        // Unrelated non-busy snapshots before Core starts uploading keep the source alive.
        drafts.reconcile_busy(false);
        assert!(image_path.exists());
        // Busy transition marks ingestion in progress; completion prunes the TempPath.
        drafts.reconcile_busy(true);
        assert!(image_path.exists());
        drafts.reconcile_busy(false);
        assert!(
            !image_path.exists(),
            "completed upload must delete submitted clipboard PNG"
        );

        let image = NamedTempFile::new().unwrap().into_temp_path();
        let image_path = image.to_path_buf();
        drafts.stage_image("a", image);
        assert_eq!(drafts.take("a").len(), 1);
        drafts.clear();
        assert!(
            !image_path.exists(),
            "logout/clear must delete submitted clipboard PNGs"
        );

        let image = NamedTempFile::new().unwrap().into_temp_path();
        let image_path = image.to_path_buf();
        drafts.stage_image("a", image);
        drafts.remove("a", image_path.to_str().unwrap());
        assert!(
            !image_path.exists(),
            "removing an unsent screenshot cleans it up"
        );
    }
}
