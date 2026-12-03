use base64::{engine::general_purpose::STANDARD, Engine as _};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::{Component, Path};
use std::sync::LazyLock;

const MAX_INPUT: usize = crate::protocol::MAX_CLIPBOARD_IMAGE_PAYLOAD;
const MAX_PNG: usize = 64 * 1024;
pub(super) const MAX_IMAGES: usize = 16;

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatImage {
    pub(crate) png_base64: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl ChatImage {
    pub(crate) const MAX_EDGE: u32 = 384;

    pub(crate) fn decode_preview(&self) -> Option<DynamicImage> {
        if !(1..=Self::MAX_EDGE).contains(&self.width)
            || !(1..=Self::MAX_EDGE).contains(&self.height)
            || self.png_base64.len() > MAX_PNG.div_ceil(3) * 4
        {
            return None;
        }
        let bytes = STANDARD.decode(&self.png_base64).ok()?;
        if bytes.len() > MAX_PNG {
            return None;
        }
        let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
        let mut limits = Limits::default();
        limits.max_image_width = Some(Self::MAX_EDGE);
        limits.max_image_height = Some(Self::MAX_EDGE);
        limits.max_alloc = Some(8 * 1024 * 1024);
        reader.limits(limits);
        let decoder = reader.into_decoder().ok()?;
        if decoder.dimensions() != (self.width, self.height) {
            return None;
        }
        DynamicImage::from_decoder(decoder).ok()
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_INPUT {
            return None;
        }
        let format = image::guess_format(bytes).ok()?;
        if !matches!(
            format,
            ImageFormat::Png
                | ImageFormat::Jpeg
                | ImageFormat::WebP
                | ImageFormat::Gif
                | ImageFormat::Bmp
        ) {
            return None;
        }
        let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
        let mut limits = Limits::default();
        limits.max_image_width = Some(16384);
        limits.max_image_height = Some(16384);
        limits.max_alloc = Some(96 * 1024 * 1024);
        reader.limits(limits);
        let decoder = reader.into_decoder().ok()?;
        let (width, height) = decoder.dimensions();
        if width == 0
            || height == 0
            || u64::from(width) * u64::from(height) > 24_000_000
            || decoder.total_bytes() > 96 * 1024 * 1024
        {
            return None;
        }
        let mut image = DynamicImage::from_decoder(decoder).ok()?;
        let mut edge = width.max(height).min(Self::MAX_EDGE);
        loop {
            if image.width().max(image.height()) > edge {
                image = image.thumbnail(edge, edge);
            }
            let mut png = Cursor::new(Vec::new());
            DynamicImage::ImageRgba8(image.to_rgba8())
                .write_to(&mut png, ImageFormat::Png)
                .ok()?;
            if png.get_ref().len() <= MAX_PNG {
                return Some(Self {
                    png_base64: STANDARD.encode(png.into_inner()),
                    width: image.width(),
                    height: image.height(),
                });
            }
            edge /= 2;
        }
    }

    fn from_base64(data: &str) -> Option<Self> {
        let data = data.trim();
        if data.len() > MAX_INPUT.div_ceil(3) * 4 {
            return None;
        }
        Self::from_bytes(&STANDARD.decode(data).ok()?)
    }

    fn from_url(url: &str) -> Option<Self> {
        let (mime, data) = url.strip_prefix("data:image/")?.split_once(',')?;
        mime.ends_with(";base64").then(|| Self::from_base64(data))?
    }
}

pub(super) struct ImagePaths<'a> {
    pub cwd: Option<&'a Path>,
    pub codex_thread: Option<(&'a Path, &'a str)>,
}

