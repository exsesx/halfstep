use std::{collections::HashMap, fs, future::Future, io, path::PathBuf, sync::Arc};

use gpui_kit::Focusable as _;
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, Selectable, Sizable, WindowExt,
    button::{Button, ButtonVariants},
    dialog::{DialogAction, DialogFooter},
    h_flex,
    input::{Input, InputEvent, InputState},
    list::ListItem,
    switch::Switch,
    v_flex,
};
use gpui_kit::{
    AnyElement, Context, Entity, EventEmitter, FontWeight, Render, Task, Window, assets, div,
    prelude::*,
};
use halfstep_core::{ChatError, ModelSelection, Provider, ProviderError};
use halfstep_providers::{
    AvailableModel, ConnectionStatus, Connections, PendingLogin, SavedAccount,
};
use serde::{Deserialize, Serialize};
use tokio::{runtime::Handle, task::AbortHandle};

use crate::{
    appearance::UiMetrics,
    files::QueuedFile,
    model_names,
    model_picker::ModelChoices,
    tooltips::tooltip,
    ui_kit::{caption, icon_button, quiet_icon_button_in, settings_rows},
};

pub(crate) const MANAGE_USAGE_URL: &str = "https://chatgpt.com/settings/usage";

/// Unstarred catalog rows drawn at once; search narrows longer catalogs. The list
/// grows with the page, so this keeps the page short.
const LISTED_MODELS: usize = 25;

pub(crate) enum ConnectionsEvent {
    ModelSelected(ModelSelection),
    SelectionCleared,
    /// Stars or provider switches changed. `saved` goes to settings, never with
    /// credentials; `menu` leaves out stars that cannot be used until their
    /// provider or ChatGPT account is connected again.
    ChoicesChanged {
        saved: ModelChoices,
        menu: ModelChoices,
    },
    /// A change to `provider`'s credentials is about to happen; a reply using it
    /// should pause first.
    PauseRequested {
        provider: Provider,
        reply: async_channel::Sender<Result<(), ChatError>>,
    },
}

/// Where a status line or message about an action is shown: in a provider's row,
/// or beside the models list for catalog work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Provider(Provider),
    Models,
}

/// The action under way, so its row says what is happening in its own words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Activity {
    Checking,
    SavingKey(Provider),
    SigningIn,
    SwitchingAccount,
    Acknowledging,
    LoadingModels,
    Disconnecting(Provider),
}

impl Activity {
    fn scope(self) -> Scope {
        match self {
            Self::SavingKey(provider) | Self::Disconnecting(provider) => Scope::Provider(provider),
            Self::SigningIn | Self::SwitchingAccount | Self::Acknowledging => {
                Scope::Provider(Provider::ChatGpt)
            }
            Self::Checking | Self::LoadingModels => Scope::Models,
        }
    }

    /// What the row shows while the action runs. Signing in has its own prompt,
    /// checking shows in every status line instead, and loading models shows as the
    /// disabled refresh button, so the models list does not shift.
    fn label(self) -> Option<&'static str> {
        match self {
            Self::Checking | Self::SigningIn | Self::LoadingModels => None,
            Self::SavingKey(_) | Self::Acknowledging => Some("Saving…"),
            Self::SwitchingAccount => Some("Switching account…"),
            Self::Disconnecting(Provider::ChatGpt) => Some("Signing out…"),
            Self::Disconnecting(_) => Some("Removing key…"),
        }
    }
}

const MODELS_HINT: &str = "Star the models you want in the composer's model menu.";

fn model_selection(
    provider: Provider,
    model: &AvailableModel,
    status: &ConnectionStatus,
) -> ModelSelection {
    ModelSelection {
        provider,
        model: model.id.clone(),
        display_name: Some(model.name.clone()),
        account_id: account_id(status).map(str::to_owned),
    }
}

fn account_id(status: &ConnectionStatus) -> Option<&str> {
    match status {
        ConnectionStatus::ChatGpt { account, .. } => Some(account.id.as_str()),
        _ => None,
    }
}

fn has_credential(status: &ConnectionStatus) -> bool {
    !matches!(status, ConnectionStatus::Disconnected)
}

/// A provider's live catalog. A ChatGPT catalog belongs to the account that loaded it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Catalog {
    account_id: Option<String>,
    models: Vec<AvailableModel>,
}

/// What a status change made unusable, so the owner can be told.
#[derive(Debug, Default, PartialEq, Eq)]
struct Invalidated {
    selection: bool,
    choices: bool,
    catalog: bool,
}

/// Loaded catalogs saved beside the settings, so Connections lists models at launch
/// without fetching them. It holds model IDs, names, and the ChatGPT account each
/// list belongs to, never credentials. A status check drops a saved catalog whose
/// account or key is gone, as it does a live one.
#[derive(Clone)]
pub(crate) struct CatalogCache {
    file: Arc<QueuedFile>,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
struct SavedCatalog {
    provider: Provider,
    account_id: Option<String>,
    models: Vec<AvailableModel>,
}

impl CatalogCache {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            file: Arc::new(QueuedFile::new(path)),
        }
    }

    /// The saved catalogs. A missing or unreadable file is an empty cache: the next
    /// refresh replaces it.
    fn load(&self) -> HashMap<Provider, Catalog> {
        let Ok(bytes) = fs::read(self.file.path()) else {
            return HashMap::new();
        };
        let Ok(saved) = serde_json::from_slice::<Vec<SavedCatalog>>(&bytes) else {
            return HashMap::new();
        };

        saved
            .into_iter()
            .map(|catalog| {
                let models = catalog.models;

                (
                    catalog.provider,
                    Catalog {
                        account_id: catalog.account_id,
                        models,
                    },
                )
            })
            .collect()
    }

    /// Queues `catalogs` for [`QueuedFile::write_queued`].
    fn queue(&self, catalogs: &HashMap<Provider, Catalog>) -> io::Result<()> {
        let saved: Vec<_> = Provider::ALL
            .into_iter()
            .filter_map(|provider| {
                let catalog = catalogs.get(&provider)?;

                Some(SavedCatalog {
                    provider,
                    account_id: catalog.account_id.clone(),
                    models: catalog.models.clone(),
                })
            })
            .collect();
        self.file.queue(serde_json::to_vec(&saved)?);

        Ok(())
    }

    #[cfg(test)]
    fn save(&self, catalogs: &HashMap<Provider, Catalog>) -> io::Result<()> {
        self.queue(catalogs)?;

        self.file.write_queued().unwrap_or(Ok(()))
    }
}

/// Connection state apart from the view, so status changes are testable without GPUI.
#[derive(Default)]
struct ConnectionState {
    statuses: HashMap<Provider, ConnectionStatus>,
    catalogs: HashMap<Provider, Catalog>,
    selection: Option<ModelSelection>,
    choices: ModelChoices,
}

impl ConnectionState {
    fn status(&self, provider: Provider) -> &ConnectionStatus {
        self.statuses
            .get(&provider)
            .unwrap_or(&ConnectionStatus::Disconnected)
    }

    fn is_listed(&self, provider: Provider) -> bool {
        self.choices.is_enabled(provider) && self.status(provider).is_connected()
    }

