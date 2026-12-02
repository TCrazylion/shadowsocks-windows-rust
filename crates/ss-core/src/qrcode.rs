//! 纯内存、零 GUI/截屏依赖的二维码编解码与载荷分类模块。

use crate::config::Server;

pub const QUIET_ZONE_MODULES: usize = 4;
pub const MAX_SCAN_ROUNDS: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrBitmap {
    pub width: u32,
    pub height: u32,
    /// 像素布局：`width * height * 4` 字节（纯黑白像素 `[0,0,0,255]` / `[255,255,255,255]`，
    /// 同时兼容 RGBA 与 GPUI 的 BGRA 通道顺序）。
    pub pixels: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QrPayloadKind {
    HttpUrl(String),
    ShadowsocksUrl(String),
    Invalid(String),
}

pub fn encode_qr_bitmap(text: &str, target_min_size: u32) -> anyhow::Result<QrBitmap> {
    let code = qrcode::QrCode::with_error_correction_level(text.as_bytes(), qrcode::EcLevel::L)
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let modules = code.width();
    let total_modules = modules + 2 * QUIET_ZONE_MODULES;
    let scale = (target_min_size as usize).div_ceil(total_modules).max(1);
    let side_usize = total_modules * scale;
    let side = u32::try_from(side_usize)?;

    let mut pixels = vec![255u8; side_usize * side_usize * 4];
    for my in 0..modules {
        for mx in 0..modules {
            if code[(mx, my)] == qrcode::Color::Dark {
                let start_x = (mx + QUIET_ZONE_MODULES) * scale;
                let start_y = (my + QUIET_ZONE_MODULES) * scale;
                for dy in 0..scale {
                    let row_offset = (start_y + dy) * side_usize;
                    for dx in 0..scale {
                        let idx = (row_offset + start_x + dx) * 4;
                        pixels[idx] = 0;
                        pixels[idx + 1] = 0;
                        pixels[idx + 2] = 0;
                        pixels[idx + 3] = 255;
                    }
                }
            }
        }
    }

    Ok(QrBitmap {
        width: side,
        height: side,
        pixels,
    })
}

pub fn decode_qr_from_luma(luma: &[u8], width: u32, height: u32) -> Option<String> {
    if width == 0 || height == 0 {
        return None;
    }
    let w = width as usize;
    let h = height as usize;
    if luma.len() < w.saturating_mul(h) {
        return None;
    }
    let mut img = rqrr::PreparedImage::prepare_from_greyscale(w, h, |x, y| luma[y * w + x]);
    for grid in img.detect_grids() {
        if let Ok((_, content)) = grid.decode() {
            if !content.is_empty() {
                return Some(content);
            }
        }
    }
    None
}

pub fn decode_qr_from_luma_cropped(luma: &[u8], width: u32, height: u32) -> Option<String> {
    if width == 0 || height == 0 {
        return None;
    }
    let w = width as usize;
    let h = height as usize;
    if luma.len() < w.saturating_mul(h) {
        return None;
    }

    for round in 0..MAX_SCAN_ROUNDS {
        let margin_x = (w * round * 2) / (5 * MAX_SCAN_ROUNDS);
        let margin_y = (h * round * 2) / (5 * MAX_SCAN_ROUNDS);
        let crop_w = w.saturating_sub(2 * margin_x);
        let crop_h = h.saturating_sub(2 * margin_y);
        if crop_w < 21 || crop_h < 21 {
            break;
        }
        let mut img = rqrr::PreparedImage::prepare_from_greyscale(crop_w, crop_h, |x, y| {
            luma[(margin_y + y) * w + (margin_x + x)]
        });
        for grid in img.detect_grids() {
            if let Ok((_, content)) = grid.decode() {
                if !content.is_empty() {
                    return Some(content);
                }
            }
        }
    }
    None
}

pub fn classify_qr_payload(raw: &str) -> QrPayloadKind {
    let trimmed = raw.trim();
    if let Ok(u) = url::Url::parse(trimmed) {
        if matches!(u.scheme(), "http" | "https") {
            return QrPayloadKind::HttpUrl(trimmed.to_string());
        }
    }
    if !Server::get_servers(trimmed).is_empty() {
        return QrPayloadKind::ShadowsocksUrl(trimmed.to_string());
    }
    QrPayloadKind::Invalid(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitmap_to_luma(bmp: &QrBitmap) -> Vec<u8> {
        bmp.pixels.as_chunks::<4>().0.iter().map(|px| px[0]).collect()
    }

    fn sample_server() -> Server {
        Server {
            server: "example.com".to_string(),
            server_port: 8388,
            password: "secret-password".to_string(),
            method: "chacha20-ietf-poly1305".to_string(),
            remarks: "demo".to_string(),
            ..Server::default()
        }
    }

    #[test]
    fn roundtrip_sip002_and_legacy_urls() {
        let srv = sample_server();
        let sip002_url = srv.get_url(false);
        let legacy_url = srv.get_url(true);

        let bmp_sip002 = encode_qr_bitmap(&sip002_url, 200).expect("encode sip002");
        let luma_sip002 = bitmap_to_luma(&bmp_sip002);
        assert_eq!(
            decode_qr_from_luma_cropped(&luma_sip002, bmp_sip002.width, bmp_sip002.height)
                .as_deref(),
            Some(sip002_url.as_str())
        );

        let bmp_legacy = encode_qr_bitmap(&legacy_url, 200).expect("encode legacy");
        let luma_legacy = bitmap_to_luma(&bmp_legacy);
        assert_eq!(
            decode_qr_from_luma_cropped(&luma_legacy, bmp_legacy.width, bmp_legacy.height)
                .as_deref(),
            Some(legacy_url.as_str())
        );
    }

    #[test]
    fn decode_cropped_from_noisy_canvas() {
        let ss_url = sample_server().get_url(false);
        let bmp = encode_qr_bitmap(&ss_url, 180).expect("encode qr");
        let qr_luma = bitmap_to_luma(&bmp);

        let canvas_w = 600usize;
        let canvas_h = 400usize;
        let mut canvas = vec![255u8; canvas_w * canvas_h];

        // 周边噪声边框（24px 棋盘格），确保外围存在干扰图案
        for y in 0..canvas_h {
            for x in 0..canvas_w {
                if x < 24 || x >= canvas_w - 24 || y < 24 || y >= canvas_h - 24 {
                    canvas[y * canvas_w + x] = if (x / 4 + y / 4) % 2 == 0 { 0 } else { 255 };
                }
            }
        }

        let offset_x = (canvas_w - bmp.width as usize) / 2;
        let offset_y = (canvas_h - bmp.height as usize) / 2;
        for y in 0..bmp.height as usize {
            for x in 0..bmp.width as usize {
                canvas[(offset_y + y) * canvas_w + (offset_x + x)] =
                    qr_luma[y * bmp.width as usize + x];
            }
        }

        assert_eq!(
            decode_qr_from_luma_cropped(&canvas, canvas_w as u32, canvas_h as u32).as_deref(),
            Some(ss_url.as_str())
        );
    }

    #[test]
    fn classify_qr_payload_variants() {
        let ss_url = sample_server().get_url(false);

        assert_eq!(
            classify_qr_payload("  https://example.com  "),
            QrPayloadKind::HttpUrl("https://example.com".to_string())
        );
        assert_eq!(
            classify_qr_payload("http://127.0.0.1:8080/a"),
            QrPayloadKind::HttpUrl("http://127.0.0.1:8080/a".to_string())
        );
        assert_eq!(
            classify_qr_payload(&ss_url),
            QrPayloadKind::ShadowsocksUrl(ss_url)
        );
        assert_eq!(
            classify_qr_payload("not a valid payload"),
            QrPayloadKind::Invalid("not a valid payload".to_string())
        );
        assert_eq!(
            classify_qr_payload("javascript:alert(1)"),
            QrPayloadKind::Invalid("javascript:alert(1)".to_string())
        );
    }
}
