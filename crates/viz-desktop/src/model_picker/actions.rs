//! Direct model picker actions, keyboard navigation, and harness/option RPCs on
//! [`Desktop`].

use rune::Tx;
use viz_client::protocol::{
    ConfigOption, ConfigureThread, Harness, HarnessOptions, ListHarnesses, OptionValue,
};

use crate::{
    app::Desktop,
    model::{
        ExtraNav, Model, ModelMenuState, ModelPicker, ModelRef, OptionRole, OptionTarget, Picker,
        PickerColumn, PickerNav, RailTab, option_role, picker_nav, picker_scope, speed,
        thinking_ids, unseen_model_levels,
    },
};

/// Element key of the model list's scroll view.
pub const MODEL_LIST: &str = "model-list";
/// Element key of the picker's search field.
pub const MODEL_FIELD: &str = "model-query";

/// A key the picker's search field forwards, translated at the view edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerKey {
    /// Previous row.
    Up,
    /// Next row.
    Down,
    /// Left; `edge` when the field is empty or its caret is at the start.
    Left {
        /// Whether the caret cannot move further left.
        edge: bool,
    },
    /// Right; `edge` when the caret is at the end of the text.
    Right {
        /// Whether the caret cannot move further right.
        edge: bool,
    },
    /// Confirm.
    Enter,
    /// Toggle or confirm outside the search column.
    Space,
    /// Next column; previous with Shift.
    Tab {
        /// Shift held.
        back: bool,
    },
    /// Close the submenu, else the picker.
    Escape,
    /// Jump to the n-th row (1-based).
    Digit(u8),
    /// Type-ahead in the options column.
    Char(char),
}

/// Refreshes harness metadata while keeping profiles learned by model-specific
/// requests.
pub fn refresh_harnesses(model: &mut Model, mut harnesses: Vec<Harness>) {
    for runner in &mut harnesses {
        if let Some(previous) = model.harnesses().iter().find(|old| old.id == runner.id) {
            retain_model_effort(&mut runner.options, &previous.options);
        }
    }
    model.cache_mut().harnesses = harnesses;
}

/// Fills absent model effort profiles without changing the catalog's selected
/// defaults or the draft's explicit option overrides.
fn retain_model_effort(target: &mut [ConfigOption], source: &[ConfigOption]) {
    for option in target {
        let Some(previous) = source.iter().find(|previous| previous.id == option.id) else {
            continue;
        };
        for choice in option
            .choices
            .iter_mut()
            .filter(|choice| choice.thinking.is_none())
        {
            if let Some(prior) = previous
                .choices
                .iter()
                .find(|prior| prior.value == choice.value)
            {
                choice.thinking.clone_from(&prior.thinking);
            }
        }
    }
}

impl Desktop {
    /// Relists harnesses from the server so the model picker catalog stays
    /// current.
    pub(crate) fn load_harnesses(&mut self) {
        let ticket = self.model.ticket();
        self.model.connection.live.harness_request = Some(ticket);
        let sent = self.spawn_rpc(
            move |live| async move { live.client.request(&ListHarnesses {}).await },
            move |desktop, tx, res| {
                if desktop.model.connection.live.harness_request != Some(ticket) {
                    return;
                }
                desktop.model.connection.live.harness_request = None;
                match res {
                    Ok(reply) => refresh_harnesses(&mut desktop.model, reply.harnesses),
                    Err(viz_client::Error::Closed) => {}
                    Err(err) => desktop.show_toast(
                        tx,
                        "Couldn’t load harnesses",
                        Some(err.to_string()),
                        crate::ui::Tone::Danger,
                    ),
                }
            },
        );
        if !sent {
            self.model.connection.live.harness_request = None;
        }
    }

    pub fn model_picker_toggle(&mut self, tx: Option<&mut Tx>) {
        if self.model.composer.open_picker == Some(Picker::Model) {
            self.model_picker_close(tx);
        } else {
            self.model_picker_open(tx);
        }
    }

