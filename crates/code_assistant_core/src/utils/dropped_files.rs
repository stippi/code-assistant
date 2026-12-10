//! Files the user drops on the chat. Small text files and images the model
//! can look at become attachments, so their content goes along with the
//! message. Anything else (folders, documents, large or binary files) is
//! named by its path in the message text; the agent opens it with its own
//! tools when it needs it.

use crate::persistence::DraftAttachment;
use base64::Engine as _;
use std::path::Path;

/// Text files up to this size are attached with their content.
pub const MAX_ATTACHED_TEXT_BYTES: u64 = 200 * 1024;

/// Images up to this size are attached (and scaled down when sent).
pub const MAX_ATTACHED_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

/// What a dropped file turns into.
#[derive(Debug, Clone, PartialEq)]
pub enum DroppedFile {
    /// Attached to the draft with its content.
    Attachment(DraftAttachment),
    /// Mentioned in the message by this path.
    Reference(String),
}

/// The MIME type of an image the model accepts directly, by extension.
pub fn image_mime_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// Turn the dropped file at `path` into an attachment or a reference.
/// `label` names it for the model: the path relative to the project for a
/// project file, otherwise the absolute path. Reads the file, so call it off
/// the UI thread.
pub fn prepare_dropped_file(path: &Path, label: &str) -> DroppedFile {
    attachment_for(path, label).map_or_else(
        || DroppedFile::Reference(label.to_owned()),
        DroppedFile::Attachment,
    )
}

fn attachment_for(path: &Path, label: &str) -> Option<DraftAttachment> {
    let metadata = path.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    if let Some(mime_type) = image_mime_type(path) {
        if metadata.len() > MAX_ATTACHED_IMAGE_BYTES {
            return None;
        }
        let bytes = std::fs::read(path).ok()?;
        return Some(DraftAttachment::Image {
            content: base64::engine::general_purpose::STANDARD.encode(bytes),
            mime_type: mime_type.to_owned(),
            width: None,
            height: None,
        });
    }
    if metadata.len() > MAX_ATTACHED_TEXT_BYTES || !fs_explorer::encoding::is_text_file(path) {
        return None;
    }
    let (content, _) = fs_explorer::encoding::read_file_with_encoding(path).ok()?;
    Some(DraftAttachment::File {
        content,
        filename: label.to_owned(),
        mime_type: "text/plain".to_owned(),
    })
}

/// The text that mentions referenced files in a message: each path in
/// backticks, separated by spaces.
pub fn mention(labels: &[String]) -> String {
    labels
        .iter()
        .map(|label| format!("`{label}`"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn attaches_small_text_files_with_their_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.md");
        fs::write(&file, "# Notes\n").unwrap();
        assert_eq!(
            prepare_dropped_file(&file, "docs/notes.md"),
            DroppedFile::Attachment(DraftAttachment::File {
                content: "# Notes\n".into(),
                filename: "docs/notes.md".into(),
                mime_type: "text/plain".into(),
            })
        );
    }

    #[test]
    fn attaches_images_the_model_accepts() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("shot.PNG");
        fs::write(&file, [137u8, 80, 78, 71]).unwrap();
        match prepare_dropped_file(&file, "shot.PNG") {
            DroppedFile::Attachment(DraftAttachment::Image {
                content, mime_type, ..
            }) => {
                assert_eq!(mime_type, "image/png");
                assert_eq!(content, "iVBORw==");
            }
            other => panic!("expected an image attachment, got {other:?}"),
        }
    }

    #[test]
    fn references_folders_binaries_documents_and_large_files() {
        let dir = tempfile::tempdir().unwrap();
        let reference = |path: &Path| prepare_dropped_file(path, "x");
        let expected = DroppedFile::Reference("x".into());

        assert_eq!(reference(dir.path()), expected);

        let binary = dir.path().join("data.bin");
        fs::write(&binary, [0u8, 159, 146, 150, 0, 1]).unwrap();
        assert_eq!(reference(&binary), expected);

        let pdf = dir.path().join("spec.pdf");
        fs::write(&pdf, b"%PDF-1.7\n\0\0binary").unwrap();
        assert_eq!(reference(&pdf), expected);

        let large = dir.path().join("big.txt");
        fs::write(&large, vec![b'a'; MAX_ATTACHED_TEXT_BYTES as usize + 1]).unwrap();
        assert_eq!(reference(&large), expected);

        assert_eq!(reference(&dir.path().join("missing.txt")), expected);
    }

    #[test]
    fn mentions_paths_in_backticks() {
        assert_eq!(
            mention(&["a.pdf".into(), "docs/b c".into()]),
            "`a.pdf` `docs/b c`"
        );
    }
}