    /// Whether `selection` can be used with the statuses read so far. A provider
    /// not read yet counts as usable, so stars show at launch before its status.
    fn is_usable(&self, selection: &ModelSelection) -> bool {
        let Some(status) = self.statuses.get(&selection.provider) else {
            return true;
        };

        has_credential(status)
            && (selection.provider != Provider::ChatGpt
                || selection.account_id.as_deref() == account_id(status))
    }

    /// The choices the composer menu offers: stars of a signed-out provider or of
    /// another ChatGPT account are kept for reconnecting, not offered.
    fn menu_choices(&self) -> ModelChoices {
        let mut choices = self.choices.clone();
        choices.retain_favorites(|favorite| self.is_usable(favorite));

        choices
    }

    /// The first model to use when none is chosen: a usable star, else the first
    /// model of a loaded ChatGPT or Anthropic catalog, which list their current
    /// chat models first. OpenAI and OpenRouter catalogs mix in models that cannot
    /// chat, in no useful order, so they wait for a choice.
    fn default_model(&self) -> Option<ModelSelection> {
        let starred = Provider::ALL
            .into_iter()
            .filter(|provider| self.is_listed(*provider))
            .find_map(|provider| {
                self.choices
                    .favorites
                    .iter()
                    .find(|favorite| favorite.provider == provider && self.is_usable(favorite))
            });
        if let Some(starred) = starred {
            return Some(starred.clone());
        }

        [Provider::ChatGpt, Provider::Anthropic]
            .into_iter()
            .filter(|provider| self.is_listed(*provider))
            .find_map(|provider| {
                let model = self.catalogs.get(&provider)?.models.first()?;

                Some(model_selection(provider, model, self.status(provider)))
            })
    }

    /// Records a freshly read status. Losing the credential, or a different ChatGPT
    /// account, drops that provider's catalog and current model; its stars stay
    /// saved but leave the menu until it connects again.
    fn apply_status(&mut self, provider: Provider, status: ConnectionStatus) -> Invalidated {
        let connected = has_credential(&status);
        let account = account_id(&status).map(str::to_owned);
        let usable = |selection: &ModelSelection| {
            selection.provider != provider
                || (connected && (provider != Provider::ChatGpt || selection.account_id == account))
        };
        let mut invalidated = Invalidated::default();
        let menu_before = self.menu_choices();

        if self
            .catalogs
            .get(&provider)
            .is_some_and(|catalog| !connected || catalog.account_id != account)
        {
            self.catalogs.remove(&provider);
            invalidated.catalog = true;
        }

        if self
            .selection
            .as_ref()
            .is_some_and(|selection| !usable(selection))
        {
            self.selection = None;
            invalidated.selection = true;
        }

        self.statuses.insert(provider, status);
        invalidated.choices = self.menu_choices() != menu_before;

        invalidated
    }

    fn load_catalog(&mut self, provider: Provider, models: Vec<AvailableModel>) -> bool {
        let status = self.status(provider).clone();
        let mut renamed = false;

        if let Some(selection) = self.selection.as_mut()
            && selection.provider == provider
            && let Some(model) = models.iter().find(|model| model.id == selection.model)
            && selection.display_name.as_deref() != Some(model.name.as_str())
        {
            selection.display_name = Some(model.name.clone());
            renamed = true;
        }

        self.catalogs.insert(
            provider,
            Catalog {
                account_id: account_id(&status).map(str::to_owned),
                models,
            },
        );

        renamed
    }

    /// Starred models first, then the loaded catalogs of providers that are on, all
    /// filtered by `query`. Returns the rows and how many unstarred models matched.
    fn model_rows(&self, query: &str) -> (Vec<ModelSelection>, usize) {
        let query = query.trim();
        let query_lower = if query.is_ascii() {
            None
        } else {
            Some(query.to_lowercase())
        };
        let contains_query = |haystack: &str| {
            if query.is_empty() {
                return true;
            }
            match &query_lower {
                None => contains_ascii_case_insensitive(haystack, query),
                Some(lower) => haystack.to_lowercase().contains(lower.as_str()),
            }
        };
        let matches_selection = |selection: &ModelSelection| {
            query.is_empty()
                || contains_query(selection.model.as_str())
                || contains_query(selection.provider.display_name())
                || contains_query(model_names::display_name_cow(selection).as_ref())
        };

        let mut rows: Vec<ModelSelection> = Provider::ALL
            .into_iter()
            .filter(|provider| self.choices.is_enabled(*provider))
            .flat_map(|provider| {
                self.choices
                    .favorites
                    .iter()
                    .filter(move |favorite| favorite.provider == provider)
            })
            .filter(|favorite| self.is_usable(favorite) && matches_selection(favorite))
            .cloned()
            .collect();

        let mut matched = 0usize;
        let mut unstarred_added = 0usize;

        for provider in Provider::ALL {
            if !self.is_listed(provider) {
                continue;
            }
            let status = self.status(provider);
            let current_account = account_id(status);
            let provider_matches = !query.is_empty() && contains_query(provider.display_name());
            let Some(catalog) = self.catalogs.get(&provider) else {
                continue;
            };

            for model in &catalog.models {
                let is_favorite = self.choices.favorites.iter().any(|favorite| {
                    favorite.provider == provider
                        && favorite.model == model.id
                        && favorite.account_id.as_deref() == current_account
                });
                if is_favorite {
                    continue;
                }

                let matches = query.is_empty()
                    || provider_matches
                    || contains_query(&model.id)
                    || contains_query(&model.name)
                    || {
                        let candidate = model_selection(provider, model, status);
                        contains_query(model_names::display_name_cow(&candidate).as_ref())
                    };
                if !matches {
                    continue;
                }

                matched += 1;
                if unstarred_added < LISTED_MODELS {
                    rows.push(model_selection(provider, model, status));
                    unstarred_added += 1;
                }
            }
        }

        (rows, matched)
    }
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    let needle = needle.as_bytes();
    if needle.is_empty() {
        return true;
    }

    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

pub(crate) struct ConnectionsView {
    connections: Connections,
    runtime: Handle,
    state: ConnectionState,
    /// Where loaded catalogs are saved; `None` keeps them for this launch only.
    catalog_cache: Option<CatalogCache>,
    status_loaded: bool,
    accounts: Vec<SavedAccount>,
    /// The provider whose key field or sign-in is open.
    setup: Option<Provider>,
    key_input: Entity<InputState>,
    search: Entity<InputState>,
    /// Whether the key and search fields were focused with Tab, read once per
    /// render; only then do they show a focus ring.
    key_ring: bool,
    search_ring: bool,
    catalog_errors: Vec<(Provider, String)>,
    activity: Option<Activity>,
    signing_in: bool,
    message: Option<(Scope, String)>,
    error: Option<(Scope, String)>,
    operation: Option<AbortHandle>,
    bridge: Option<Task<()>>,
}

impl EventEmitter<ConnectionsEvent> for ConnectionsView {}

impl ConnectionsView {
    pub(crate) fn new(
        connections: Connections,
        runtime: Handle,
        initial_selection: Option<ModelSelection>,
        choices: ModelChoices,
        catalog_cache: Option<CatalogCache>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let key_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Paste your API key")
        });
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search models"));
        cx.subscribe_in(&key_input, window, |this, _, event, window, cx| {
            if let InputEvent::PressEnter { .. } = event
                && let Some(provider) = this.setup
            {
                this.save_key(provider, window, cx);
            }
        })
        .detach();
        cx.subscribe(&search, |_, _, event, cx| {
            if let InputEvent::Change = event {
                cx.notify();
            }
        })
        .detach();

