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
use halfstep_core::{ModelEffort, ModelSelection, Provider, ReasoningEffort};
use halfstep_providers::ReasoningLevels;

use crate::{app_assets, model_names, tooltips::tooltip, ui_kit};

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
            .any(|favorite| favorite.same_target(selection))
    }

    pub(crate) fn toggle_favorite(&mut self, selection: &ModelSelection) {
        if self.is_favorite(selection) {
            self.favorites
                .retain(|favorite| !favorite.same_target(selection));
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
        Provider::ALL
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
        self.0.iter().any(|model| model.same_target(selection))
    }

    pub(crate) fn set(&mut self, selection: &ModelSelection, on: bool) {
        self.0.retain(|model| !model.same_target(selection));
        if on {
            self.0.push(selection.clone());
        }
    }
}

/// The thinking effort chosen per model and account; a model without an entry uses
/// the provider's default. Saved in settings, never with credentials.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReasoningEfforts(pub Vec<ModelEffort>);

impl ReasoningEfforts {
    pub(crate) fn get(&self, selection: &ModelSelection) -> Option<ReasoningEffort> {
        self.0
            .iter()
            .find(|entry| entry.model.same_target(selection))
            .map(|entry| entry.effort)
    }

    /// Chooses `effort` for `selection`; `None` returns it to the provider's default.
    pub(crate) fn set(&mut self, selection: &ModelSelection, effort: Option<ReasoningEffort>) {
        self.0.retain(|entry| !entry.model.same_target(selection));
        if let Some(effort) = effort {
            self.0.push(ModelEffort {
                model: selection.clone(),
                effort,
            });
        }
    }
}

/// The current model's effort levels and the level in effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EffortChoice {
    pub levels: ReasoningLevels,
    /// The saved level when the model accepts it; `None` is the provider's default.
    pub chosen: Option<ReasoningEffort>,
}

/// One row of the effort submenu; an `effort` of `None` is the provider's default.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EffortOption {
    pub label: String,
    pub effort: Option<ReasoningEffort>,
    pub checked: bool,
}

impl EffortChoice {
    /// A saved level the model does not accept is ignored, as sending ignores it.
    pub(crate) fn new(levels: ReasoningLevels, saved: Option<ReasoningEffort>) -> Self {
        let chosen = saved.filter(|effort| levels.levels.contains(effort));

        Self { levels, chosen }
    }

    /// The model menu's row, such as "Effort: High".
    pub(crate) fn row_label(&self) -> String {
        let level = self.chosen.map_or("Default", ReasoningEffort::label);

        format!("Effort: {level}")
    }

