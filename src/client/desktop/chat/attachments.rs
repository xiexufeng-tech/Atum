use super::*;
use crate::client::chat_images::{check_add, load_paths, DraftAttachment};
use crate::codex_transcript::ChatImage;
use crate::protocol::{MAX_CHAT_ATTACHMENTS, MAX_CLIPBOARD_IMAGE_PAYLOAD};
use gpui::{img, ClipboardEntry, PathPromptOptions, RenderImage};
use std::path::PathBuf;
use std::sync::Arc;

pub(super) struct MessageRow {
    pub message: ChatMessage,
    pub previews: Vec<Entity<Preview>>,
}

impl MessageRow {
    pub fn update(previous: Vec<Self>, messages: Vec<ChatMessage>, cx: &mut App) -> Vec<Self> {
        let mut previous = previous.into_iter();
        messages
            .into_iter()
            .map(|message| {
                let previews = match previous.next() {
                    Some(row) if row.message.images == message.images => row.previews,
                    _ => message
                        .images
                        .iter()
                        .map(|image| Preview::load(image, 240., 180., cx))
                        .collect(),
                };
                Self { message, previews }
            })
            .collect()
    }
}

/// Each view owns its texture. Hiding a conversation or removing a draft image releases it.
pub(super) struct Preview {
    image: Option<Arc<RenderImage>>,
    width: f32,
    height: f32,
    loading: bool,
}

impl Preview {
    fn load(source: &ChatImage, max_w: f32, max_h: f32, cx: &mut App) -> Entity<Self> {
        cx.new(|cx: &mut Context<Self>| {
            let valid = source.width > 0 && source.height > 0 && !source.png_base64.is_empty();
            let scale = (max_w / source.width.max(1) as f32)
                .min(max_h / source.height.max(1) as f32)
                .min(1.);
            if valid {
                let source = source.clone();
                let decode = cx
                    .background_executor()
                    .spawn(async move { decode_preview(&source) });
                cx.spawn(async move |this, cx| {
                    let image = decode.await;
                    let _ = this.update(cx, |view, cx| {
                        view.image = image;
                        view.loading = false;
                        cx.notify();
                    });
                })
                .detach();
            }
            cx.on_release(|view, cx| {
                if let Some(image) = view.image.take() {
                    cx.drop_image(image, None);
                }
            })
            .detach();
            Self {
                width: (source.width as f32 * scale).max(1.),
                height: (source.height as f32 * scale).max(1.),
                image: None,
                loading: valid,
            }
        })
    }
}

fn decode_preview(source: &ChatImage) -> Option<Arc<RenderImage>> {
    let mut pixels = source.decode_preview()?.into_rgba8();
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}

impl Render for Preview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let container = div()
            .max_w_full()
            .overflow_hidden()
            .text_size(px(11.))
            .text_color(rgb(0xaaaaaa));
        if let Some(image) = &self.image {
            container.child(
                img(image.clone())
                    .w(px(self.width))
                    .max_w_full()
                    .h(px(self.height)),
            )
        } else if self.loading {
            container
                .w(px(self.width))
                .h(px(self.height))
                .bg(rgb(0x303030))
        } else {
            container.child("图片预览不可用")
        }
    }
}

#[derive(Default)]
pub(super) struct Attachments {
    pub items: Vec<DraftAttachment>,
    previews: Vec<Option<Entity<Preview>>>,
    pub loading: bool,
}

impl Attachments {
    pub(super) fn clear(&mut self) {
        self.items.clear();
        self.previews.clear();
    }
}

impl Chat {
    fn can_attach(&self) -> bool {
        self.pending.is_none()
            && self.question.is_none()
            && !self.attachments.loading
            && !self.target.binding.is_empty()
    }