        let catalogs = catalog_cache
            .as_ref()
            .map(CatalogCache::load)
            .unwrap_or_default();
        for (provider, catalog) in &catalogs {
            connections.restore_catalog(
                *provider,
                catalog.account_id.clone(),
                catalog.models.clone(),
            );
        }

        Self {
            connections,
            runtime,
            state: ConnectionState {
                selection: initial_selection.filter(|selection| !selection.model.is_empty()),
                choices,
                catalogs,
                ..ConnectionState::default()
            },
            catalog_cache,
            status_loaded: false,
            accounts: vec![],
            setup: None,
            key_input,
            search,
            key_ring: false,
            search_ring: false,
            catalog_errors: vec![],
            activity: None,
            signing_in: false,
            message: None,
            error: None,
            operation: None,
            bridge: None,
        }
    }

    /// Reloads every provider's status, unless an action is still running: starting
    /// a new one would abort it, and a sign-in waiting on the browser would be lost.
    pub(crate) fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.operation.is_some() {
            return;
        }
        let connections = self.connections.clone();
        self.run(
            Activity::Checking,
            async move { connections.overview().await },
            |this, overview, _, cx| {
                for (provider, status) in overview.statuses {
                    let invalidated = this.state.apply_status(provider, status);
                    this.publish(invalidated, cx);
                }
                this.status_loaded = true;
                this.accounts = overview.accounts;
            },
            window,
            cx,
        );
    }

    /// Mirrors a model chosen elsewhere, such as the composer's menu.
    pub(crate) fn set_selection(
        &mut self,
        selection: Option<ModelSelection>,
        cx: &mut Context<Self>,
    ) {
        self.state.selection = selection;
        cx.notify();
    }

    pub(crate) fn cancel_pending(&mut self, cx: &mut Context<Self>) {
        if let Some(operation) = self.operation.take() {
            operation.abort();
        }
        self.bridge = None;
        self.activity = None;
        self.signing_in = false;
        cx.notify();
    }

    /// Empties the key field once Providers is out of view, so a pasted key that was
    /// never saved does not stay in memory. The open setup and any running save or
    /// sign-in carry on.
    pub(crate) fn clear_unsaved_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.key_input
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    fn busy(&self) -> bool {
        self.activity.is_some()
    }

    fn run<T: Send + 'static>(
        &mut self,
        activity: Activity,
        future: impl Future<Output = Result<T, ProviderError>> + Send + 'static,
        complete: impl FnOnce(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(operation) = self.operation.take() {
            operation.abort();
        }
        self.activity = Some(activity);
        self.error = None;
        self.message = None;
        let task = self.runtime.spawn(future);
        self.operation = Some(task.abort_handle());
        self.bridge = Some(cx.spawn_in(window, async move |view, cx| {
            let result = task.await;
            let _ = view.update_in(cx, |this, window, cx| {
                this.operation = None;
                this.activity = None;
                match result {
                    Ok(Ok(value)) => complete(this, value, window, cx),
                    Ok(Err(error)) => {
                        this.signing_in = false;
                        this.error = Some((activity.scope(), error.message));
                    }
                    Err(error) if error.is_cancelled() => this.signing_in = false,
                    Err(_) => {
                        this.signing_in = false;
                        this.error = Some((
                            activity.scope(),
                            "The connection action was interrupted. Try again.".into(),
                        ));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Runs a change to `provider`'s credentials once a reply using it has paused.
    fn mutate<T: Send + 'static>(
        &mut self,
        provider: Provider,
        activity: Activity,
        future: impl Future<Output = Result<T, ProviderError>> + Send + 'static,
        complete: impl FnOnce(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (sender, receiver) = async_channel::bounded(1);
        cx.emit(ConnectionsEvent::PauseRequested {
            provider,
            reply: sender,
        });
        self.run(
            activity,
            async move {
                receiver
                    .recv()
                    .await
                    .map_err(|_| ProviderError {
                        message:
                            "Could not pause the conversation before changing this connection."
                                .into(),
                    })?
                    .map_err(|error| ProviderError {
                        message: error.to_string(),
                    })?;

                future.await
            },
            complete,
            window,
            cx,
        );
    }

    fn publish(&self, invalidated: Invalidated, cx: &mut Context<Self>) {
        if invalidated.catalog {
            self.save_catalogs(cx);
        }
        if invalidated.selection {
            cx.emit(ConnectionsEvent::SelectionCleared);
        }
        if invalidated.choices {
            self.emit_choices(cx);
        }
    }

    fn emit_choices(&self, cx: &mut Context<Self>) {
        cx.emit(ConnectionsEvent::ChoicesChanged {
            saved: self.state.choices.clone(),
            menu: self.state.menu_choices(),
        });
    }

    /// Writes catalogs still queued, so quitting right after a change keeps it.
    pub(crate) fn write_queued_catalogs(&self) {
        if let Some(cache) = &self.catalog_cache {
            let _ = cache.file.write_queued();
        }
    }

    /// Saves the loaded catalogs. A failed write only costs a fetch next launch, so
    /// it is not reported.
    fn save_catalogs(&self, cx: &mut Context<Self>) {
        let Some(cache) = self.catalog_cache.clone() else {
            return;
        };

        if cache.queue(&self.state.catalogs).is_ok() {
            cx.background_spawn(async move { cache.file.write_queued() })
                .detach();
        }
    }

    fn apply_status(
        &mut self,
        provider: Provider,
        status: ConnectionStatus,
        cx: &mut Context<Self>,
    ) {
        let invalidated = self.state.apply_status(provider, status);
        self.status_loaded = true;
        self.publish(invalidated, cx);
    }

    fn open_setup(
        &mut self,
        provider: Option<Provider>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.setup != provider {
            self.key_input
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.setup = provider;
        cx.notify();
    }

    /// The switch on a provider row. Turning on a provider without a credential opens
    /// its key field or sign-in; turning one off hides its models and keeps the key.
    fn switch_provider(
        &mut self,
        provider: Provider,
        on: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let connected = has_credential(self.state.status(provider));
        self.message = None;
        self.error = None;

        if on {
            self.state.choices.set_enabled(provider, true);
            if !connected {
                self.open_setup(Some(provider), window, cx);
            }
        } else if !connected && self.setup == Some(provider) {
            self.open_setup(None, window, cx);
        } else {
            self.state.choices.set_enabled(provider, false);
            if self.setup == Some(provider) {
                self.open_setup(None, window, cx);
            }
            if self
                .state
                .selection
                .as_ref()
                .is_some_and(|selection| selection.provider == provider)
            {
                self.state.selection = None;
                cx.emit(ConnectionsEvent::SelectionCleared);
            }
        }

        self.emit_choices(cx);
        cx.notify();
    }

    fn choose_model(&mut self, selection: ModelSelection, cx: &mut Context<Self>) {
        self.state.selection = Some(selection.clone());
        self.message = None;
        cx.emit(ConnectionsEvent::ModelSelected(selection));
        cx.notify();
    }

    fn toggle_favorite(&mut self, selection: &ModelSelection, cx: &mut Context<Self>) {
        self.state.choices.toggle_favorite(selection);
        self.emit_choices(cx);
        cx.notify();
    }

    /// Fetches the live catalogs of `providers`. One provider's failure does not hide
    /// the others' models.
    fn load_models(
        &mut self,
        providers: Vec<Provider>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if providers.is_empty() {
            self.message = Some((
                Scope::Models,
                "Turn on a connected provider to load its models.".into(),
            ));
            cx.notify();

            return;
        }

        let connections = self.connections.clone();
        self.run(
            Activity::LoadingModels,
            async move {
                let mut tasks = tokio::task::JoinSet::new();
                for (order, provider) in providers.into_iter().enumerate() {
                    let connections = connections.clone();
                    tasks.spawn(
                        async move { (order, provider, connections.models(provider).await) },
                    );
                }
                let mut results = Vec::new();
                while let Some(joined) = tasks.join_next().await {
                    if let Ok(entry) = joined {
                        results.push(entry);
                    }
                }
                results.sort_by_key(|(order, _, _)| *order);

                Ok(results
                    .into_iter()
                    .map(|(_, provider, result)| (provider, result))
                    .collect::<Vec<_>>())
            },
            |this, results, _, cx| {
                let mut count = 0;
                this.catalog_errors.clear();

                for (provider, result) in results {
                    match result {
                        Ok(models) => {
                            count += models.len();
                            if this.state.load_catalog(provider, models)
                                && let Some(selection) = this.state.selection.clone()
                            {
                                cx.emit(ConnectionsEvent::ModelSelected(selection));
                            }
                        }
                        Err(error) => this.catalog_errors.push((provider, error.message)),
                    }
                }
                this.save_catalogs(cx);

                if this.state.selection.is_none()
                    && let Some(selection) = this.state.default_model()
                {
                    this.choose_model(selection, cx);
                }

                let message = if count == 0 && this.catalog_errors.is_empty() {
                    "No models were returned. Check account access and try again."
                } else {
                    MODELS_HINT
                };
                this.message = Some((Scope::Models, message.into()));
            },
            window,
            cx,
        );
    }

    fn listed_providers(&self) -> Vec<Provider> {
        Provider::ALL
            .into_iter()
            .filter(|provider| self.state.is_listed(*provider))
            .collect()
    }

    fn save_key(&mut self, provider: Provider, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.key_input.read(cx).value().to_string();
        if key.trim().is_empty() {
            self.error = Some((
                Scope::Provider(provider),
                "Paste an API key before saving.".into(),
            ));
            cx.notify();

            return;
        }

        self.key_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        let connections = self.connections.clone();
        self.mutate(
            provider,
            Activity::SavingKey(provider),
            async move { connections.save_api_key(provider, key).await },
            move |this, status, window, cx| {
                // A new key may reach a different account, so its old catalog is dropped.
                this.state.catalogs.remove(&provider);
                this.save_catalogs(cx);
                this.apply_status(provider, status, cx);
                this.open_setup(None, window, cx);
                if this.state.is_listed(provider) {
                    this.load_models(vec![provider], window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn start_login(&mut self, new_account: bool, window: &mut Window, cx: &mut Context<Self>) {
        let connections = self.connections.clone();
        self.signing_in = true;
        self.mutate(
            Provider::ChatGpt,
            Activity::SigningIn,
            async move {
                if new_account {
                    connections.begin_add_chatgpt_account().await
                } else {
                    connections.begin_chatgpt_login().await
                }
            },
            |this, pending, window, cx| {
                cx.open_url(&pending.authorization_url);
                this.wait_for_login(pending, window, cx);
            },
            window,
            cx,
        );
    }

    fn wait_for_login(
        &mut self,
        pending: PendingLogin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let connections = self.connections.clone();
        self.mutate(
            Provider::ChatGpt,
            Activity::SigningIn,
            async move {
                let status = pending.finish().await?;
                let accounts = connections.accounts().await?;
                let notice = connections.needs_plan_notice().await?;

                Ok((status, accounts, notice))
            },
            |this, (status, accounts, notice), window, cx| {
                this.signing_in = false;
                this.accounts = accounts;
                this.apply_status(Provider::ChatGpt, status, cx);
                this.open_setup(None, window, cx);
                if notice {
                    this.show_plan_notice(window, cx);
                } else if this.state.status(Provider::ChatGpt).is_connected() {
                    this.load_models(vec![Provider::ChatGpt], window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn show_plan_notice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let owner = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let owner = owner.clone();
            dialog.title("You're using your ChatGPT plan")
                .close_button(false)
                .overlay_closable(false)
                .child("Eligible requests in Halfstep use your ChatGPT plan or credits balance. You can manage usage in ChatGPT settings.")
                .footer(DialogFooter::new().child(DialogAction::new().child(Button::new("acknowledge-chatgpt-plan").with_size(UiMetrics::read(cx).control_size()).primary().label("Got it"))))
                .on_ok(move |_, window, cx| {
                    let _ = owner.update(cx, |this, cx| {
                        let connections = this.connections.clone();
                        this.mutate(Provider::ChatGpt, Activity::Acknowledging, async move { connections.acknowledge_plan_notice().await }, |this, (), window, cx| this.load_models(vec![Provider::ChatGpt], window, cx), window, cx);
                    });

                    true
                })
        });
    }

    fn choose_account(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .accounts
            .iter()
            .any(|account| account.active && account.id == id)
        {
            return;
        }

        let connections = self.connections.clone();
        self.mutate(
            Provider::ChatGpt,
            Activity::SwitchingAccount,
            async move {
                let status = connections.select_account(&id).await?;
                let accounts = connections.accounts().await?;

                Ok((status, accounts))
            },
            |this, (status, accounts), window, cx| {
                this.accounts = accounts;
                this.apply_status(Provider::ChatGpt, status, cx);
                if this.state.status(Provider::ChatGpt).is_connected() {
                    this.load_models(vec![Provider::ChatGpt], window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn disconnect(&mut self, provider: Provider, window: &mut Window, cx: &mut Context<Self>) {
        let connections = self.connections.clone();
        self.mutate(
            provider,
            Activity::Disconnecting(provider),
            async move {
                let result = connections.disconnect(provider).await;
                let status = connections.status(provider).await?;
                let accounts = connections.accounts().await?;

                Ok((status, accounts, result.err()))
            },
            move |this, (status, accounts, error), _, cx| {
                this.accounts = accounts;
                this.error = error.map(|error| (Scope::Provider(provider), error.message));
                this.apply_status(provider, status, cx);
            },
            window,
            cx,
        );
    }

    fn status_line(&self, provider: Provider, cx: &mut Context<Self>) -> AnyElement {
        let metrics = UiMetrics::read(cx);
        let status = self.state.status(provider);
        let muted = cx.theme().muted_foreground;
        let text = match status {
            _ if self.activity == Some(Activity::Checking) && !self.status_loaded => {
                "Checking…".into()
            }
            _ if !self.status_loaded => String::new(),
            ConnectionStatus::Disconnected => "Not connected".into(),
            ConnectionStatus::ApiKeySaved => "Connected with an API key".into(),
            ConnectionStatus::ChatGpt {
                account,
                plan_enabled: true,
            } => format!("Using ChatGPT plan · {}", account.label),
            ConnectionStatus::ChatGpt { .. } => status.label(),
        };

        h_flex()
            .gap(metrics.spacing(4.))
            .min_w_0()
            .when(self.status_loaded && status.is_connected(), |row| {
                row.child(
                    Icon::new(assets::IconName::CircleCheck)
                        .xsmall()
                        .flex_none()
                        .text_color(cx.theme().success),
                )
            })
            .child(div().text_xs().text_color(muted).truncate().child(text))
            .into_any_element()
    }

    /// The running action's words, then the last message and error, for `scope`.
    /// Errors are announced as alerts and the rest as status updates.
    fn scope_notes(&self, scope: Scope, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let id = match scope {
            Scope::Provider(provider) => Provider::ALL
                .iter()
                .position(|listed| *listed == provider)
                .unwrap_or_default(),
            Scope::Models => Provider::ALL.len(),
        };
        let activity = self
            .activity
            .filter(|activity| activity.scope() == scope)
            .and_then(Activity::label);
        let message = self
            .message
            .as_ref()
            .filter(|(at, _)| *at == scope)
            .map(|(_, message)| message.clone());
        let error = self
            .error
            .as_ref()
            .filter(|(at, _)| *at == scope)
            .map(|(_, error)| error.clone());
        let mut notes = Vec::new();

        if let Some(activity) = activity {
            notes.push(
                div()
                    .id(("connection-activity", id))
                    .role(gpui_kit::Role::Status)
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(activity)
                    .into_any_element(),
            );
        }

        // The models list always has one line above it, so loading does not move it.
        let message = message
            .or_else(|| (scope == Scope::Models && error.is_none()).then(|| MODELS_HINT.into()));

        if let Some(message) = message {
            notes.push(
                div()
                    .id(("connection-message", id))
                    .role(gpui_kit::Role::Status)
                    .text_xs()
                    .child(message)
                    .into_any_element(),
            );
        }

        if let Some(error) = error {
            notes.push(
                div()
                    .id(("connection-error", id))
                    .role(gpui_kit::Role::Alert)
                    .text_xs()
                    .text_color(cx.theme().danger)
                    .child(error)
                    .into_any_element(),
            );
        }

        notes
    }

    fn provider_row(&self, index: usize, provider: Provider, cx: &mut Context<Self>) -> AnyElement {
        let metrics = UiMetrics::read(cx);
        let name = provider.display_name();
        let status = self.state.status(provider);
        let connected = has_credential(status);
        let setup = self.setup == Some(provider);
        let on = setup || (connected && self.state.choices.is_enabled(provider));

        v_flex()
            .id(("provider-row", index))
            .px(metrics.spacing(12.))
            .py(metrics.spacing(8.))
            .gap(metrics.spacing(8.))
            .child(
                h_flex()
                    .gap(metrics.spacing(8.))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(name))
                            .child(self.status_line(provider, cx)),
                    )
                    .when(connected, |row| {
                        row.child(
                            Button::new(("disconnect-provider", index))
                                .ghost()
                                .small()
                                .label(if provider == Provider::ChatGpt {
                                    "Sign out"
                                } else {
                                    "Remove key"
                                })
                                .disabled(self.busy())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.disconnect(provider, window, cx)
                                })),
                        )
                    })
                    .child(
                        Switch::new(("provider-switch", index))
                            .with_size(metrics.control_size())
                            .accessibility_id(format!("providers.switch-{index}"))
                            .accessibility_label(format!("Use {name}"))
                            .checked(on)
                            .disabled(self.busy())
                            .on_click(cx.listener(move |this, on, window, cx| {
                                this.switch_provider(provider, *on, window, cx)
                            })),
                    ),
            )
            .children(self.scope_notes(Scope::Provider(provider), cx))
            .when(setup && provider != Provider::ChatGpt, |row| {
                row.child(self.key_setup(provider, cx))
            })
            .when(
                provider == Provider::ChatGpt && (setup || connected),
                |row| row.child(self.chatgpt_controls(connected, cx)),
            )
            .into_any_element()
    }

    fn key_setup(&self, provider: Provider, cx: &mut Context<Self>) -> AnyElement {
        let metrics = UiMetrics::read(cx);

        v_flex()
            .gap(metrics.spacing(6.))
            .child(
                h_flex()
                    .gap(metrics.spacing(8.))
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.key_input)
                                .with_size(metrics.control_size())
                                .focus_bordered(self.key_ring)
                                .id("provider-api-key")
                                .disabled(self.busy())
                                .accessibility_id("providers.api-key")
                                .aria_label(format!("{} API key", provider.display_name())),
                        ),
                    )
                    .child(
                        Button::new("save-provider-key")
                            .primary()
                            .with_size(metrics.control_size())
                            .label("Save")
                            .disabled(self.busy())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.save_key(provider, window, cx)
                            })),
                    ),
            )
            .child(caption("Billed separately by this provider.", cx))
            .into_any_element()
    }

    fn chatgpt_controls(&self, connected: bool, cx: &mut Context<Self>) -> AnyElement {
        let metrics = UiMetrics::read(cx);

        v_flex()
            .gap(metrics.spacing(8.))
            .when(!connected, |controls| {
                controls.child(caption(
                    "Eligible requests use your ChatGPT plan or credits balance. Halfstep does not import your ChatGPT conversations or memory.",
                    cx,
                ))
            })
            .when(self.accounts.len() > 1, |controls| {
                controls.child(
                    h_flex()
                        .gap(metrics.spacing(4.))
                        .flex_wrap()
                        .children(self.accounts.iter().map(|account| {
                            let id = account.id.clone();
                            Button::new(format!("chatgpt-account-{}", account.id))
                                .outline()
                                .small()
                                .label(account.label.clone())
                                .selected(account.active)
                                .disabled(self.busy())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.choose_account(id.clone(), window, cx)
                                }))
                        })),
                )
            })
            .child(
                h_flex()
                    .gap(metrics.spacing(8.))
                    .flex_wrap()
                    .when(!connected, |row| {
                        row.child(
                            Button::new("continue-chatgpt")
                                .primary()
                                .with_size(metrics.control_size())
                                .label("Continue with ChatGPT")
                                .disabled(self.busy())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.start_login(false, window, cx)
                                })),
                        )
                    })
                    .when(connected, |row| {
                        row.child(
                            Button::new("add-chatgpt-account")
                                .ghost()
                                .small()
                                .label("Add account")
                                .disabled(self.busy())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.start_login(true, window, cx)
                                })),
                        )
                    })
                    .child(
                        Button::new("manage-chatgpt-usage")
                            .link()
                            .small()
                            .label("Manage usage")
                            .on_click(|_, _, cx| cx.open_url(MANAGE_USAGE_URL)),
                    ),
            )
            .when(self.signing_in, |controls| {
                controls.child(
                    h_flex()
                        .gap(metrics.spacing(12.))
                        .items_center()
                        .child(div().text_xs().child("Finish signing in with your browser."))
                        .child(
                            Button::new("cancel-chatgpt-login")
                                .ghost()
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.cancel_pending(cx);
                                    this.refresh(window, cx);
                                })),
                        ),
                )
            })
            .into_any_element()
    }

    /// One model in the list: the whole row uses the model, the current model has a
    /// check in a leading column like the composer's menu, and the star sits at the
    /// trailing edge. Rows under Starred name their provider, since providers mix there.
    fn model_row(
        &self,
        index: usize,
        selection: ModelSelection,
        starred: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let metrics = UiMetrics::read(cx);
        let name = model_names::display_name(&selection);
        let provider = selection.provider.display_name();
        let current = self
            .state
            .selection
            .as_ref()
            .is_some_and(|current| current.same_target(&selection));
        let star_label = if starred { "Unstar" } else { "Star" };
        // Starred and unstarred share one neutral color; only the fill differs.
        let star_color = cx.theme().muted_foreground;
        let star = selection.clone();

        let star_button = quiet_icon_button_in(Button::new(("model-star", index)), star_color, cx)
            .icon(
                Icon::new(if starred {
                    assets::IconName::StarFill
                } else {
                    assets::IconName::Star
                })
                .text_color(star_color),
            )
            .debug_selector(move || format!("model-star-{index}"))
            .accessibility_id(format!("providers.star-{index}"))
            .accessibility_label(format!("{star_label} {name}"))
            .on_click(cx.listener(move |this, _, _, cx| {
                // The row behind the star would otherwise also use the model.
                cx.stop_propagation();
                this.toggle_favorite(&star, cx);
            }));

        ListItem::new(("model-row", index))
            .h(metrics.spacing(36.))
            .px(metrics.spacing(8.))
            .rounded(cx.theme().radius)
            .text_sm()
            .accessibility_label(format!("Use {name} from {provider}"))
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap(metrics.spacing(8.))
                    .child(
                        h_flex()
                            .flex_none()
                            .w(metrics.text(16.))
                            .justify_center()
                            .when(current, |slot| {
                                slot.child(Icon::new(assets::IconName::Check).xsmall())
                            }),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(name))
                    .when(starred, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(provider),
                        )
                    })
                    .child(tooltip(
                        ("model-star-tooltip", index),
                        star_label,
                        star_button,
                    )),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.choose_model(selection.clone(), cx)))
            .into_any_element()
    }

    fn model_group_heading(&self, heading: &'static str, cx: &mut Context<Self>) -> AnyElement {
        let metrics = UiMetrics::read(cx);

        div()
            .px(metrics.spacing(8.))
            .pt(metrics.spacing(8.))
            .pb(metrics.spacing(4.))
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(cx.theme().muted_foreground)
            .child(heading)
            .into_any_element()
    }

    /// The models list sits in a fixed-height scroll box, so searching changes what
    /// the box shows and never the height of the panel around it.
    fn models_section(&self, cx: &mut Context<Self>) -> AnyElement {
        let metrics = UiMetrics::read(cx);
        let muted = cx.theme().muted_foreground;
        let query = self.search.read(cx).value().to_string();
        let (rows, matched) = self.state.model_rows(&query);
        let listed = self.listed_providers();
        let hidden = matched.saturating_sub(LISTED_MODELS);
        let empty = if listed.is_empty() {
            "Turn on a connected provider to list its models."
        } else if query.trim().is_empty() {
            "Refresh models to load the catalogs of the providers that are on."
        } else {
            "No models match this search."
        };

        let mut list = v_flex().p(metrics.spacing(4.));
        let mut group = None;

        if rows.is_empty() {
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .px(metrics.spacing(16.))
                    .py(metrics.spacing(24.))
                    .text_xs()
                    .text_color(muted)
                    .child(empty),
            );
        }

        // Starred rows come first, then each provider's catalog in provider order.
        for (index, selection) in rows.into_iter().enumerate() {
            let starred = self.state.choices.is_favorite(&selection);
            let heading = if starred {
                "Starred"
            } else {
                selection.provider.display_name()
            };

            if group != Some(heading) {
                group = Some(heading);
                list = list.child(self.model_group_heading(heading, cx));
            }

            list = list.child(self.model_row(index, selection, starred, cx));
        }

        if hidden > 0 {
            list = list.child(
                div()
                    .px(metrics.spacing(8.))
                    .py(metrics.spacing(8.))
                    .text_xs()
                    .text_color(muted)
                    .child(format!("{hidden} more models. Search to narrow the list.")),
            );
        }

        v_flex()
            .gap(metrics.spacing(8.))
            .child(
                h_flex()
                    .justify_between()
                    .gap(metrics.spacing(12.))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("Models"),
                    )
                    .child(
                        icon_button(
                            "load-provider-models",
                            assets::IconName::RefreshCw,
                            "Refresh models",
                        )
                        .disabled(self.busy() || listed.is_empty())
                        .on_click(cx.listener(|this, _, window, cx| {
                            let providers = this.listed_providers();
                            this.load_models(providers, window, cx)
                        })),
                    ),
            )
            .child(
                Input::new(&self.search)
                    .with_size(metrics.control_size())
                    .focus_bordered(self.search_ring)
                    .id("model-search")
                    .cleanable(true)
                    .accessibility_id("providers.model-search")
                    .aria_label("Search models"),
            )
            .children(self.scope_notes(Scope::Models, cx))
            .children(
                self.catalog_errors
                    .iter()
                    .enumerate()
                    .map(|(index, (provider, error))| {
                        div()
                            .id(("catalog-error", index))
                            .role(gpui_kit::Role::Alert)
                            .text_xs()
                            .text_color(cx.theme().danger)
                            .child(format!("{}: {error}", provider.display_name()))
                    }),
            )
            .child(
                div()
                    .id("model-list")
                    .rounded(cx.theme().radius_lg)
                    .border_1()
                    .border_color(cx.theme().border)
                    .overflow_hidden()
                    .child(list.w_full()),
            )
            .into_any_element()
    }
}