    fn model_picker_open(&mut self, mut tx: Option<&mut Tx>) {
        let Some(scope) = picker_scope(&self.model) else {
            return;
        };
        let selected = scope.selected();
        self.model.composer.open_picker = Some(Picker::Model);
        self.model.composer.model_menu = ModelMenuState::default();
        self.widgets.model_query.clear();
        if let Some(tx) = tx.as_deref_mut() {
            tx.focus_when_shown(MODEL_FIELD, false);
            if let Some(selected) = selected {
                tx.scroll_center_in_instant(MODEL_LIST, selected.row_key());
            }
        }
        self.load_harnesses();
        self.finish_mutation(tx, true);
    }

    pub fn model_picker_close(&mut self, mut tx: Option<&mut Tx>) {
        self.model.composer.open_picker = None;
        self.model.composer.model_menu = ModelMenuState::default();
        self.widgets.model_query.clear();
        if let Some(tx) = tx.as_deref_mut() {
            tx.focus("draft", false);
        }
        self.finish_mutation(tx, true);
    }

    pub fn model_picker_query(&mut self, query: String, tx: &mut Tx) {
        let menu = &mut self.model.composer.model_menu;
        menu.query = query;
        menu.highlight = None;
        menu.column = PickerColumn::Models;
        menu.submenu = None;
        tx.scroll_to_instant(MODEL_LIST, 0.0, 0.0);
        self.finish_mutation(Some(tx), true);
    }

    pub fn model_picker_tab(&mut self, tab: RailTab, tx: &mut Tx) {
        self.switch_model_tab(tab, tx);
        self.finish_mutation(Some(tx), true);
    }

    pub fn model_picker_highlight(&mut self, row: ModelRef) {
        self.model.composer.model_menu.highlight = Some(row);
        self.finish_mutation(None, true);
    }

    pub fn model_picker_choose(&mut self, row: &ModelRef, tx: &mut Tx) {
        self.choose_model_and_advance(row, tx);
        self.sync_open_draft();
        self.finish_mutation(Some(tx), false);
    }

    pub fn model_picker_toggle_favorite(&mut self, row: &ModelRef, tx: &mut Tx) {
        let key = row.favorite_key();
        let favorites = &mut self.model.composer.favorite_models;
        if let Some(index) = favorites.iter().position(|f| *f == key) {
            favorites.remove(index);
        } else {
            favorites.push(key);
        }
        self.save_prefs(self.model.to_prefs());
        self.finish_mutation(Some(tx), true);
    }

    pub fn model_picker_toggle_fold(&mut self, key: String, tx: &mut Tx) {
        let expanded = &mut self.model.composer.model_menu.expanded;
        if !expanded.remove(&key) {
            expanded.insert(key);
        }
        self.finish_mutation(Some(tx), true);
    }

    pub fn model_picker_choose_level(
        &mut self,
        row: &ModelRef,
        option: String,
        value: String,
        tx: &mut Tx,
    ) {
        self.choose_model_level(row, option, value, tx);
        self.sync_open_draft();
        self.finish_mutation(Some(tx), false);
    }

    pub fn model_picker_set_option(&mut self, option: String, value: OptionValue, tx: &mut Tx) {
        self.apply_model_option(option, value, tx);
        if self.model.composer.open_picker == Some(Picker::Model) {
            tx.focus(MODEL_FIELD, false);
        }
        self.sync_open_draft();
        self.finish_mutation(Some(tx), false);
    }

    pub fn model_picker_open_submenu(&mut self, option: String, tx: &mut Tx) {
        self.open_model_submenu(option);
        self.finish_mutation(Some(tx), true);
    }

    pub fn model_picker_close_submenu(&mut self, tx: &mut Tx) {
        self.model.composer.model_menu.submenu = None;
        self.finish_mutation(Some(tx), true);
    }

