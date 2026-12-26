use std::borrow::Cow;

use gpui_kit::{AssetSource, Result, SharedString, assets};

assets::icon_assets!(
    ExtraIcons,
    [
        Clock,
        SquarePen,
        ListTree,
        Scan,
        Trash,
        GripVertical,
        TextWrap,
        CornerDownLeft,
        ListEnd,
        Paperclip,
        Zap,
        MessageSquare,
        FileCode,
        SquareTerminal,
        Network
    ]
);

/// Lucide's `zap` drawn solid, for fast mode while it is on. Lucide has no
/// filled variant, so this fills the same outline.
pub(crate) const ZAP_FILLED: &str = "icons/zap-filled.svg";

/// Halfstep's monochrome brand mark, served by path so GPUI caches it in the sprite atlas
/// without hashing and copying its bytes on every render.
pub(crate) const BRAND_MARK: &str = "icons/halfstep-mark-mono.svg";

const ZAP_FILLED_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="currentColor" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M15.914 4a1.5 1.5 0 00-2.474-1.561l-9 9A1.5 1.5 0 005.5 14h4.002a.5.5 0 01.471.666L8.086 20a1.5 1.5 0 002.475 1.56l9-9A1.5 1.5 0 0018.5 10h-3.997a.5.5 0 01-.472-.667z"/></svg>"#;
const BRAND_MARK_SVG: &[u8] = include_bytes!("../../../assets/brand/halfstep-mark-mono.svg");

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == ZAP_FILLED {
            return Ok(Some(Cow::Borrowed(ZAP_FILLED_SVG)));
        }
        if path == BRAND_MARK {
            return Ok(Some(Cow::Borrowed(BRAND_MARK_SVG)));
        }

        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }

        assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        for extra in [ZAP_FILLED, BRAND_MARK] {
            if extra.starts_with(path) {
                paths.push(extra.into());
            }
        }
        paths.sort();
        paths.dedup();

        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn the_filled_zap_is_embedded_and_listed() {
        let bytes = AppAssets.load(ZAP_FILLED).unwrap().expect("embedded");

        assert!(
            std::str::from_utf8(&bytes)
                .unwrap()
                .contains(r#"fill="currentColor""#)
        );
        assert!(
            AppAssets
                .list("icons/")
                .unwrap()
                .iter()
                .any(|path| path == ZAP_FILLED)
        );
    }

    #[test]
    fn every_named_icon_used_by_desktop_views_has_embedded_bytes() {
        let catalog: HashMap<_, _> = assets::IconName::ALL
            .iter()
            .map(|icon| (format!("{icon:?}"), icon.path()))
            .collect();
        let sources = [
            ("main.rs", include_str!("main.rs")),
            ("chat_view.rs", include_str!("chat_view.rs")),
            (
                "chat_view/attachments.rs",
                include_str!("chat_view/attachments.rs"),
            ),
            (
                "chat_view/dictation.rs",
                include_str!("chat_view/dictation.rs"),
            ),
            ("chat_view/history.rs", include_str!("chat_view/history.rs")),
            (
                "chat_view/pending_tray.rs",
                include_str!("chat_view/pending_tray.rs"),
            ),
            ("chat_view/web.rs", include_str!("chat_view/web.rs")),
            ("code_blocks.rs", include_str!("code_blocks.rs")),
            (
                "code_blocks/reply_ui.rs",
                include_str!("code_blocks/reply_ui.rs"),
            ),
            ("connections_view.rs", include_str!("connections_view.rs")),
            ("image_preview.rs", include_str!("image_preview.rs")),
            ("model_picker.rs", include_str!("model_picker.rs")),
            ("tooltips.rs", include_str!("tooltips.rs")),
            ("ui_kit.rs", include_str!("ui_kit.rs")),
        ];
        let mut checked = 0;

        for (file, source) in sources {
            for reference in source.split("IconName::").skip(1) {
                let name: String = reference
                    .chars()
                    .take_while(|character| character.is_ascii_alphanumeric() || *character == '_')
                    .collect();
                let path = catalog
                    .get(&name)
                    .unwrap_or_else(|| panic!("{file} references unknown icon {name}"));
                let bytes = AppAssets.load(path).unwrap_or_else(|error| {
                    panic!("{file}: {name} could not load from {path}: {error}")
                });

                assert!(
                    bytes.is_some_and(|bytes| !bytes.is_empty()),
                    "{file}: {name} has no embedded SVG bytes"
                );
                checked += 1;
            }
        }

        assert!(checked > 0, "desktop icon references must be checked");
    }
}
