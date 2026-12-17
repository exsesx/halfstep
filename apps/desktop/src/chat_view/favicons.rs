//! Cited sites' icons, fetched once per run and kept in memory only.
//!
//! Nothing is written to disk, so no list of cited sites outlives the app. A host
//! whose icon is missing or unreadable is remembered as well, so it is asked for
//! once and then shows the neutral placeholder.

use std::{collections::HashMap, sync::Arc};

use gpui_kit::{App, Global, Image, ImageFormat};
use halfstep_providers::Favicons;
use tokio::runtime::Handle;

/// Hosts remembered per run; later ones show the placeholder without a request.
const MAX_HOSTS: usize = 256;

struct FaviconCache {
    fetcher: Favicons,
    runtime: Handle,
    icons: HashMap<String, Favicon>,
}

impl Global for FaviconCache {}

enum Favicon {
    Loading,
    Ready(Arc<Image>),
    Missing,
}

/// Lets [`icon`] fetch, on Halfstep's Tokio runtime. Without it, as in tests,
/// every source shows the placeholder.
pub(crate) fn install(runtime: Handle, cx: &mut App) {
    if cx.has_global::<FaviconCache>() {
        return;
    }
    let Some(fetcher) = Favicons::new() else {
        return;
    };

    cx.set_global(FaviconCache {
        fetcher,
        runtime,
        icons: HashMap::new(),
    });
}

/// `host`'s icon once it has arrived. The first call starts the fetch and
/// redraws the windows when it ends; until then, and when it fails, `None`.
pub(crate) fn icon(host: &str, cx: &mut App) -> Option<Arc<Image>> {
    let cache = cx.try_global::<FaviconCache>()?;
    match cache.icons.get(host) {
        Some(Favicon::Ready(icon)) => return Some(icon.clone()),
        Some(Favicon::Loading | Favicon::Missing) => return None,
        None if cache.icons.len() >= MAX_HOSTS => return None,
        None => {}
    }

    let fetcher = cache.fetcher.clone();
    let request = host.to_owned();
    let work = cache
        .runtime
        .spawn(async move { fetcher.fetch(&request).await });
    let host = host.to_owned();
    cx.global_mut::<FaviconCache>()
        .icons
        .insert(host.clone(), Favicon::Loading);

    cx.spawn(async move |cx| {
        let icon = match work.await.ok().flatten().and_then(image) {
            Some(icon) => Favicon::Ready(Arc::new(icon)),
            None => Favicon::Missing,
        };

        cx.update(|cx| {
            let ready = matches!(icon, Favicon::Ready(_));
            cx.global_mut::<FaviconCache>().icons.insert(host, icon);
            if ready {
                cx.refresh_windows();
            }
        });
    })
    .detach();

    None
}

/// The icon as an image GPUI decodes, when its bytes start like a raster format
/// and its header declares a size no larger than [`MAX_ICON_SIDE`]. Anything else,
/// SVG included, is dropped.
fn image(bytes: Vec<u8>) -> Option<Image> {
    let format = if bytes.starts_with(PNG_SIGNATURE) {
        ImageFormat::Png
    } else if bytes.starts_with(&[0, 0, 1, 0]) {
        ImageFormat::Ico
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        ImageFormat::Jpeg
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        ImageFormat::Gif
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        ImageFormat::Webp
    } else {
        return None;
    };

    let (width, height) = dimensions(format, &bytes)?;
    if width == 0 || height == 0 || width > MAX_ICON_SIDE || height > MAX_ICON_SIDE {
        return None;
    }

    Some(Image::from_bytes(format, bytes))
}

/// Icons are drawn at 16 pt at most; a larger declared size only costs memory
/// to decode, and a small compressed file can declare a huge one.
const MAX_ICON_SIDE: u32 = 256;

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// The size `bytes` declare in their header, read without decoding pixels. For
/// an ICO, the largest of its images.
fn dimensions(format: ImageFormat, bytes: &[u8]) -> Option<(u32, u32)> {
    match format {
        ImageFormat::Png => png_dimensions(bytes),
        ImageFormat::Gif => Some((u32::from(u16_le(bytes, 6)?), u32::from(u16_le(bytes, 8)?))),
        ImageFormat::Ico => ico_dimensions(bytes),
        ImageFormat::Jpeg => jpeg_dimensions(bytes),
        ImageFormat::Webp => webp_dimensions(bytes),
        _ => None,
    }
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if !bytes.starts_with(PNG_SIGNATURE) || bytes.get(12..16)? != b"IHDR" {
        return None;
    }

    Some((u32_be(bytes, 16)?, u32_be(bytes, 20)?))
}