    pub fn model_picker_set_fast(&mut self, fast: bool, tx: &mut Tx) {
        let change = picker_scope(&self.model).and_then(|scope| {
            let speed = speed(&scope)?;
            Some((
                speed.option.id.clone(),
                if fast { speed.fast } else { speed.standard },
            ))
        });
        if let Some((option, value)) = change {
            self.apply_model_option(option, value, tx);
        }
        if self.model.composer.open_picker == Some(Picker::Model) {
            tx.focus(MODEL_FIELD, false);
        }
        self.sync_open_draft();
        self.finish_mutation(Some(tx), false);
    }

    pub fn model_picker_key(&mut self, key: PickerKey, tx: &mut Tx) {
        let Some(nav) = picker_nav(&self.model) else {
            return;
        };
        if self.model.composer.model_menu.submenu.is_some() {
            self.model_submenu_key(&nav, key, tx);
            self.sync_open_draft();
            self.finish_mutation(Some(tx), false);
            return;
        }
        let menu = &mut self.model.composer.model_menu;
        let rows = nav.rows.len();
        let index = menu
            .highlight
            .as_ref()
            .or(nav.preview.as_ref())
            .and_then(|wanted| nav.rows.iter().position(|(row, _)| row == wanted));
        let options = nav.option_rows();
        match (menu.column, key) {
            (_, PickerKey::Escape) => {
                self.model_picker_close(Some(tx));
                return;
            }
            (_, PickerKey::Tab { back }) => {
                let order: &[PickerColumn] = if nav.searching {
                    &[PickerColumn::Models, PickerColumn::Options]
                } else {
                    &[
                        PickerColumn::Rail,
                        PickerColumn::Models,
                        PickerColumn::Options,
                    ]
                };
                let at = order.iter().position(|c| *c == menu.column).unwrap_or(0);
                let next = if back { at + order.len() - 1 } else { at + 1 } % order.len();
                menu.column = order[next];
                menu.option_cursor = nav
                    .checked_level
                    .unwrap_or_default()
                    .min(options.saturating_sub(1));
            }
            (_, PickerKey::Digit(n)) => {
                if let Some((row, false)) = nav.rows.get(usize::from(n.saturating_sub(1))) {
                    let row = row.clone();
                    self.choose_model_and_advance(&row, tx);
                }
            }
            (PickerColumn::Rail, PickerKey::Up | PickerKey::Down) => {
                let at = nav.tabs.iter().position(|tab| *tab == nav.tab).unwrap_or(0);
                let len = nav.tabs.len();
                let next = if key == PickerKey::Up {
                    at + len - 1
                } else {
                    at + 1
                } % len;
                self.switch_model_tab(nav.tabs[next].clone(), tx);
            }
            (PickerColumn::Rail, PickerKey::Right { .. } | PickerKey::Enter) => {
                menu.column = PickerColumn::Models;
            }
            (PickerColumn::Models, PickerKey::Up | PickerKey::Down) if rows > 0 => {
                let at = index.unwrap_or(0);
                let next = if key == PickerKey::Up {
                    at + rows - 1
                } else {
                    at + 1
                } % rows;
                let row = nav.rows[next].0.clone();
                tx.scroll_into_view_in(MODEL_LIST, row.row_key());
                menu.highlight = Some(row);
            }
            (PickerColumn::Models, PickerKey::Enter | PickerKey::Right { edge: true }) => {
                if let Some((row, false)) = index.and_then(|i| nav.rows.get(i)) {
                    let row = row.clone();
                    self.choose_model_and_advance(&row, tx);
                }
            }
            (PickerColumn::Models, PickerKey::Left { edge: true }) if !nav.searching => {
                menu.column = PickerColumn::Rail;
            }
            (PickerColumn::Options, _) => self.model_options_key(&nav, key, tx),
            _ => {}
        }
        self.sync_open_draft();
        self.finish_mutation(Some(tx), false);
    }

