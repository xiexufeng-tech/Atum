use crate::kitty_graphics::output::DesktopImage;
use gpui::{point, px, size, Bounds, Pixels, Point, RenderImage, Window};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Layer {
    BelowBackground,
    BelowText,
    AboveText,
}

impl Layer {
    fn from_z(z: i32) -> Self {
        if z < i32::MIN / 2 {
            Self::BelowBackground
        } else if z < 0 {
            Self::BelowText
        } else {
            Self::AboveText
        }
    }
}

#[derive(Clone)]
pub(super) struct Sprite {
    bounds: [u32; 4],
    z: i32,
    image: Arc<RenderImage>,
}
#[derive(Hash, PartialEq, Eq)]
struct CacheKey {
    fingerprint: u64,
    format: u32,
    size: (u32, u32),
    crop: [u32; 4],
}
#[derive(Default)]
pub(super) struct Scene {
    cache: HashMap<CacheKey, Arc<RenderImage>>,
    pub(super) visible: Vec<Sprite>,
}
impl Scene {
    pub(super) fn update(&mut self, images: &[DesktopImage], window: &mut Window) {
        let mut previous = std::mem::take(&mut self.cache);
        self.visible.clear();
        for i in images {
            let k = CacheKey {
                fingerprint: i.fingerprint,
                format: i.format,
                size: i.image_size,
                crop: i.crop,
            };
            let image = self
                .cache
                .get(&k)
                .cloned()
                .or_else(|| previous.remove(&k))
                .or_else(|| decode(i));
            if let Some(image) = image {
                self.cache.insert(k, image.clone());
                self.visible.push(Sprite {
                    bounds: i.destination,
                    z: i.z,
                    image,
                });
            }
        }
        self.visible.sort_by_key(|sprite| sprite.z);
        for (_, unused) in previous {
            let _ = window.drop_image(unused);
        }
    }
}
fn decode(i: &DesktopImage) -> Option<Arc<RenderImage>> {
    let (width, height) = i.image_size;
    let n = (width as usize).checked_mul(height as usize)?;
    if n == 0 || n > 16 * 1024 * 1024 {
        return None;
    }
    let [x, y, w, h] = i.crop;
    if w == 0 || h == 0 || x.checked_add(w)? > width || y.checked_add(h)? > height {
        return None;
    }
    // Only copy pixels inside the crop. One image may be split into many
    // placements by panes, menus or a popup obscuring part of the image.
    let decoded;
    let (pixels, channels): (&[u8], usize) = match i.format {
        24 => (&i.pixels, 3),
        32 => (&i.pixels, 4),
        100 => {
            let reader = image::ImageReader::with_format(
                std::io::Cursor::new(&*i.pixels),
                image::ImageFormat::Png,
            );
            if reader.into_dimensions().ok()? != (width, height) {
                return None;
            }
            decoded = image::load_from_memory_with_format(&i.pixels, image::ImageFormat::Png)
                .ok()?
                .into_rgba8();
            (decoded.as_raw(), 4)
        }
        _ => return None,
    };
    if pixels.len() != n.checked_mul(channels)? {
        return None;
    }
    let mut bgra = Vec::with_capacity(w as usize * h as usize * 4);
    let stride = width as usize * channels;
    for row in pixels
        .chunks_exact(stride)
        .skip(y as usize)
        .take(h as usize)
    {
        let start = x as usize * channels;
        for p in row[start..start + w as usize * channels].chunks_exact(channels) {
            bgra.extend_from_slice(&[p[2], p[1], p[0], p.get(3).copied().unwrap_or(255)]);
        }
    }
    let crop = image::RgbaImage::from_raw(w, h, bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(crop)])))
}
pub(super) fn paint(sprites: &[Sprite], origin: Point<Pixels>, layer: Layer, window: &mut Window) {
    for sprite in sprites.iter().filter(|s| Layer::from_z(s.z) == layer) {
        let [x, y, w, h] = sprite.bounds;
        if w == 0 || h == 0 {
            continue;
        }
        let bounds = Bounds::new(
            origin + point(px(x as f32), px(y as f32)),
            size(px(w as f32), px(h as f32)),
        );
        let _ = window.paint_image(bounds, Default::default(), sprite.image.clone(), 0, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn kitty_z_orders_span_both_background_and_text() {
        assert_eq!(Layer::from_z(i32::MIN / 2 - 1), Layer::BelowBackground);
        assert_eq!(Layer::from_z(i32::MIN / 2), Layer::BelowText);
        assert_eq!(Layer::from_z(-1), Layer::BelowText);
        assert_eq!(Layer::from_z(0), Layer::AboveText);
    }

    #[test]
    fn native_image_crop_preserves_alpha_and_converts_rgba_to_bgra() {
        let mut image = DesktopImage {
            pixels: Arc::from([255, 0, 0, 255, 0, 101, 220, 128]),
            format: 32,
            image_size: (2, 1),
            fingerprint: 7,
            crop: [1, 0, 1, 1],
            destination: [2, 0, 9, 20],
            z: 0,
        };
        assert_eq!(
            decode(&image).unwrap().as_bytes(0).unwrap(),
            &[220, 101, 0, 128]
        );
        image.crop = [1, 0, 2, 1];
        assert!(decode(&image).is_none());
    }
}