    /// Default first, naming the provider's level when known, then every level.
    pub(crate) fn options(&self) -> Vec<EffortOption> {
        let default = EffortOption {
            label: match self.levels.default {
                Some(level) => format!("Default ({})", level.label()),
                None => "Default".to_owned(),
            },
            effort: None,
            checked: self.chosen.is_none(),
        };
        let levels = self.levels.levels.iter().map(|level| EffortOption {
            label: level.label().to_owned(),
            effort: Some(*level),
            checked: self.chosen == Some(*level),
        });

        std::iter::once(default).chain(levels).collect()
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
type EffortHandler = Rc<dyn Fn(Option<ReasoningEffort>, &mut Window, &mut App)>;
type ManageHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// What the composer's model menu rows do.
#[derive(Clone)]
pub(crate) struct MenuActions {
    pub pick_model: PickHandler,
    /// Chooses the current model's effort; `None` is the provider's default.
    pub pick_effort: EffortHandler,
    pub manage: ManageHandler,
}

/// Fills the composer's model menu: one labeled group per provider, the current
/// model checked, its effort levels when it takes one, and a way to manage the list.
pub(crate) fn build_menu(
    mut menu: PopupMenu,
    groups: &[(Provider, Vec<ModelSelection>)],
    current: Option<&ModelSelection>,
    effort: Option<&EffortChoice>,
    actions: &MenuActions,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    for (index, (provider, models)) in groups.iter().enumerate() {
        if index > 0 {
            menu = menu.separator();
        }
        menu = menu.item(group_label(provider.display_name()));

        for model in models {
            let checked = current.is_some_and(|current| current.same_target(model));
            let picked = model.clone();
            let on_pick = actions.pick_model.clone();
            menu = menu.item(
                PopupMenuItem::new(model_names::display_name(model))
                    .checked(checked)
                    .on_click(move |_, window, cx| on_pick(picked.clone(), window, cx)),
            );
        }
    }

    if groups.is_empty() {
        menu = menu.item(group_label("Star models in Providers to list them here"));
    }

    menu = menu.separator();

    if let Some(effort) = effort {
        let options = effort.options();
        let on_pick = actions.pick_effort.clone();
        menu = menu.submenu(effort.row_label(), window, cx, move |mut submenu, _, _| {
            for option in &options {
                let picked = option.effort;
                let on_pick = on_pick.clone();
                submenu = submenu.item(
                    PopupMenuItem::new(option.label.clone())
                        .checked(option.checked)
                        .on_click(move |_, window, cx| on_pick(picked, window, cx)),
                );
            }

            submenu
        });
    }

    let on_manage = actions.manage.clone();

    menu.item(
        PopupMenuItem::new("Manage models…").on_click(move |_, window, cx| on_manage(window, cx)),
    )
}

/// A provider heading with room above it, so groups read apart. Kit's menu label
/// sits as tight as an item row.
fn group_label(text: &'static str) -> PopupMenuItem {
    PopupMenuItem::element(move |_, cx| {
        div()
            .debug_selector(|| "model-menu-group".to_owned())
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
    fn an_effort_belongs_to_one_model_and_account() {
        let mut first = model(Provider::ChatGpt, "gpt-6-luna");
        first.account_id = Some("account-a".to_owned());
        let mut other_account = first.clone();
        other_account.account_id = Some("account-b".to_owned());
        let mut renamed = first.clone();
        renamed.display_name = Some("GPT-6 Luna".to_owned());
        let mut efforts = ReasoningEfforts::default();

        efforts.set(&first, Some(ReasoningEffort::Low));
        efforts.set(&renamed, Some(ReasoningEffort::High));

        assert_eq!(
            efforts.get(&first),
            Some(ReasoningEffort::High),
            "the display name is not part of the model"
        );
        assert_eq!(efforts.get(&other_account), None);
        assert_eq!(efforts.0.len(), 1, "setting twice keeps one entry");

        efforts.set(&first, None);

        assert_eq!(efforts, ReasoningEfforts::default());
    }

    fn opus_levels() -> ReasoningLevels {
        ReasoningLevels {
            levels: vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::XHigh,
                ReasoningEffort::Max,
            ],
            default: Some(ReasoningEffort::Medium),
        }
    }

    fn menu_rows(choice: &EffortChoice) -> Vec<(String, bool)> {
        choice
            .options()
            .into_iter()
            .map(|option| (option.label, option.checked))
            .collect()
    }

    #[test]
    fn the_effort_menu_names_the_default_and_checks_the_choice() {
        let unchosen = EffortChoice::new(opus_levels(), None);

        assert_eq!(unchosen.row_label(), "Effort: Default");
        assert_eq!(
            menu_rows(&unchosen),
            [
                ("Default (Medium)".to_owned(), true),
                ("Low".to_owned(), false),
                ("Medium".to_owned(), false),
                ("High".to_owned(), false),
                ("Extra high".to_owned(), false),
                ("Max".to_owned(), false),
            ]
        );

        let chosen = EffortChoice::new(opus_levels(), Some(ReasoningEffort::XHigh));
        let checked: Vec<_> = chosen
            .options()
            .into_iter()
            .filter(|option| option.checked)
            .map(|option| option.effort)
            .collect();

        assert_eq!(chosen.row_label(), "Effort: Extra high");
        assert_eq!(checked, [Some(ReasoningEffort::XHigh)]);

        let unknown_default = EffortChoice::new(
            ReasoningLevels {
                levels: vec![ReasoningEffort::Off, ReasoningEffort::Low],
                default: None,
            },
            None,
        );

        assert_eq!(
            menu_rows(&unknown_default),
            [
                ("Default".to_owned(), true),
                ("Off".to_owned(), false),
                ("Low".to_owned(), false),
            ]
        );
    }

    #[test]
    fn a_level_the_model_does_not_accept_shows_as_default() {
        let stale = EffortChoice::new(opus_levels(), Some(ReasoningEffort::Minimal));

        assert_eq!(stale.chosen, None);
        assert_eq!(stale.row_label(), "Effort: Default");
        assert_eq!(
            menu_rows(&stale)
                .into_iter()
                .filter(|(_, checked)| *checked)
                .collect::<Vec<_>>(),
            [("Default (Medium)".to_owned(), true)]
        );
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