    fn switch_model_tab(&mut self, tab: RailTab, tx: &mut Tx) {
        if let RailTab::Harness(id) = &tab
            && picker_scope(&self.model).is_some_and(|scope| scope.locked && scope.harness != id)
        {
            return;
        }
        let menu = &mut self.model.composer.model_menu;
        if menu.tab.as_ref() != Some(&tab) {
            menu.tab = Some(tab);
            menu.highlight = None;
            menu.submenu = None;
            tx.scroll_to_instant(MODEL_LIST, 0.0, 0.0);
        }
    }

    fn open_model_submenu(&mut self, option: String) {
        let nav = picker_nav(&self.model);
        let menu = &mut self.model.composer.model_menu;
        let found = nav.as_ref().and_then(|nav| {
            nav.extras
                .iter()
                .enumerate()
                .find_map(|(index, extra)| match extra {
                    ExtraNav::Select {
                        option: id,
                        current,
                        ..
                    } if *id == option => Some((nav.levels.len() + index, *current)),
                    ExtraNav::Select { .. } | ExtraNav::Toggle { .. } => None,
                })
        });
        if let Some((row, current)) = found {
            menu.column = PickerColumn::Options;
            menu.option_cursor = row;
            menu.submenu = Some(option);
            menu.submenu_cursor = current;
        }
    }

    fn choose_model_and_advance(&mut self, row: &ModelRef, tx: &mut Tx) {
        if !self.choose_model(row, tx) {
            return;
        }
        self.model.composer.model_menu.highlight = Some(row.clone());
        let nav = picker_nav(&self.model);
        let menu = &mut self.model.composer.model_menu;
        match nav {
            Some(nav) if nav.option_rows() > 0 || menu.loading_levels.is_some() => {
                menu.column = PickerColumn::Options;
                menu.option_cursor = nav.checked_level.unwrap_or_default();
            }
            _ => self.model_picker_close(Some(tx)),
        }
    }

    fn choose_model(&mut self, row: &ModelRef, tx: &mut Tx) -> bool {
        let Some(scope) = picker_scope(&self.model) else {
            return false;
        };
        let option_id = self
            .model
            .harnesses()
            .iter()
            .find(|harness| harness.id == row.harness)
            .map(|harness| harness.options.as_slice())
            .into_iter()
            .chain((scope.harness == row.harness).then_some(scope.options))
            .flatten()
            .find(|option| option_role(option) == OptionRole::Model)
            .map(|option| option.id.clone());
        let Some(id) = option_id else {
            return false;
        };
        let chosen = OptionValue::Select(row.value.clone());
        if let OptionTarget::Thread(thread) = scope.target {
            if scope.harness != row.harness {
                return false;
            }
            let changed = scope
                .options
                .iter()
                .any(|option| option.id == id && option.value != chosen);
            if changed {
                let ticket = self.model.ticket();
                self.model.composer.model_menu.loading_levels = Some((ticket, row.value.clone()));
                self.spawn_configure_thread(ticket, thread, id, chosen, tx);
            }
            return true;
        }
        let harnesses = self.model.harnesses().to_vec();
        let project_default = self
            .model
            .selection
            .new_thread()
            .and_then(|draft| draft.project.as_deref())
            .and_then(|path| self.model.cache().project(path))
            .and_then(|project| project.settings.default_harness.clone());
        let Some(draft) = self.model.ensure_editable_launch() else {
            return false;
        };
        if crate::model::state::resolve_harness(
            draft.harness.as_deref(),
            project_default.as_deref(),
            &harnesses,
        )
        .is_none_or(|h| h.id != row.harness)
        {
            draft.harness = Some(row.harness.clone());
            draft.options.clear();
        }
        draft.options.insert(id.clone(), chosen);
        let Some(harness) = crate::model::state::resolve_harness(
            draft.harness.as_deref(),
            project_default.as_deref(),
            &harnesses,
        ) else {
            return true;
        };
        let (stale, fetch) = match ModelPicker::new(OptionTarget::Draft(draft), &harness.options) {
            Some(ModelPicker {
                levels: Some(levels),
                ..
            }) => {
                let kept = matches!(
                    draft.options.get(levels.id()),
                    Some(OptionValue::Select(level)) if levels.has(level)
                );
                ((!kept).then(|| vec![levels.id().to_owned()]), false)
            }
            _ if unseen_model_levels(harness, &id, &row.value) => {
                (Some(thinking_ids(harness)), true)
            }
            _ => (Some(thinking_ids(harness)), false),
        };
        for level in stale.into_iter().flatten() {
            draft.options.remove(&level);
        }
        if fetch {
            let ticket = self.model.ticket();
            self.model.composer.model_menu.loading_levels = Some((ticket, row.value.clone()));
            self.spawn_harness_options(ticket, row.harness.clone(), row.value.clone());
        } else {
            self.model.composer.model_menu.loading_levels = None;
        }
        true
    }

