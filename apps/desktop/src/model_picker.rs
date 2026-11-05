//! Starred models and provider switches, and the composer menu built from them.

use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme, Icon, Selectable,
    menu::{PopupMenu, PopupMenuItem},
    popover::Popover,
};
use gpui_kit::{
    Anchor, AnyElement, App, Context, DismissEvent, ElementId, Entity, Focusable, IntoElement,
    ParentElement, StyleRefinement, Styled, Window, assets, div, prelude::*, px,
};
use halfstep_core::{ModelSelection, Provider};

use crate::{app_assets, model_names, tooltips::tooltip, ui_kit};

/// Providers in the order Connections and the composer menu list them.
pub(crate) const PROVIDERS: [Provider; 4] = [
    Provider::ChatGpt,
    Provider::OpenAi,
    Provider::Anthropic,
    Provider::OpenRouter,
];

pub(crate) fn provider_name(provider: Provider) -> &'static str {
    match provider {
        Provider::ChatGpt => "ChatGPT",
        Provider::OpenAi => "OpenAI API",
        Provider::Anthropic => "Anthropic",
        Provider::OpenRouter => "OpenRouter",
    }
}

/// Whether two selections send the same requests: provider, model, and account.
pub(crate) fn same_model(a: &ModelSelection, b: &ModelSelection) -> bool {
    a.provider == b.provider && a.model == b.model && a.account_id == b.account_id
}

/// The saved preferences behind the composer's model menu. Neither holds credentials.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ModelChoices {
    pub favorites: Vec<ModelSelection>,
    pub disabled: Vec<Provider>,
}

impl ModelChoices {
    pub(crate) fn is_enabled(&self, provider: Provider) -> bool {
        !self.disabled.contains(&provider)
    }

    pub(crate) fn set_enabled(&mut self, provider: Provider, enabled: bool) {
        self.disabled.retain(|disabled| *disabled != provider);
        if !enabled {
            self.disabled.push(provider);
        }
    }

    pub(crate) fn is_favorite(&self, selection: &ModelSelection) -> bool {
        self.favorites
            .iter()
            .any(|favorite| same_model(favorite, selection))
    }

    pub(crate) fn toggle_favorite(&mut self, selection: &ModelSelection) {
        if self.is_favorite(selection) {
            self.favorites
                .retain(|favorite| !same_model(favorite, selection));
        } else {
            self.favorites.push(selection.clone());
        }
    }

    /// Drops starred models that can no longer be used, for example after a sign-out.
    pub(crate) fn retain_favorites(&mut self, keep: impl Fn(&ModelSelection) -> bool) -> bool {
        let before = self.favorites.len();
        self.favorites.retain(|favorite| keep(favorite));

        self.favorites.len() != before
    }

    /// Starred models of enabled providers, grouped in provider order. The current
    /// choice is listed too, so the menu always shows what is selected.
    pub(crate) fn menu_groups(
        &self,
        current: Option<&ModelSelection>,
    ) -> Vec<(Provider, Vec<ModelSelection>)> {
        PROVIDERS
            .into_iter()
            .filter(|provider| self.is_enabled(*provider))
            .filter_map(|provider| {
                let mut models: Vec<_> = self
                    .favorites
                    .iter()
                    .filter(|favorite| favorite.provider == provider)
                    .cloned()
                    .collect();
                if let Some(current) = current
                    && current.provider == provider
                    && !current.model.is_empty()
                    && !self.is_favorite(current)
                {
                    models.insert(0, current.clone());
                }

                (!models.is_empty()).then_some((provider, models))
            })
            .collect()
    }
}

/// Models whose replies run in the provider's faster, pricier mode, kept per model
/// and account like stars. Saved in settings, never with credentials.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FastModels(pub Vec<ModelSelection>);

impl FastModels {
    pub(crate) fn is_on(&self, selection: &ModelSelection) -> bool {
        self.0.iter().any(|model| same_model(model, selection))
    }

    pub(crate) fn set(&mut self, selection: &ModelSelection, on: bool) {
        self.0.retain(|model| !same_model(model, selection));
        if on {
            self.0.push(selection.clone());
        }
    }
}

