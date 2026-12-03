use std::path::Path;

use base64::{engine::general_purpose::STANDARD, Engine};

use crate::codex_transcript::ChatImage;
use crate::protocol::{ChatImageUpload, MAX_CHAT_IMAGES, MAX_CLIPBOARD_IMAGE_PAYLOAD};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DraftImage {
    pub upload: ChatImageUpload,
    pub preview: ChatImage,
    pub byte_len: usize,
}

impl DraftImage {
    pub fn new(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_CLIPBOARD_IMAGE_PAYLOAD {
            return Err("附件合计不能超过 16 MiB。".into());
        }
        let preview = ChatImage::from_bytes(bytes).ok_or_else(|| {
            "无法预览图片。请选择有效的 PNG、JPEG、WebP、GIF 或 BMP 文件。".to_owned()
        })?;
        Ok(Self {
            upload: ChatImageUpload {
                data_base64: STANDARD.encode(bytes),
            },
            preview,
            byte_len: bytes.len(),
        })
    }

    pub fn from_path(path: &Path) -> Result<Self, String> {
        let metadata = path.metadata().map_err(|e| format!("无法读取图片：{e}"))?;
        if !metadata.is_file() {
            return Err("请选择图片文件。".into());
        }
        let file = std::fs::File::open(path).map_err(|e| format!("无法打开图片：{e}"))?;
        use crate::platform::{read_limited_reader, LimitedRead};
        match read_limited_reader(file, MAX_CLIPBOARD_IMAGE_PAYLOAD)
            .map_err(|e| format!("无法读取图片：{e}"))?
        {
            LimitedRead::Complete(bytes) => Self::new(&bytes),
            LimitedRead::Oversized => Err("附件合计不能超过 16 MiB。".into()),
            LimitedRead::Empty => Err("图片文件为空。".into()),
        }
    }
}

pub(crate) fn check_add(existing: &[DraftImage], additional: &[DraftImage]) -> Result<(), String> {
    if existing.len() + additional.len() > MAX_CHAT_IMAGES {
        return Err(format!("每条消息最多附带 {MAX_CHAT_IMAGES} 张图片。"));
    }
    if existing
        .iter()
        .chain(additional)
        .map(|img| img.byte_len)
        .sum::<usize>()
        > MAX_CLIPBOARD_IMAGE_PAYLOAD
    {
        return Err("附件合计不能超过 16 MiB。".into());
    }
    Ok(())
}