impl Drop for ConnectionsView {
    fn drop(&mut self) {
        if let Some(operation) = self.operation.take() {
            operation.abort();
        }
    }
}

impl Render for ConnectionsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let metrics = UiMetrics::read(cx);
        self.key_ring = crate::ui_kit::keyboard_focused(
            "api-key-focus",
            &self.key_input.focus_handle(cx),
            window,
            cx,
        );
        self.search_ring = crate::ui_kit::keyboard_focused(
            "model-search-focus",
            &self.search.focus_handle(cx),
            window,
            cx,
        );
        let rows: Vec<_> = Provider::ALL
            .into_iter()
            .enumerate()
            .map(|(index, provider)| self.provider_row(index, provider, cx))
            .collect();

        v_flex()
            .id("connections-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(metrics.spacing(20.))
            .pb(metrics.spacing(20.))
            .gap(metrics.spacing(16.))
            .child(caption(
                "Turn on the providers you use, then star models to list them in the composer's model menu.",
                cx,
            ))
            .child(
                v_flex()
                    .rounded(cx.theme().radius_lg)
                    .border_1()
                    .border_color(cx.theme().border)
                    .children(settings_rows(rows, cx)),
            )
            .child(self.models_section(cx))
            .child(caption(
                "Credentials are saved in this Mac's Keychain. Connecting does not send a chat message.",
                cx,
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn a_failed_pause_prevents_the_credential_change(cx: &mut gpui_kit::TestAppContext) {
        cx.executor().allow_parking();
        crate::test_support::init(cx);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let (window, view) = crate::test_support::open_window(cx, None, |window, cx| {
            ConnectionsView::new(
                Connections::new().expect("local clients"),
                runtime.handle().clone(),
                None,
                ModelChoices::default(),
                None,
                window,
                cx,
            )
        });
        let provider = Provider::OpenAi;
        let failure = || ChatError::Io(io::ErrorKind::StorageFull);
        let (changed, changes) = async_channel::bounded(1);

        gpui_kit::VisualTestContext::from_window(window, cx).update(|window, cx| {
            cx.subscribe(&view, move |_, event, _| {
                if let ConnectionsEvent::PauseRequested { reply, .. } = event {
                    reply.try_send(Err(failure())).expect("waiting for pause");
                }
            })
            .detach();
            view.update(cx, |view, cx| {
                view.mutate(
                    provider,
                    Activity::Disconnecting(provider),
                    async move {
                        changed.try_send(()).expect("record change");
                        Ok(())
                    },
                    |_, (), _, _| panic!("a rejected change cannot complete"),
                    window,
                    cx,
                );
            });
        });
        cx.condition(&view, |view, _| !view.busy()).await;

        assert!(changes.is_empty());
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.error,
                Some((Scope::Provider(provider), failure().to_string()))
            );
        });
    }

    fn chatgpt_status(id: &str) -> ConnectionStatus {
        ConnectionStatus::ChatGpt {
            account: SavedAccount {
                id: id.into(),
                label: "Test account".into(),
                active: true,
                connected: true,
            },
            plan_enabled: true,
        }
    }

    fn chatgpt_model(id: &str, account: &str) -> ModelSelection {
        ModelSelection {
            provider: Provider::ChatGpt,
            model: id.into(),
            display_name: Some("Account model".into()),
            account_id: Some(account.into()),
        }
    }

    fn catalog(account: Option<&str>, ids: &[&str]) -> Catalog {
        Catalog {
            account_id: account.map(str::to_owned),
            models: ids
                .iter()
                .map(|id| AvailableModel {
                    metadata: Default::default(),
                    id: (*id).into(),
                    name: (*id).into(),
                })
                .collect(),
        }
    }

    #[gpui::test]
    fn starring_a_model_does_not_select_its_row(cx: &mut gpui_kit::TestAppContext) {
        use crate::settings::Density;
        use gpui_kit::{Modifiers, VisualTestContext, px, size};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("test runtime");
        cx.update(gpui_kit::init);

        for (density, edge) in [(Density::Comfortable, px(26.)), (Density::Compact, px(22.))] {
            cx.update(|cx| {
                cx.set_global(UiMetrics {
                    density,
                    ..Default::default()
                })
            });
            let (window, view) = crate::test_support::open_window(
                cx,
                Some(size(px(440.), px(1100.))),
                |window, cx| {
                    let mut view = ConnectionsView::new(
                        Connections::new().expect("connections need no credentials"),
                        runtime.handle().clone(),
                        None,
                        ModelChoices::default(),
                        None,
                        window,
                        cx,
                    );
                    view.status_loaded = true;
                    view.state
                        .statuses
                        .insert(Provider::Anthropic, ConnectionStatus::ApiKeySaved);
                    view.state
                        .catalogs
                        .insert(Provider::Anthropic, catalog(None, &["Notes"]));

                    view
                },
            );

            let mut panel = VisualTestContext::from_window(window, cx);
            panel.update(|window, cx| window.draw(cx).clear(cx));

            let star = panel.debug_bounds("model-star-0").expect("model star");
            assert_eq!(star.size, size(edge, edge));

            panel.simulate_click(star.center(), Modifiers::default());

            view.read_with(&panel, |view, _| {
                assert_eq!(view.state.choices.favorites[0].model, "Notes");
                assert!(view.state.selection.is_none());
            });
        }
    }

    fn test_cache() -> (tempfile::TempDir, CatalogCache) {
        let directory = tempfile::tempdir().expect("catalog directory");
        let cache = CatalogCache::new(directory.path().join("model-catalogs.json"));

        (directory, cache)
    }

    #[test]
    fn saved_catalogs_load_at_the_next_launch_with_their_accounts() {
        let (_directory, cache) = test_cache();
        let mut catalogs = HashMap::new();
        catalogs.insert(
            Provider::ChatGpt,
            catalog(Some("account-a"), &["gpt-6.1-sol", "gpt-6-luna"]),
        );
        catalogs.insert(Provider::Anthropic, catalog(None, &["claude-opus-5-5"]));

        assert!(cache.load().is_empty(), "no file is an empty cache");

        cache.save(&catalogs).expect("save catalogs");
        let loaded = cache.load();

        assert_eq!(loaded, catalogs);
    }

    #[test]
    fn legacy_catalogs_load_and_live_limits_survive_save() {
        let (_directory, cache) = test_cache();
        let old = serde_json::json!([{
            "provider": Provider::Anthropic,
            "account_id": null,
            "models": [{"id": "claude-fable-5-2", "name": "Fable 5.2"}]
        }]);
        fs::write(cache.file.path(), serde_json::to_vec(&old).unwrap()).unwrap();

        let mut catalogs = cache.load();
        let metadata = &mut catalogs.get_mut(&Provider::Anthropic).unwrap().models[0].metadata;
        assert_eq!(*metadata, halfstep_providers::ModelMetadata::default());
        metadata.context_window = Some(1_000_000);
        metadata.max_output_tokens = Some(128_000);
        cache.save(&catalogs).unwrap();

        assert_eq!(cache.load(), catalogs);
    }

    #[test]
    fn an_unreadable_cache_is_empty_and_a_saved_catalog_of_another_account_is_dropped() {
        let (_directory, cache) = test_cache();
        fs::write(cache.file.path(), b"not json").unwrap();

        assert!(cache.load().is_empty());

        let mut catalogs = HashMap::new();
        catalogs.insert(
            Provider::ChatGpt,
            catalog(Some("account-a"), &["gpt-6.1-sol"]),
        );
        cache.save(&catalogs).unwrap();
        let mut state = ConnectionState {
            catalogs: cache.load(),
            ..ConnectionState::default()
        };

        let invalidated = state.apply_status(Provider::ChatGpt, chatgpt_status("account-b"));

        assert!(invalidated.catalog);
        assert!(state.catalogs.is_empty());
    }

    #[test]
    fn refreshing_the_same_account_preserves_its_catalog_choice_and_stars() {
        let mut state = ConnectionState {
            selection: Some(chatgpt_model("account-model", "account-a")),
            ..ConnectionState::default()
        };
        state
            .choices
            .toggle_favorite(&chatgpt_model("account-model", "account-a"));
        state.catalogs.insert(
            Provider::ChatGpt,
            catalog(Some("account-a"), &["account-model"]),
        );

        let invalidated = state.apply_status(Provider::ChatGpt, chatgpt_status("account-a"));

        assert_eq!(invalidated, Invalidated::default());
        assert_eq!(
            state
                .selection
                .as_ref()
                .map(|selection| selection.model.as_str()),
            Some("account-model")
        );
        assert_eq!(state.choices.favorites.len(), 1);
        assert!(state.catalogs.contains_key(&Provider::ChatGpt));
    }

    #[test]
    fn account_changes_invalidate_cached_model_access_and_hide_that_accounts_stars() {
        let mut state = ConnectionState::default();
        state
            .statuses
            .insert(Provider::ChatGpt, chatgpt_status("account-a"));
        state.selection = Some(chatgpt_model("account-a-model", "account-a"));
        state
            .choices
            .toggle_favorite(&chatgpt_model("account-a-model", "account-a"));
        state.catalogs.insert(
            Provider::ChatGpt,
            catalog(Some("account-a"), &["account-a-model"]),
        );

        let invalidated = state.apply_status(Provider::ChatGpt, chatgpt_status("account-b"));

        assert_eq!(
            invalidated,
            Invalidated {
                selection: true,
                choices: true,
                catalog: true,
            }
        );
        assert!(state.selection.is_none());
        assert_eq!(state.choices.favorites.len(), 1, "the star is kept");
        assert!(state.menu_choices().favorites.is_empty());
        assert!(state.model_rows("").0.is_empty());
        assert!(!state.catalogs.contains_key(&Provider::ChatGpt));

        let invalidated = state.apply_status(Provider::ChatGpt, chatgpt_status("account-a"));

        assert!(invalidated.choices);
        assert_eq!(state.menu_choices().favorites.len(), 1);
    }

    #[test]
    fn removing_a_key_drops_only_that_providers_models() {
        let mut state = ConnectionState::default();
        let anthropic = ModelSelection {
            provider: Provider::Anthropic,
            model: "claude-test".into(),
            ..ModelSelection::default()
        };
        let openai = ModelSelection {
            provider: Provider::OpenAi,
            model: "openai-test".into(),
            ..ModelSelection::default()
        };
        state.selection = Some(openai.clone());
        state.choices.toggle_favorite(&anthropic);
        state.choices.toggle_favorite(&openai);
        state
            .catalogs
            .insert(Provider::Anthropic, catalog(None, &["claude-test"]));

        let invalidated = state.apply_status(Provider::Anthropic, ConnectionStatus::Disconnected);

        assert_eq!(
            invalidated,
            Invalidated {
                selection: false,
                choices: true,
                catalog: true,
            }
        );
        assert_eq!(state.selection, Some(openai.clone()));
        assert_eq!(state.choices.favorites, [anthropic.clone(), openai.clone()]);
        assert_eq!(
            state.menu_choices().favorites,
            std::slice::from_ref(&openai)
        );
        assert!(state.catalogs.is_empty());

        let invalidated = state.apply_status(Provider::Anthropic, ConnectionStatus::ApiKeySaved);

        assert!(invalidated.choices, "reconnecting brings the star back");
        assert_eq!(state.menu_choices().favorites, [anthropic, openai]);
    }

    #[test]
    fn the_default_model_is_a_usable_star_then_a_chat_first_catalog() {
        let mut state = ConnectionState::default();
        state
            .statuses
            .insert(Provider::OpenAi, ConnectionStatus::ApiKeySaved);
        state.catalogs.insert(
            Provider::OpenAi,
            catalog(None, &["text-embedding", "gpt-x"]),
        );

        assert_eq!(
            state.default_model(),
            None,
            "an OpenAI catalog waits for a choice"
        );

        state
            .statuses
            .insert(Provider::Anthropic, ConnectionStatus::ApiKeySaved);
        state.catalogs.insert(
            Provider::Anthropic,
            catalog(None, &["claude-new", "claude-old"]),
        );

        assert_eq!(
            state.default_model().map(|selection| selection.model),
            Some("claude-new".to_owned())
        );

        let starred = ModelSelection {
            provider: Provider::OpenAi,
            model: "gpt-x".into(),
            ..ModelSelection::default()
        };
        state.choices.toggle_favorite(&starred);

        assert_eq!(state.default_model(), Some(starred));

        state.choices.set_enabled(Provider::OpenAi, false);

        assert_eq!(
            state.default_model().map(|selection| selection.model),
            Some("claude-new".to_owned())
        );
    }

    #[test]
    fn the_merged_list_puts_stars_first_and_skips_switched_off_providers() {
        let mut state = ConnectionState::default();
        state
            .statuses
            .insert(Provider::Anthropic, ConnectionStatus::ApiKeySaved);
        state
            .statuses
            .insert(Provider::OpenRouter, ConnectionStatus::ApiKeySaved);
        state.catalogs.insert(
            Provider::Anthropic,
            catalog(None, &["claude-a", "claude-b"]),
        );
        state
            .catalogs
            .insert(Provider::OpenRouter, catalog(None, &["router-a"]));
        state.choices.toggle_favorite(&ModelSelection {
            provider: Provider::Anthropic,
            model: "claude-b".into(),
            display_name: Some("claude-b".into()),
            account_id: None,
        });
        state.choices.set_enabled(Provider::OpenRouter, false);

        let (rows, matched) = state.model_rows("");

        let ids: Vec<_> = rows.iter().map(|row| row.model.as_str()).collect();
        assert_eq!(ids, ["claude-b", "claude-a"]);
        assert_eq!(matched, 1);

        let (rows, _) = state.model_rows("CLAUDE-A");

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].model, "claude-a");
    }

    #[test]
    fn loading_a_catalog_refreshes_the_current_models_name_and_account() {
        let mut state = ConnectionState::default();
        state
            .statuses
            .insert(Provider::ChatGpt, chatgpt_status("account-a"));
        let mut selection = chatgpt_model("gpt-6.1-sol", "account-a");
        selection.display_name = None;
        state.selection = Some(selection);

        let renamed = state.load_catalog(
            Provider::ChatGpt,
            vec![AvailableModel {
                metadata: Default::default(),
                id: "gpt-6.1-sol".into(),
                name: "GPT 6.1 Sol".into(),
            }],
        );

        assert!(renamed);
        assert_eq!(
            state
                .selection
                .as_ref()
                .and_then(|selection| selection.display_name.as_deref()),
            Some("GPT 6.1 Sol")
        );
        let (rows, _) = state.model_rows("");
        assert_eq!(rows[0].account_id.as_deref(), Some("account-a"));
    }

    #[test]
    fn long_catalogs_are_capped_but_counted() {
        let mut state = ConnectionState::default();
        state
            .statuses
            .insert(Provider::OpenRouter, ConnectionStatus::ApiKeySaved);
        let ids: Vec<String> = (0..LISTED_MODELS + 5)
            .map(|index| format!("model-{index}"))
            .collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        state
            .catalogs
            .insert(Provider::OpenRouter, catalog(None, &ids));

        let (rows, matched) = state.model_rows("");

        assert_eq!(rows.len(), LISTED_MODELS);
        assert_eq!(matched, LISTED_MODELS + 5);
    }
}
