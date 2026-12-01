//! 封面落盘与压缩，转换策略与 ReinaManager 的自定义封面保持一致。

use anyhow::{Context, Result};
use image::{ColorType, ImageFormat};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

pub fn save_custom_cover(source: &Path, root: &Path) -> Result<(String, String, PathBuf)> {
    let mut file = fs::File::open(source)
        .with_context(|| format!("无法读取本地封面: {}", source.display()))?;
    anyhow::ensure!(file.metadata()?.is_file(), "本地封面不是普通文件");
    let mut header = [0; 32];
    let read = file.read(&mut header)?;
    let mut extension = match image::guess_format(&header[..read])? {
        ImageFormat::Jpeg => "jpg",
        ImageFormat::Png => "png",
        ImageFormat::WebP => "webp",
        ImageFormat::Gif => "gif",
        ImageFormat::Bmp => "bmp",
        ImageFormat::Avif => "avif",
        ImageFormat::Ico => "ico",
        _ => anyhow::bail!("封面格式不受支持"),
    };
    let compressed = compress_custom_cover(source);
    if compressed.is_some() {
        extension = "webp";
    }
    let id = uuid::Uuid::now_v7().to_string();
    let target = root.join("custom").join(format!("{id}.{extension}"));
    fs::create_dir_all(target.parent().unwrap())?;
    let temporary = target.with_extension("part");
    let result = (|| -> std::io::Result<()> {
        if let Some(bytes) = compressed {
            fs::write(&temporary, bytes)?;
        } else {
            fs::copy(source, &temporary)?;
        }
        fs::rename(&temporary, &target)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("无法保存封面: {}", target.display()));
    }
    Ok((id, extension.to_string(), target))
}

fn compress_custom_cover(path: &std::path::Path) -> Option<Vec<u8>> {
    use image::{DynamicImage, ImageDecoder, ImageReader, Limits};
    use std::io::BufReader;
    let file = fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    // 超出解码预算只跳过优化，仍允许流式保存原图。
    if size > 64 * 1024 * 1024 {
        return None;
    }
    let mut reader = ImageReader::new(BufReader::new(file))
        .with_guessed_format()
        .ok()?;
    let format = reader.format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits.clone());
    let mut decoder: Box<dyn ImageDecoder> = match format {
        ImageFormat::Png => {
            let decoder =
                image::codecs::png::PngDecoder::with_limits(reader.into_inner(), limits.clone())
                    .ok()?;
            if decoder.is_apng().ok()? || decoder.gamma_value().ok()?.is_some() {
                return None;
            }
            Box::new(decoder)
        }
        ImageFormat::WebP => {
            let decoder = image::codecs::webp::WebPDecoder::new(reader.into_inner()).ok()?;
            if decoder.has_animation() {
                return None;
            }
            Box::new(decoder)
        }
        ImageFormat::Jpeg | ImageFormat::Bmp => Box::new(reader.into_decoder().ok()?),
        // GIF、AVIF 和多图标 ICO 原样保留，避免静态解码丢失动画或其他图像。
        _ => return None,
    };
    decoder.set_limits(limits).ok()?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > 32 * 1024 * 1024 {
        return None;
    }
    let needs_resize = width > 1600 || height > 1600;
    if !needs_resize && size < 1024 {
        return None;
    }
    // 转换只接受八位颜色；保留带方向、色彩或其他元数据的原图。
    if !matches!(
        decoder.color_type(),
        ColorType::Rgb8 | ColorType::Rgba8 | ColorType::L8 | ColorType::La8
    ) || decoder.icc_profile().ok()?.is_some()
        || decoder.exif_metadata().ok()?.is_some()
        || decoder.xmp_metadata().ok()?.is_some()
    {
        return None;
    }
    let mut image = DynamicImage::from_decoder(decoder)
        .inspect_err(|error| tracing::warn!("封面解码失败，保留原图 {}: {error}", path.display()))
        .ok()?
        .into_rgba8();
    if needs_resize {
        let transparent = image.pixels().any(|pixel| pixel[3] != 255);
        // 先预乘透明度再缩放，避免透明区域隐藏的颜色污染边缘。
        if transparent {
            for pixel in image.pixels_mut() {
                let alpha = u32::from(pixel[3]);
                for channel in &mut pixel.0[..3] {
                    *channel = ((u32::from(*channel) * alpha + 127) / 255) as u8;
                }
            }
        }
        image = DynamicImage::ImageRgba8(image)
            .resize(1600, 1600, image::imageops::FilterType::Lanczos3)
            .into_rgba8();
        if transparent {
            for pixel in image.pixels_mut() {
                let alpha = u32::from(pixel[3]);
                for channel in &mut pixel.0[..3] {
                    *channel = (u32::from(*channel) * 255 + alpha / 2)
                        .checked_div(alpha)
                        .unwrap_or(0)
                        .min(255) as u8;
                }
            }
        }
    }
    let mut config = webp::WebPConfig::new().ok()?;
    config.quality = 85.0;
    config.method = 4;
    config.alpha_quality = 100;
    config.use_sharp_yuv = 1;
    let bytes = webp::Encoder::from_rgba(&image, image.width(), image.height())
        .encode_advanced(&config)
        .inspect_err(|error| tracing::warn!("封面编码失败，保留原图 {}: {error:?}", path.display()))
        .ok()?;
    // 限制解码尺寸优先于文件大小；尺寸合适时不做体积反增的有损转换。
    (needs_resize || (bytes.len() as u64) < size).then(|| bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_animation_and_small_images_without_upscaling() {
        let root = std::env::temp_dir().join(format!("reina-cover-test-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&root).unwrap();
        // 两帧 GIF 包含不同延时和循环次数，必须逐字节保留。
        let animated: &[u8] = &[
            71, 73, 70, 56, 57, 97, 8, 0, 8, 0, 129, 0, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            33, 255, 11, 78, 69, 84, 83, 67, 65, 80, 69, 50, 46, 48, 3, 1, 3, 0, 0, 33, 249, 4, 0,
            9, 0, 0, 0, 44, 0, 0, 0, 0, 8, 0, 8, 0, 0, 8, 15, 0, 1, 8, 28, 72, 176, 160, 193, 131,
            8, 19, 42, 76, 24, 16, 0, 33, 249, 4, 1, 17, 0, 1, 0, 44, 0, 0, 0, 0, 8, 0, 8, 0, 129,
            0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 8, 15, 0, 1, 8, 28, 72, 176, 160, 193, 131, 8,
            19, 42, 76, 24, 16, 0, 59,
        ];
        let source = root.join("animated.gif");
        fs::write(&source, animated).unwrap();
        let (_, extension, target) = save_custom_cover(&source, &root).unwrap();
        assert_eq!(extension, "gif");
        assert_eq!(fs::read(target).unwrap(), animated);

        let source = root.join("small.JPEG");
        image::DynamicImage::new_rgb8(1, 1).save(&source).unwrap();
        let original = fs::read(&source).unwrap();
        let (_, extension, target) = save_custom_cover(&source, &root).unwrap();
        assert_eq!(extension, "jpg");
        assert_eq!(fs::read(target).unwrap(), original);
        fs::remove_dir_all(root).unwrap();
    }
}