/// Each directory entry stores a side of 256 as 0, and may hold a PNG whose own
/// header is what gets decoded.
fn ico_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let count = usize::from(u16_le(bytes, 4)?);
    if count == 0 {
        return None;
    }

    let mut largest = (0, 0);
    for index in 0..count {
        let entry = bytes.get(6 + index * 16..6 + (index + 1) * 16)?;
        let side = |byte: u8| if byte == 0 { 256 } else { u32::from(byte) };
        let mut size = (side(entry[0]), side(entry[1]));

        let offset = usize::try_from(u32_le(entry, 12)?).ok()?;
        let image = bytes.get(offset..)?;
        if image.starts_with(PNG_SIGNATURE) {
            size = png_dimensions(image)?;
        }
        largest = (largest.0.max(size.0), largest.1.max(size.1));
    }

    Some(largest)
}

/// The size in the first start-of-frame segment.
fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut at = 2;
    loop {
        if *bytes.get(at)? != 0xff {
            return None;
        }
        let marker = *bytes.get(at + 1)?;
        if marker == 0xff {
            at += 1;
            continue;
        }

        let is_frame = matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc);
        if is_frame {
            return Some((
                u32::from(u16_be(bytes, at + 7)?),
                u32::from(u16_be(bytes, at + 5)?),
            ));
        }

        at += 2 + usize::from(u16_be(bytes, at + 2)?);
    }
}

fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    match bytes.get(12..16)? {
        b"VP8 " => Some((
            u32::from(u16_le(bytes, 26)? & 0x3fff),
            u32::from(u16_le(bytes, 28)? & 0x3fff),
        )),
        b"VP8L" => {
            let bits = u32_le(bytes, 21)?;

            Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
        }
        b"VP8X" => {
            let side = |at: usize| -> Option<u32> {
                let le = bytes.get(at..at + 3)?;

                Some(u32::from_le_bytes([le[0], le[1], le[2], 0]) + 1)
            };

            Some((side(24)?, side(27)?))
        }
        _ => None,
    }
}

fn u16_le(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u16_be(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_le(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn u32_be(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = PNG_SIGNATURE.to_vec();
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());

        bytes
    }

    fn ico(side: u8) -> Vec<u8> {
        let mut bytes = vec![0, 0, 1, 0, 1, 0, side, side, 0, 0, 1, 0, 32, 0];
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&22u32.to_le_bytes());
        bytes.extend_from_slice(&[0; 8]);

        bytes
    }

    fn jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xff, 0xd8, 0xff, 0xe0, 0, 4, 0, 0, 0xff, 0xc0, 0, 11, 8];
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());

        bytes
    }

    fn gif(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = b"GIF89a".to_vec();
        bytes.extend_from_slice(&width.to_le_bytes());
        bytes.extend_from_slice(&height.to_le_bytes());

        bytes
    }

    fn webp(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0\0\0\0\x9d\x01\x2a".to_vec();
        bytes.extend_from_slice(&width.to_le_bytes());
        bytes.extend_from_slice(&height.to_le_bytes());

        bytes
    }

    #[test]
    fn only_raster_icons_are_kept() {
        let format = |bytes: &[u8]| image(bytes.to_vec()).map(|image| image.format);

        assert_eq!(format(&png(32, 32)), Some(ImageFormat::Png));
        assert_eq!(format(&ico(16)), Some(ImageFormat::Ico));
        assert_eq!(format(&jpeg(64, 64)), Some(ImageFormat::Jpeg));
        assert_eq!(format(&gif(16, 16)), Some(ImageFormat::Gif));
        assert_eq!(format(&webp(48, 48)), Some(ImageFormat::Webp));
        assert_eq!(format(b"<svg xmlns='http://www.w3.org/2000/svg'/>"), None);
        assert_eq!(format(b"<html>Not found</html>"), None);
        assert_eq!(format(b""), None);
    }

    #[test]
    fn icons_declaring_a_large_size_are_dropped_before_decoding() {
        let kept = |bytes: Vec<u8>| image(bytes).is_some();

        assert!(kept(png(256, 256)));
        assert!(!kept(png(257, 16)));
        assert!(!kept(png(16, 40_000)));
        assert!(!kept(png(0, 16)));
        assert!(kept(ico(0)));
        assert!(!kept(jpeg(1024, 16)));
        assert!(!kept(gif(16, 300)));
        assert!(!kept(webp(4000, 16)));

        let mut ico_with_large_png = ico(32);
        ico_with_large_png.truncate(22);
        ico_with_large_png.extend_from_slice(&png(4096, 4096));
        assert!(!kept(ico_with_large_png));

        assert!(!kept(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec()));
    }

    #[gpui::test]
    fn without_a_fetcher_every_host_shows_the_placeholder(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| assert!(icon("github.com", cx).is_none()));
    }
}