    pub(super) fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };
        if let Some(text) = clipboard.text() {
            self.replace_editor_text(None, &text);
            return;
        }
        if !self.can_attach() {
            return;
        }
        let images: Vec<_> = clipboard
            .into_entries()
            .filter_map(|entry| match entry {
                ClipboardEntry::Image(image) => Some(image),
                _ => None,
            })
            .collect();
        if images.is_empty() {
            return;
        }
        let available = MAX_CHAT_ATTACHMENTS.saturating_sub(self.attachments.items.len());
        if images.len() > available {
            self.error = Some(format!("每条消息最多添加 {MAX_CHAT_ATTACHMENTS} 个附件。"));
            return;
        }
        self.attachments.loading = true;
        let load = cx.background_executor().spawn(async move {
            images
                .into_iter()
                .map(|image| {
                    #[cfg(target_os = "macos")]
                    if image.format == gpui::ImageFormat::Tiff {
                        let png = crate::platform::read_clipboard_image()
                            .ok_or_else(|| "无法读取剪贴板图片。".to_owned())?;
                        return DraftAttachment::new(&png.bytes);
                    }
                    DraftAttachment::new(&image.bytes)
                })
                .collect()
        });
        self.finish_attachment_load(load, cx);
    }

    fn choose_files(&mut self, cx: &mut Context<Self>) {
        if !self.can_attach() {
            return;
        }
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("添加附件".into()),
        });
        let available = MAX_CHAT_ATTACHMENTS.saturating_sub(self.attachments.items.len());
        let remaining_bytes = MAX_CLIPBOARD_IMAGE_PAYLOAD.saturating_sub(
            self.attachments
                .items
                .iter()
                .map(|image| image.byte_len)
                .sum(),
        );
        self.attachments.loading = true;
        let load = cx.background_executor().spawn(async move {
            match selection
                .await
                .map_err(|_| "无法打开文件选择器。".to_owned())?
                .map_err(|e| format!("无法选择附件：{e}"))?
            {
                Some(paths) => load_paths(&paths, available, remaining_bytes),
                None => Ok(Vec::new()),
            }
        });
        self.finish_attachment_load(load, cx);
    }

    pub(super) fn drop_files(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if !self.can_attach() {
            return;
        }
        let available = MAX_CHAT_ATTACHMENTS.saturating_sub(self.attachments.items.len());
        let remaining = MAX_CLIPBOARD_IMAGE_PAYLOAD.saturating_sub(
            self.attachments
                .items
                .iter()
                .map(|item| item.byte_len)
                .sum(),
        );
        self.attachments.loading = true;
        let task = cx
            .background_executor()
            .spawn(async move { load_paths(&paths, available, remaining) });
        self.finish_attachment_load(task, cx);
    }

    fn finish_attachment_load(
        &mut self,
        load: gpui::Task<Result<Vec<DraftAttachment>, String>>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |chat, cx| {
            let result = load.await;
            let _ = chat.update(cx, |chat, cx| {
                let draft = &mut chat.attachments;
                draft.loading = false;
                match result.and_then(|images| {
                    check_add(&draft.items, &images)?;
                    Ok(images)
                }) {
                    Ok(images) if !images.is_empty() => {
                        draft.previews.extend(images.iter().map(|item| {
                            item.preview
                                .as_ref()
                                .map(|image| Preview::load(image, 58., 48., cx))
                        }));
                        draft.items.extend(images);
                        chat.error = None;
                    }
                    Ok(_) => (),
                    Err(error) => chat.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn attach_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let enabled = self.can_attach() && self.attachments.items.len() < MAX_CHAT_ATTACHMENTS;
        div()
            .id("attach-files")
            .flex_none()
            .px(px(5.))
            .py(px(2.))
            .rounded_sm()
            .border_1()
            .border_color(rgb(0x565656))
            .text_size(px(12.))
            .text_color(rgb(if enabled { 0xdddddd } else { 0x888888 }))
            .child(if self.attachments.loading {
                "读取中"
            } else {
                "＋"
            })
            .when(enabled, |button| {
                button
                    .cursor_pointer()
                    .on_click(cx.listener(|chat, _, window, cx| {
                        chat.focus.focus(window);
                        chat.choose_files(cx);
                    }))
            })
    }

    pub(super) fn attachment_strip(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let enabled = self.can_attach();
        let mut strip = div()
            .id("draft-images")
            .flex_none()
            .flex()
            .gap(px(6.))
            .px(px(9.))
            .py(px(4.))
            .overflow_x_scroll();
        for (index, preview) in self.attachments.previews.iter().enumerate() {
            strip = strip.child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .items_center()
                    .when_some(preview.clone(), |card, preview| card.child(preview))
                    .child(self.attachments.items[index].label())
                    .child(
                        div()
                            .id(("remove-image", index))
                            .text_size(px(11.))
                            .text_color(rgb(0xbbbbbb))
                            .child("移除")
                            .when(enabled, |button| {
                                button.cursor_pointer().on_click(cx.listener(
                                    move |chat, _, _, cx| {
                                        if chat.can_attach() && index < chat.attachments.items.len()
                                        {
                                            chat.attachments.items.remove(index);
                                            chat.attachments.previews.remove(index);
                                            chat.error = None;
                                            cx.notify();
                                        }
                                    },
                                ))
                            }),
                    ),
            );
        }
        strip
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use std::io::Cursor;

    #[test]
    fn displays_png_previews_and_rejects_mismatched_dimensions() {
        let mut png = Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(2, 1, image::Rgba([200, 10, 5, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let mut preview = ChatImage {
            png_base64: STANDARD.encode(png.into_inner()),
            width: 2,
            height: 1,
        };
        let rendered = decode_preview(&preview).unwrap();
        assert_eq!(
            rendered.as_bytes(0).unwrap(),
            &[5, 10, 200, 255, 5, 10, 200, 255]
        );
        preview.width = 1;
        assert!(decode_preview(&preview).is_none());
        preview.width = ChatImage::MAX_EDGE + 1;
        assert!(decode_preview(&preview).is_none());
    }
}
