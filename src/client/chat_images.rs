use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD, Engine};

use crate::codex_transcript::ChatImage;
use crate::protocol::{
    ChatAttachmentKind, ChatAttachmentUpload, MAX_CHAT_ATTACHMENTS, MAX_CLIPBOARD_IMAGE_PAYLOAD,
};

const SIZE_ERROR: &str = "附件合计不能超过 16 MiB。";
const COUNT_ERROR: &str = "每条消息最多添加 4 个附件。";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DraftAttachment {
    pub upload: ChatAttachmentUpload,
    pub preview: Option<ChatImage>,
    pub byte_len: usize,
}

impl DraftAttachment {
    pub fn new(bytes: &[u8]) -> Result<Self, String> {
        Self::from_bytes("剪贴板图片", bytes, true)
    }

    fn from_bytes(name: &str, bytes: &[u8], image: bool) -> Result<Self, String> {
        if bytes.len() > MAX_CLIPBOARD_IMAGE_PAYLOAD {
            return Err(SIZE_ERROR.into());
        }
        let preview = if image {
            Some(
                ChatImage::from_bytes(bytes)
                    .ok_or("无法预览图片。请选择有效的 PNG、JPEG、WebP、GIF 或 BMP 文件。")?,
            )
        } else {
            None
        };
        Ok(Self {
            upload: ChatAttachmentUpload {
                name: name.into(),
                kind: if image {
                    ChatAttachmentKind::Image
                } else {
                    ChatAttachmentKind::File
                },
                data_base64: STANDARD.encode(bytes),
            },
            preview,
            byte_len: bytes.len(),
        })
    }

    pub fn from_path(path: &Path, remaining: usize) -> Result<Self, String> {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("文件名无效。")?;
        crate::protocol::validate_attachment_name(name)?;
        let metadata = path
            .metadata()
            .map_err(|e| format!("无法读取 {name}：{e}"))?;
        if !metadata.is_file() {
            return Err("请选择普通文件。".into());
        }
        if metadata.len() > remaining as u64 {
            return Err(SIZE_ERROR.into());
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = options
            .open(path)
            .map_err(|e| format!("无法打开 {name}：{e}"))?;
        if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
            return Err("请选择普通文件。".into());
        }
        use crate::platform::{read_limited_reader, LimitedRead};
        let bytes = match read_limited_reader(file, remaining)
            .map_err(|e| format!("无法读取 {name}：{e}"))?
        {
            LimitedRead::Complete(bytes) => bytes,
            LimitedRead::Empty => Vec::new(),
            LimitedRead::Oversized => return Err(SIZE_ERROR.into()),
        };
        let extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default();
        let image = ["png", "jpg", "jpeg", "gif", "bmp", "webp"]
            .iter()
            .any(|e| extension.eq_ignore_ascii_case(e))
            || matches!(
                image::guess_format(&bytes),
                Ok(image::ImageFormat::Png
                    | image::ImageFormat::Jpeg
                    | image::ImageFormat::Gif
                    | image::ImageFormat::WebP
                    | image::ImageFormat::Bmp)
            );
        Self::from_bytes(name, &bytes, image)
    }

    pub(crate) fn label(&self) -> String {
        format!("{} · {} B", self.upload.name, self.byte_len)
    }
}

pub(crate) fn check_add(
    existing: &[DraftAttachment],
    additional: &[DraftAttachment],
) -> Result<(), String> {
    if existing.len() + additional.len() > MAX_CHAT_ATTACHMENTS {
        return Err(COUNT_ERROR.into());
    }
    if existing
        .iter()
        .chain(additional)
        .map(|item| item.byte_len)
        .sum::<usize>()
        > MAX_CLIPBOARD_IMAGE_PAYLOAD
    {
        return Err(SIZE_ERROR.into());
    }
    Ok(())
}

pub(crate) fn load_paths(
    paths: &[PathBuf],
    available: usize,
    mut remaining: usize,
) -> Result<Vec<DraftAttachment>, String> {
    if paths.len() > available {
        return Err(COUNT_ERROR.into());
    }
    paths
        .iter()
        .map(|path| {
            let item = DraftAttachment::from_path(path, remaining)?;
            remaining -= item.byte_len;
            Ok(item)
        })
        .collect()
}

pub(crate) fn uploads_from_paths(paths: &[PathBuf]) -> Result<Vec<ChatAttachmentUpload>, String> {
    Ok(
        load_paths(paths, MAX_CHAT_ATTACHMENTS, MAX_CLIPBOARD_IMAGE_PAYLOAD)?
            .into_iter()
            .map(|item| item.upload)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn regular_files_keep_names_and_share_one_budget_with_images() {
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("资料.pdf");
        fs::write(&pdf, b"%PDF-1234").unwrap();
        let empty = dir.path().join("empty");
        fs::write(&empty, []).unwrap();
        let paths = [pdf.clone(), empty.clone()];
        assert!(load_paths(&paths, 1, 9).is_err());
        assert!(load_paths(&paths, 2, 8).is_err());
        let items = load_paths(&paths, 2, 9).unwrap();
        assert_eq!(items[0].label(), "资料.pdf · 9 B");
        assert_eq!(items[0].upload.kind, ChatAttachmentKind::File);
        assert_eq!(
            STANDARD.decode(&items[0].upload.data_base64).unwrap(),
            b"%PDF-1234"
        );
        assert!(items[1].upload.data_base64.is_empty());
        assert!(DraftAttachment::from_path(dir.path(), 9).is_err());
        let oversized = dir.path().join("large.dat");
        fs::File::create(&oversized)
            .unwrap()
            .set_len(MAX_CLIPBOARD_IMAGE_PAYLOAD as u64 + 1)
            .unwrap();
        assert!(uploads_from_paths(&[oversized]).is_err());
        assert!(uploads_from_paths(&vec![empty; 5]).is_err());
    }
}