/// The fast mode tooltip: what it gains, then, dimmed, what it costs.
fn fast_mode_tooltip(provider: Provider) -> &'static str {
    match provider {
        Provider::ChatGpt => "1.5x speed\nMore usage",
        Provider::Anthropic => "Up to 2.5x speed\nHigher price",
        Provider::OpenAi | Provider::OpenRouter => "Faster replies\nHigher price",
    }
}

/// The lightning toggle beside the model name: an icon button, filled while
/// `selection`'s replies run fast and an outline otherwise. `None` when the model
/// has no fast mode.
pub(crate) fn fast_mode_button(
    selection: &ModelSelection,
    on: bool,
    on_toggle: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> Option<AnyElement> {
    if !halfstep_providers::supports_fast_mode(selection) {
        return None;
    }

    let tip = fast_mode_tooltip(selection.provider);
    let label = format!("Fast mode: {}", tip.replace('\n', ", ").to_lowercase());
    let icon = if on {
        Icon::new(assets::IconName::Zap).path(app_assets::ZAP_FILLED)
    } else {
        Icon::new(assets::IconName::Zap)
    };

    Some(
        tooltip(
            "fast-mode-tooltip",
            tip,
            ui_kit::toggle_icon_button("fast-mode", icon, on, cx)
                .debug_selector(|| "composer-fast-mode".to_owned())
                .accessibility_label(label)
                .on_click(move |_, window, cx| on_toggle(window, cx)),
        )
        .into_any_element(),
    )
}

type PickHandler = Rc<dyn Fn(ModelSelection, &mut Window, &mut App)>;
type ManageHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// Fills the composer's model menu: one labeled group per provider, the current
/// model checked, and a way to manage the list.
pub(crate) fn build_menu(
    mut menu: PopupMenu,
    groups: &[(Provider, Vec<ModelSelection>)],
    current: Option<&ModelSelection>,
    on_pick: PickHandler,
    on_manage: ManageHandler,
) -> PopupMenu {
    for (index, (provider, models)) in groups.iter().enumerate() {
        if index > 0 {
            menu = menu.separator();
        }
        menu = menu.item(group_label(provider_name(*provider)));

        for model in models {
            let checked = current.is_some_and(|current| same_model(current, model));
            let picked = model.clone();
            let on_pick = on_pick.clone();
            menu = menu.item(
                PopupMenuItem::new(model_names::display_name(model))
                    .checked(checked)
                    .on_click(move |_, window, cx| on_pick(picked.clone(), window, cx)),
            );
        }
    }

    if groups.is_empty() {
        menu = menu.item(group_label("Star models in Connections to list them here"));
    }

    menu.separator().item(
        PopupMenuItem::new("Manage models…").on_click(move |_, window, cx| on_manage(window, cx)),
    )
}

/// A provider heading with room above it, so groups read apart. Kit's menu label
/// sits as tight as an item row.
fn group_label(text: &'static str) -> PopupMenuItem {
    PopupMenuItem::element(move |_, cx| {
        div()
            .pt(px(6.))
            .pb(px(2.))
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(text)
    })
    .disabled(true)
}

/// Kit's `dropdown_menu`, except that the trigger's container may shrink below its
/// content, so a long label inside the trigger truncates instead of overflowing
/// its row. Kit's version gives that container no style.
pub(crate) fn shrinkable_dropdown(
    id: impl Into<ElementId>,
    anchor: Anchor,
    trigger: impl Selectable + IntoElement + 'static,
    builder: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
) -> Popover {
    let id = id.into();
    let menu_key = ElementId::from(format!("{id:?}-menu"));
    let builder = Rc::new(builder);

    Popover::new(id)
        .appearance(false)
        .overlay_closable(false)
        .anchor(anchor)
        .trigger(trigger)
        .trigger_style(StyleRefinement::default().flex().min_w_0().max_w_full())
        .content(move |_, window, cx| {
            // Build the menu once per opening: `content` runs on every frame.
            let slot =
                window.use_keyed_state(menu_key.clone(), cx, |_, _| None::<Entity<PopupMenu>>);
            if let Some(menu) = slot.read(cx).clone() {
                return menu;
            }

            let builder = builder.clone();
            let menu = PopupMenu::build(window, cx, move |menu, window, cx| {
                builder(menu, window, cx)
            });
            slot.update(cx, |slot, _| *slot = Some(menu.clone()));
            menu.focus_handle(cx).focus(window, cx);

            // Weak handles: the subscription lives as long as the menu the slot holds.
            let popover = cx.entity().downgrade();
            let slot = slot.downgrade();
            window
                .subscribe(&menu, cx, move |_, _: &DismissEvent, window, cx| {
                    if let Some(popover) = popover.upgrade() {
                        popover.update(cx, |popover, cx| popover.dismiss(window, cx));
                    }
                    let _ = slot.update(cx, |slot, _| *slot = None);
                })
                .detach();

            menu
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(provider: Provider, id: &str) -> ModelSelection {
        ModelSelection {
            provider,
            model: id.to_owned(),
            display_name: None,
            account_id: None,
        }
    }

    #[test]
    fn favorites_group_by_provider_order_and_skip_switched_off_providers() {
        let mut choices = ModelChoices::default();
        choices.toggle_favorite(&model(Provider::OpenRouter, "router-model"));
        choices.toggle_favorite(&model(Provider::Anthropic, "claude-b"));
        choices.toggle_favorite(&model(Provider::Anthropic, "claude-a"));
        choices.toggle_favorite(&model(Provider::OpenAi, "openai-model"));
        choices.set_enabled(Provider::OpenAi, false);

        let groups = choices.menu_groups(None);

        let providers: Vec<_> = groups.iter().map(|(provider, _)| *provider).collect();
        assert_eq!(providers, [Provider::Anthropic, Provider::OpenRouter]);
        let anthropic: Vec<_> = groups[0]
            .1
            .iter()
            .map(|model| model.model.as_str())
            .collect();
        assert_eq!(anthropic, ["claude-b", "claude-a"], "starred order is kept");
    }

    #[test]
    fn the_current_model_is_listed_once_whether_starred_or_not() {
        let mut choices = ModelChoices::default();
        let starred = model(Provider::Anthropic, "claude-a");
        choices.toggle_favorite(&starred);
        let current = model(Provider::Anthropic, "claude-current");

        let groups = choices.menu_groups(Some(&current));

        assert_eq!(groups[0].1[0].model, "claude-current");
        assert_eq!(groups[0].1.len(), 2);
        assert_eq!(choices.menu_groups(Some(&starred))[0].1.len(), 1);
    }

    #[test]
    fn stars_belong_to_one_chatgpt_account() {
        let mut first = model(Provider::ChatGpt, "gpt-6.1-sol");
        first.account_id = Some("account-a".to_owned());
        let mut second = first.clone();
        second.account_id = Some("account-b".to_owned());
        let mut choices = ModelChoices::default();
        choices.toggle_favorite(&first);

        assert!(!choices.is_favorite(&second));

        let changed = choices
            .retain_favorites(|favorite| favorite.account_id.as_deref() == Some("account-b"));

        assert!(changed);
        assert!(choices.favorites.is_empty());
    }

    #[test]
    fn fast_mode_belongs_to_one_model_and_account() {
        let mut first = model(Provider::ChatGpt, "gpt-6.1-sol");
        first.account_id = Some("account-a".to_owned());
        let mut other_account = first.clone();
        other_account.account_id = Some("account-b".to_owned());
        let mut renamed = first.clone();
        renamed.display_name = Some("GPT-6.1 Sol".to_owned());
        let mut fast = FastModels::default();

        fast.set(&first, true);
        fast.set(&renamed, true);

        assert!(
            fast.is_on(&renamed),
            "the display name is not part of the model"
        );
        assert!(!fast.is_on(&other_account));
        assert_eq!(fast.0.len(), 1);

        fast.set(&first, false);

        assert_eq!(fast, FastModels::default());
    }

    #[test]
    fn toggling_a_star_twice_and_switching_a_provider_back_on_restore_the_choices() {
        let mut choices = ModelChoices::default();
        let starred = model(Provider::OpenAi, "openai-model");

        choices.toggle_favorite(&starred);
        choices.toggle_favorite(&starred);
        choices.set_enabled(Provider::OpenAi, false);
        choices.set_enabled(Provider::OpenAi, false);
        choices.set_enabled(Provider::OpenAi, true);

        assert_eq!(choices, ModelChoices::default());
    }
}
