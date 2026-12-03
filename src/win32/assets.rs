use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// 内嵌应用主图标（`app.ico`）。
pub const APP_ICO_BYTES: &[u8] = include_bytes!("../../assets/app.ico");

/// 内嵌托盘常态图标（`tray-normal.png`）。
pub const TRAY_NORMAL_PNG_BYTES: &[u8] = include_bytes!("../../assets/tray-normal.png");

/// 内嵌托盘睡眠图标（`tray-sleeping.png`）。
pub const TRAY_SLEEPING_PNG_BYTES: &[u8] = include_bytes!("../../assets/tray-sleeping.png");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedRgba {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub fn decode_png_rgba(bytes: &[u8]) -> Result<DecodedRgba, String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("failed to read PNG header: {e}"))?;
    let mut buf = vec![0; reader.output_buffer_size().ok_or("PNG buffer size overflow")?];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("failed to decode PNG frame: {e}"))?;
    let frame = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => frame.to_vec(),
        png::ColorType::Rgb => frame
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|rgb| [rgb[0], rgb[1], rgb[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => frame
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|ga| [ga[0], ga[0], ga[0], ga[1]])
            .collect(),
        png::ColorType::Grayscale => frame.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        other => return Err(format!("unsupported decoded PNG color type: {other:?}")),
    };
    Ok(DecodedRgba {
        width: info.width,
        height: info.height,
        rgba,
    })
}

pub fn tray_normal_image() -> Result<Image, String> {
    let decoded = decode_png_rgba(TRAY_NORMAL_PNG_BYTES)?;
    Ok(Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        &decoded.rgba,
        decoded.width,
        decoded.height,
    )))
}

pub fn tray_sleeping_image() -> Result<Image, String> {
    let decoded = decode_png_rgba(TRAY_SLEEPING_PNG_BYTES)?;
    Ok(Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        &decoded.rgba,
        decoded.width,
        decoded.height,
    )))
}

/// 校验 ICO 容器头与首帧载荷（支持 PNG-in-ICO 或 BMP/DIB-in-ICO）。
pub fn is_valid_ico(bytes: &[u8]) -> bool {
    if bytes.len() < 22 {
        return false;
    }
    let reserved = u16::from_le_bytes([bytes[0], bytes[1]]);
    let ico_type = u16::from_le_bytes([bytes[2], bytes[3]]);
    let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 {
        return false;
    }
    let dir_end = 6 + count * 16;
    if bytes.len() < dir_end {
        return false;
    }
    let size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]) as usize;
    let offset = u32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]) as usize;
    if offset < dir_end || offset.checked_add(size).is_none_or(|end| end > bytes.len()) || size < 8 {
        return false;
    }
    const PNG_SIG: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    const DIB_HEADER_SIZE: [u8; 4] = 40u32.to_le_bytes();
    let payload = &bytes[offset..offset + size];
    payload.starts_with(&PNG_SIG) || payload.starts_with(&DIB_HEADER_SIZE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_tray_pngs_decode_to_valid_slint_images() {
        let normal = decode_png_rgba(TRAY_NORMAL_PNG_BYTES).expect("decode tray-normal.png");
        assert!(normal.width > 0 && normal.height > 0);
        assert_eq!(normal.rgba.len(), (normal.width * normal.height * 4) as usize);

        let sleeping = decode_png_rgba(TRAY_SLEEPING_PNG_BYTES).expect("decode tray-sleeping.png");
        assert!(sleeping.width > 0 && sleeping.height > 0);
        assert_eq!(
            sleeping.rgba.len(),
            (sleeping.width * sleeping.height * 4) as usize
        );

        let normal_img = tray_normal_image().expect("tray_normal_image");
        let sleeping_img = tray_sleeping_image().expect("tray_sleeping_image");
        assert_eq!(normal_img.size().width, normal.width);
        assert_eq!(sleeping_img.size().width, sleeping.width);
    }

    #[test]
    fn embedded_app_ico_has_valid_icondir_header() {
        assert!(is_valid_ico(APP_ICO_BYTES));
        assert!(!is_valid_ico(&[0u8; 10]));
    }
}
