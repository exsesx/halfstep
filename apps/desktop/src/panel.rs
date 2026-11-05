use gpui_kit::{Bounds, Pixels, px, size};
use halfstep_macos::PanelSize;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum PanelLayout {
    #[default]
    Expanded,
    Collapsed {
        expanded_bounds: Bounds<Pixels>,
    },
}

impl PanelLayout {
    pub fn is_collapsed(self) -> bool {
        matches!(self, Self::Collapsed { .. })
    }

    pub fn collapse(&mut self, current: Bounds<Pixels>) -> Bounds<Pixels> {
        if self.is_collapsed() {
            return current;
        }

        *self = Self::Collapsed {
            expanded_bounds: current,
        };

        Bounds::new(
            current.origin,
            size(
                px(PanelSize::COLLAPSED.width as f32),
                px(PanelSize::COLLAPSED.height as f32),
            ),
        )
    }

    pub fn expand(&mut self, current: Bounds<Pixels>) -> Bounds<Pixels> {
        let Self::Collapsed { expanded_bounds } = *self else {
            return current;
        };
        *self = Self::Expanded;

        // Moving the pill moves the reopened panel, while retaining its prior dimensions.
        Bounds::new(current.origin, expanded_bounds.size)
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::point;

    use super::*;

    #[test]
    fn collapse_preserves_resized_bounds_and_repeated_collapse_cannot_overwrite_them() {
        let original = Bounds::new(point(px(78.), px(120.)), size(px(633.), px(711.)));
        let mut layout = PanelLayout::default();

        let pill = layout.collapse(original);
        let repeated = layout.collapse(pill);
        let restored = layout.expand(repeated);

        assert!(pill.size.width < original.size.width);
        assert!(pill.size.height < original.size.height);
        assert_eq!(restored, original);
        assert!(!layout.is_collapsed());
    }

    #[test]
    fn dragging_the_pill_moves_the_reopened_panel_without_losing_its_size() {
        let original = Bounds::new(point(px(78.), px(120.)), size(px(633.), px(711.)));
        let mut layout = PanelLayout::default();
        let mut pill = layout.collapse(original);

        pill.origin = point(px(240.), px(80.));
        let restored = layout.expand(pill);

        assert_eq!(restored.origin, pill.origin);
        assert_eq!(restored.size, original.size);

        let resized = Bounds::new(restored.origin, size(px(710.), px(550.)));
        let pill = layout.collapse(resized);

        assert_eq!(layout.expand(pill), resized);
    }
}
