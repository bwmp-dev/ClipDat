use std::sync::Arc;

use gpui::RenderImage;
use media::frame::Frame;

/// Grid cards are 220–400 px wide; decoded at this width they stay sharp without wasting memory.
pub const THUMBNAIL_WIDTH: u32 = 400;
pub const PREVIEW_WIDTH: u32 = 720;
pub const FILMSTRIP_WIDTH: u32 = 96;

pub fn to_image(frame: Frame) -> Arc<RenderImage> {
    // gpui's image frames carry BGRA bytes despite the RGBA type name.
    let buffer = image::RgbaImage::from_raw(frame.width, frame.height, frame.bgra)
        .expect("decoded frames always hold width × height × 4 bytes");
    Arc::new(RenderImage::new([image::Frame::new(buffer)]))
}