    fn choose_model_level(&mut self, row: &ModelRef, option: String, value: String, tx: &mut Tx) {
        let selected = picker_scope(&self.model).and_then(|scope| scope.selected());
        if selected.as_ref() != Some(row) && !self.choose_model(row, tx) {
            return;
        }
        self.apply_model_option(option, OptionValue::Select(value), tx);
        self.model_picker_close(Some(tx));
    }

    fn apply_model_option(&mut self, option: String, value: OptionValue, tx: &mut Tx) {
        if let Some(thread) = self.model.selection.selected() {
            let ticket = self.model.ticket();
            self.spawn_configure_thread(ticket, thread, option, value, tx);
        } else if let Some(draft) = self.model.ensure_editable_launch() {
            draft.options.insert(option, value);
        }
    }

    fn spawn_configure_thread(
        &mut self,
        ticket: crate::model::Ticket,
        thread: viz_client::protocol::ThreadId,
        option: String,
        value: OptionValue,
        tx: &mut Tx,
    ) {
        let lock = self.configure_lock();
        let sent = self.spawn_rpc(
            move |live| async move {
                let _guard = lock.lock().await;
                live.client
                    .request(&ConfigureThread {
                        thread,
                        option,
                        value,
                    })
                    .await
            },
            move |desktop, tx, res| {
                let menu = &mut desktop.model.composer.model_menu;
                if menu
                    .loading_levels
                    .as_ref()
                    .is_some_and(|(current, _)| *current == ticket)
                {
                    menu.loading_levels = None;
                }
                if let Err(err) = res
                    && !matches!(err, viz_client::Error::Closed)
                {
                    desktop.show_toast(
                        tx,
                        "Request failed",
                        Some(err.to_string()),
                        crate::ui::Tone::Warning,
                    );
                }
            },
        );
        if !sent {
            let menu = &mut self.model.composer.model_menu;
            if menu
                .loading_levels
                .as_ref()
                .is_some_and(|(current, _)| *current == ticket)
            {
                menu.loading_levels = None;
            }
            self.show_toast(tx, "Offline", None, crate::ui::Tone::Warning);
        }
    }

    fn spawn_harness_options(
        &mut self,
        ticket: crate::model::Ticket,
        harness: String,
        requested_model: String,
    ) {
        let harness_req = harness.clone();
        let model_req = requested_model.clone();
        let sent = self.spawn_rpc(
            move |live| async move {
                let env = live.environment.clone();
                let res = live
                    .client
                    .request(&HarnessOptions {
                        harness: harness_req,
                        model: model_req,
                    })
                    .await
                    .map(|reply| reply.options)
                    .map_err(|err| err.to_string());
                (env, res)
            },
            move |desktop, tx, (env, res)| {
                if desktop.model.connection.environment.as_deref() != Some(env.as_str()) {
                    return;
                }
                let current = desktop
                    .model
                    .composer
                    .model_menu
                    .loading_levels
                    .as_ref()
                    .is_some_and(|(current, _)| *current == ticket)
                    && picker_scope(&desktop.model).is_some_and(|scope| scope.harness == harness)
                    && desktop
                        .model
                        .composer
                        .model_menu
                        .loading_levels
                        .as_ref()
                        .map(|(_, value)| value.as_str())
                        == Some(requested_model.as_str());
                if !current {
                    return;
                }
                desktop.model.composer.model_menu.loading_levels = None;
                match res {
                    Ok(options) => {
                        if let Some(runner) = desktop
                            .model
                            .cache_mut()
                            .harnesses
                            .iter_mut()
                            .find(|runner| runner.id == harness)
                        {
                            retain_model_effort(&mut runner.options, &options);
                        }
                    }
                    Err(error) => desktop.show_toast(
                        tx,
                        "Couldn’t load model options",
                        Some(error),
                        crate::ui::Tone::Danger,
                    ),
                }
            },
        );
        if !sent {
            self.model.composer.model_menu.loading_levels = None;
        }
    }