impl ImagePaths<'_> {
    fn local(&self, value: &str, staged: bool) -> Option<ChatImage> {
        if value.len() > 4096 || value.contains("://") {
            return None;
        }
        let input = Path::new(value);
        let joined;
        let path = if input.is_absolute() {
            input
        } else {
            joined = self.cwd?.join(input);
            &joined
        };
        if staged {
            let staging = crate::server::clipboard_image::staging_dir();
            if path.starts_with(&staging) {
                return read_under(&staging, path);
            }
        }
        if let Some((home, id)) = self.codex_thread {
            if let Ok(relative) = path.strip_prefix(home) {
                let expected = Path::new("generated_images").join(id);
                return relative
                    .starts_with(expected)
                    .then(|| read_under(home, path))?;
            }
        }
        let cwd = self
            .cwd
            .filter(|p| p.is_absolute() && p.parent().is_some())?;
        // A shell started in the account home does not establish a project boundary.
        if Some(cwd) == std::env::home_dir().as_deref() {
            return None;
        }
        read_under(cwd, path)
    }

    pub fn block(&self, block: &Value) -> Option<ChatImage> {
        let image = match block["type"].as_str()? {
            "image" | "Image" | "input_image" | "output_image" => {
                if block["source"]["type"] == "base64" {
                    block["source"]["data"]
                        .as_str()
                        .and_then(ChatImage::from_base64)
                } else {
                    block["image_url"]
                        .as_str()
                        .or_else(|| block["image_url"]["url"].as_str())
                        .or_else(|| block["url"].as_str())
                        .and_then(ChatImage::from_url)
                        .or_else(|| block["data"].as_str().and_then(ChatImage::from_base64))
                }
            }
            "local_image" | "localImage" | "LocalImage" => {
                block["path"].as_str().and_then(|p| self.local(p, true))
            }
            _ => return None,
        };
        Some(image.unwrap_or_default())
    }

    pub fn blocks(&self, content: &Value) -> Vec<ChatImage> {
        content
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|block| self.block(block))
            .take(MAX_IMAGES)
            .collect()
    }

    pub fn legacy(&self, payload: &Value) -> Vec<ChatImage> {
        let inline = payload["images"].as_array().into_iter().flatten().map(|v| {
            v.as_str()
                .and_then(ChatImage::from_url)
                .or_else(|| self.block(v))
                .unwrap_or_default()
        });
        let local = payload["local_images"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| {
                v.as_str()
                    .and_then(|p| self.local(p, true))
                    .unwrap_or_default()
            });
        inline.chain(local).take(MAX_IMAGES).collect()
    }

    pub fn generated(&self, item: &Value) -> ChatImage {
        item["result"]
            .as_str()
            .filter(|s| !s.is_empty())
            .and_then(|s| {
                if s.starts_with("data:") {
                    ChatImage::from_url(s)
                } else {
                    ChatImage::from_base64(s)
                }
            })
            .or_else(|| {
                item["saved_path"]
                    .as_str()
                    .or_else(|| item["savedPath"].as_str())
                    .and_then(|p| self.local(p, false))
            })
            .unwrap_or_default()
    }

    pub fn markdown(&self, text: &mut String, images: &mut Vec<ChatImage>) {
        static LINK: LazyLock<regex::Regex> = LazyLock::new(|| {
            // Code examples can contain literal image syntax. Leave them intact.
            regex::Regex::new(concat!(
                r"(?s:\x60{3}.*?(?:\x60{3}|\z)|~~~.*?(?:~~~|\z))|\x60[^\x60\n]+\x60|",
                r"!\[([^\]\n]{0,256})\]\((?:<([^>\n]+)>|((?:[^()\n]|\([^()\n]*\))+))\)"
            ))
            .unwrap()
        });
        if !text.contains("![") {
            return;
        }
        let mut candidates = 0;
        let replaced = LINK.replace_all(text, |m: &regex::Captures| {
            let Some(link) = m.get(2).or_else(|| m.get(3)) else {
                return m[0].to_owned();
            };
            let url = link.as_str().trim();
            candidates += 1;
            if images.len() >= MAX_IMAGES || candidates > 64 {
                return if url.starts_with("data:image/") {
                    m[1].to_owned()
                } else {
                    m[0].to_owned()
                };
            }
            let preview = if url.starts_with("data:image/") {
                Some(ChatImage::from_url(url).unwrap_or_default())
            } else {
                self.local(url, false)
            };
            if let Some(image) = preview {
                images.push(image);
                m[1].to_owned()
            } else {
                m[0].to_owned()
            }
        });
        *text = replaced.into_owned();
    }
}

// Remove a native attachment marker and its adjacent separator. All other
// spaces, including indentation and newlines, belong to the user.
pub(super) fn remove_marker(text: &mut String, start: usize, mut end: usize) {
    if (start == 0 || text[..start].ends_with(' ')) && text[end..].starts_with(' ') {
        end += 1;
    }
    text.replace_range(start..end, "");
}

fn read_under(root: &Path, path: &Path) -> Option<ChatImage> {
    let relative = if path.is_absolute() {
        path.strip_prefix(root).ok()?
    } else {
        path
    };
    let extension = relative.extension()?.to_str()?;
    if !["png", "jpg", "jpeg", "webp", "gif", "bmp"]
        .iter()
        .any(|ext| extension.eq_ignore_ascii_case(ext))
    {
        return None;
    }
    if relative.as_os_str().is_empty()
        || !relative.components().all(|c| match c {
            Component::CurDir => true,
            Component::Normal(name) => !name.to_string_lossy().starts_with('.'),
            _ => false,
        })
    {
        return None;
    }
    read_thumbnail(open_beneath(root, relative)?)
}

