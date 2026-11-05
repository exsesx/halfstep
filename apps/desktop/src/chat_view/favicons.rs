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
            cx.global_mut::<FaviconCache>().icons.insert(host, icon);
            cx.refresh_windows();
        });
    })
    .detach();

    None
}

/// The icon as an image GPUI decodes, when its bytes start like a raster format.
/// Anything else, SVG included, is dropped.
fn image(bytes: Vec<u8>) -> Option<Image> {
    let format = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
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

    Some(Image::from_bytes(format, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_raster_icons_are_kept() {
        let format = |bytes: &[u8]| image(bytes.to_vec()).map(|image| image.format);

        assert_eq!(
            format(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"),
            Some(ImageFormat::Png)
        );
        assert_eq!(format(&[0, 0, 1, 0, 1, 0]), Some(ImageFormat::Ico));
        assert_eq!(format(&[0xff, 0xd8, 0xff, 0xe0]), Some(ImageFormat::Jpeg));
        assert_eq!(format(b"GIF89a\x01\0"), Some(ImageFormat::Gif));
        assert_eq!(format(b"RIFF\0\0\0\0WEBPVP8 "), Some(ImageFormat::Webp));
        assert_eq!(format(b"<svg xmlns='http://www.w3.org/2000/svg'/>"), None);
        assert_eq!(format(b"<html>Not found</html>"), None);
        assert_eq!(format(b""), None);
    }

    #[gpui::test]
    fn without_a_fetcher_every_host_shows_the_placeholder(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| assert!(icon("github.com", cx).is_none()));
    }
}
