//! A read-only look at attached text, from a draft card or a sent message.

use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    dialog::{DialogAction, DialogClose, DialogDescription, DialogFooter},
    input::{Textarea, TextareaState},
    v_flex,
};
use gpui_kit::{App, AppContext, SharedString, Window, prelude::*, px, rems};

use crate::{appearance::UiMetrics, ui_kit};

/// The preview's width; Kit keeps a dialog inside the window.
const DIALOG_WIDTH: f32 = 560.;

/// Puts a draft's text into the composer in place of its card.
pub(crate) type Insert = Rc<dyn Fn(&mut Window, &mut App)>;

/// Opens the preview. `insert` offers putting the text in the message instead,
/// which only a draft can do.
pub(crate) fn show(
    title: SharedString,
    description: SharedString,
    text: SharedString,
    insert: Option<Insert>,
    window: &mut Window,
    cx: &mut App,
) {
    // A read-only editor scrolls and selects long text without laying all of it out.
    let viewer = cx.new(|cx| {
        let mut state = TextareaState::new(window, cx);
        state.set_value(text.clone(), window, cx);

        state
    });

    window.open_dialog(cx, move |dialog, _, cx| {
        let metrics = UiMetrics::read(cx);
        let copied = text.clone();
        let footer = DialogFooter::new()
            .child(ui_kit::copy_button(
                "copy-attached-text",
                "Copy text",
                "Copied",
                move |_| copied.to_string(),
            ))
            .when(insert.is_some(), |footer| {
                footer.child(
                    DialogAction::new().child(
                        Button::new("insert-attached-text")
                            .outline()
                            .with_size(metrics.control_size())
                            .label("Insert in message"),
                    ),
                )
            })
            .child(DialogClose::new().trigger(|button| {
                button
                    .primary()
                    .with_size(metrics.control_size())
                    .label("Done")
            }));

        dialog
            .title(title.clone())
            .width(px(DIALOG_WIDTH))
            .child(
                v_flex()
                    .gap(metrics.spacing(8.))
                    .child(
                        DialogDescription::new()
                            .text_color(cx.theme().muted_foreground)
                            .child(description.clone()),
                    )
                    .child(
                        Textarea::new(&viewer)
                            .with_size(metrics.control_size())
                            .readonly(true)
                            .h(rems(20.)),
                    ),
            )
            .footer(footer)
            .when_some(insert.clone(), |dialog, insert| {
                dialog.on_ok(move |_, window, cx| {
                    insert(window, cx);

                    true
                })
            })
    });
}