    fn model_options_key(&mut self, nav: &PickerNav, key: PickerKey, tx: &mut Tx) {
        let menu = &mut self.model.composer.model_menu;
        let options = nav.option_rows();
        match key {
            PickerKey::Up | PickerKey::Down if options > 0 => {
                let at = menu.option_cursor.min(options - 1);
                menu.option_cursor = if key == PickerKey::Up {
                    at + options - 1
                } else {
                    at + 1
                } % options;
            }
            PickerKey::Left { .. } => menu.column = PickerColumn::Models,
            PickerKey::Char(ch) => {
                if let Some(at) = nav.levels.iter().position(|(_, _, label)| {
                    label
                        .chars()
                        .next()
                        .is_some_and(|c| c.eq_ignore_ascii_case(&ch))
                }) {
                    menu.option_cursor = at;
                }
            }
            PickerKey::Enter | PickerKey::Space | PickerKey::Right { .. } => {
                self.model_options_activate(nav, key, tx);
            }
            _ => {}
        }
    }

    fn model_options_activate(&mut self, nav: &PickerNav, key: PickerKey, tx: &mut Tx) {
        if !nav.editable {
            return;
        }
        let cursor = self.model.composer.model_menu.option_cursor;
        if let Some((option, value, _)) = nav.levels.get(cursor) {
            if matches!(key, PickerKey::Enter | PickerKey::Space)
                && let Some(row) = nav.preview.clone()
            {
                self.choose_model_level(&row, option.clone(), value.clone(), tx);
            }
            return;
        }
        match nav.extras.get(cursor - nav.levels.len()) {
            Some(ExtraNav::Toggle { option, on }) if !matches!(key, PickerKey::Right { .. }) => {
                self.apply_model_option(option.clone(), OptionValue::Boolean(!on), tx);
            }
            Some(ExtraNav::Select { option, .. }) if key != PickerKey::Space => {
                self.open_model_submenu(option.clone());
            }
            _ => {}
        }
    }

    fn model_submenu_key(&mut self, nav: &PickerNav, key: PickerKey, tx: &mut Tx) {
        let menu = &mut self.model.composer.model_menu;
        let Some(ExtraNav::Select {
            option, choices, ..
        }) = nav.extras.iter().find(|extra| {
            matches!(extra, ExtraNav::Select { option, .. } if menu.submenu.as_ref() == Some(option))
        })
        else {
            menu.submenu = None;
            return;
        };
        let len = choices.len().max(1);
        match key {
            PickerKey::Left { .. } | PickerKey::Escape => menu.submenu = None,
            PickerKey::Up => menu.submenu_cursor = (menu.submenu_cursor + len - 1) % len,
            PickerKey::Down => menu.submenu_cursor = (menu.submenu_cursor + 1) % len,
            PickerKey::Enter | PickerKey::Space => {
                if let Some(value) = choices.get(menu.submenu_cursor) {
                    let (option, value) = (option.clone(), OptionValue::Select(value.clone()));
                    menu.submenu = None;
                    self.apply_model_option(option, value, tx);
                }
            }
            _ => {}
        }
    }
}