// agy copies user media to a private directory under the bound conversation.
// Open the fixed directory relative to the conversation, rejecting symlinks.
pub(super) fn agy_upload(conversation: &Path, uri: &str) -> Option<ChatImage> {
    let path = Path::new(uri);
    let filename = path.file_name()?.to_str()?;
    let uploads = conversation.join(".user_uploaded");
    if !filename.starts_with("uploaded_media_") || !path.is_absolute() {
        return None;
    }
    let parent = path.parent()?;
    if parent != uploads && parent.canonicalize().ok()? != uploads.canonicalize().ok()? {
        return None;
    }
    let relative = Path::new(".user_uploaded").join(filename);
    read_thumbnail(open_beneath(conversation, &relative)?)
}

fn read_thumbnail(file: File) -> Option<ChatImage> {
    let metadata = file.metadata().ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return None;
        }
    }
    if !metadata.is_file() || metadata.len() > MAX_INPUT as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_INPUT as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    ChatImage::from_bytes(&bytes)
}

// Walk relative to an open directory so an agent cannot replace an intermediate
// directory with a symlink between the containment check and the read.
#[cfg(unix)]
fn open_beneath(root: &Path, relative: &Path) -> Option<File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let mut file = File::open(root).ok()?;
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let name = CString::new(component.as_os_str().as_bytes()).ok()?;
        let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        if components.peek().is_some() {
            flags |= libc::O_DIRECTORY;
        }
        let fd = unsafe { libc::openat(file.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return None;
        }
        file = unsafe { File::from_raw_fd(fd) };
    }
    Some(file)
}

#[cfg(not(unix))]
fn open_beneath(root: &Path, relative: &Path) -> Option<File> {
    let root = root.canonicalize().ok()?;
    let path = root.join(relative).canonicalize().ok()?;
    path.starts_with(&root).then(|| File::open(path).ok())?
}

#[cfg(test)]
pub(super) const SAMPLE_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAABCAYAAAD0In+KAAAADklEQVR4nGP4z8DwHwQBEPgD/U6VwW8AAAAASUVORK5CYII=";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_decodes_first_frame_and_rejects_corrupt_inputs() {
        let original = STANDARD.decode(SAMPLE_PNG).unwrap();
        let image = ChatImage::from_bytes(&original).unwrap();
        assert_eq!((image.width, image.height), (2, 1));
        assert!(image.decode_preview().is_some());
        assert!(ChatImage::from_bytes(&original[..20]).is_none());
        let src = image::load_from_memory(&original).unwrap();
        for format in [
            ImageFormat::Jpeg,
            ImageFormat::Gif,
            ImageFormat::WebP,
            ImageFormat::Bmp,
        ] {
            let mut buffer = Cursor::new(Vec::new());
            DynamicImage::ImageRgb8(src.to_rgb8())
                .write_to(&mut buffer, format)
                .unwrap();
            let image = ChatImage::from_bytes(buffer.get_ref()).unwrap();
            assert_eq!((image.width, image.height), (2, 1));
            assert!(image.decode_preview().is_some());
        }
    }

    #[test]
    fn markdown_renders_project_images_and_preserves_text_and_external_links() {
        let temp = tempfile::tempdir().unwrap();
        let bytes = STANDARD.decode(SAMPLE_PNG).unwrap();
        let project = temp.path().join("workspace");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(project.join("image file.png"), &bytes).unwrap();
        std::fs::write(temp.path().join("private.png"), &bytes).unwrap();
        std::fs::write(project.join(".private.png"), &bytes).unwrap();
        let paths = ImagePaths {
            cwd: Some(&project),
            codex_thread: None,
        };
        let mut images = Vec::new();
        let mut text = "图例 ![预览](<image file.png>) ![不可见](../private.png) ![链接](https://example.org/a.png)".to_owned();
        paths.markdown(&mut text, &mut images);
        assert_eq!(images.len(), 1);
        assert_eq!(
            text,
            "图例 预览 ![不可见](../private.png) ![链接](https://example.org/a.png)"
        );
        let mut example = "\x60![example](<image file.png>)\x60".to_owned();
        paths.markdown(&mut example, &mut images);
        assert_eq!(images.len(), 1);
        assert!(example.contains("![example]"));
        assert!(paths.local("./image file.png", false).is_some());
        assert!(paths.local(".private.png", false).is_none());
        assert!(paths
            .local(temp.path().join("private.png").to_str().unwrap(), false)
            .is_none());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(temp.path(), project.join("escape")).unwrap();
            std::os::unix::fs::symlink(temp.path().join("private.png"), project.join("link.png"))
                .unwrap();
            assert!(paths.local("escape/private.png", false).is_none());
            assert!(paths.local("link.png", false).is_none());
        }
    }
}
