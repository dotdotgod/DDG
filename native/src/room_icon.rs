use ddg_agents_proto::host::RoomIconMeta;
pub(crate) use ddg_room_image::{valid_meta, verify_download};
use gpui::RenderImage;
use image::RgbaImage;
use std::{path::Path, sync::Arc};
use unicode_segmentation::UnicodeSegmentation;

const COLORS: [u32; 8] = [
    0x3b6de0, 0xc03d78, 0x15816c, 0xb8531b, 0x6d56d8, 0x238247, 0xb54556, 0x20799a,
];

pub(crate) fn initial(label: &str) -> String {
    label
        .trim()
        .graphemes(true)
        .find(|g| !g.chars().all(|c| c.is_whitespace() || c.is_control()))
        .map_or_else(|| "?".into(), str::to_uppercase)
}

pub(crate) fn color(room_id: &str) -> u32 {
    let hash = room_id.bytes().fold(0xcbf29ce484222325_u64, |h, byte| {
        (h ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    COLORS[(hash % COLORS.len() as u64) as usize]
}

pub(crate) struct PreparedRoomIcon {
    pub png: Vec<u8>,
    pub meta: RoomIconMeta,
    pub preview: Arc<RenderImage>,
}

pub(crate) fn read(path: &Path) -> Result<PreparedRoomIcon, &'static str> {
    let icon = ddg_room_image::read(path)?;
    Ok(PreparedRoomIcon {
        png: icon.png,
        meta: icon.meta,
        preview: downloaded(icon.preview_bgra),
    })
}

pub(crate) fn downloaded(pixels: RgbaImage) -> Arc<RenderImage> {
    Arc::new(RenderImage::new([image::Frame::new(pixels)]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_grapheme_and_stable_accessible_palette() {
        fn luminance(color: u32) -> f64 {
            [(16, 0.2126), (8, 0.7152), (0, 0.0722)]
                .into_iter()
                .map(|(shift, weight)| {
                    let v = f64::from((color >> shift) & 255) / 255.;
                    weight
                        * if v <= 0.04045 {
                            v / 12.92
                        } else {
                            ((v + 0.055) / 1.055).powf(2.4)
                        }
                })
                .sum()
        }
        for (label, expected) in [
            (" h3", "H"),
            ("닥터", "닥"),
            ("\0 \t지", "지"),
            ("e\u{301}x", "E\u{301}"),
            ("👩‍💻 project", "👩‍💻"),
            ("  \n\0", "?"),
        ] {
            assert_eq!(initial(label), expected);
        }
        assert_eq!(color("hello"), COLORS[3]); // FNV-1a("hello") = a430d84680aabd0b
        for color in COLORS {
            assert!(1.05 / (luminance(color) + 0.05) >= 4.5);
            assert!((luminance(color) + 0.05) / (luminance(0x1e1e1e) + 0.05) >= 3.0);
        }
    }
}
