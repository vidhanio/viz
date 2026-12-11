//! Direct model picker actions, keyboard navigation, and harness/option RPCs on
//! [`Desktop`].

use rune::Tx;
use viz_client::protocol::{
    ConfigureThread, Harness, HarnessOptions, ListHarnesses, OptionChange, OptionValue,
};

use crate::{
    app::Desktop,
    state::{
        ExtraNav, Model, ModelMenuState, ModelRef, OptionRole, OptionTarget, Picker, PickerColumn,
        PickerNav, RailTab, picker_nav, picker_scope, speed,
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

/// Replaces the harness catalog with the server's list, answering `ticket`.
pub fn refresh_harnesses(model: &mut Model, ticket: crate::state::Ticket, harnesses: Vec<Harness>) {
    model.connection.live.harnesses_listed = ticket;
    model.cache.harnesses = harnesses;
}

/// Replaces one harness with the server's entry from a model probe issued as
/// `ticket`, unless a list requested after the probe already replaced it.
fn replace_harness(model: &mut Model, ticket: crate::state::Ticket, harness: Harness) {
    if ticket < model.connection.live.harnesses_listed {
        return;
    }
    if let Some(entry) = model
        .cache
        .harnesses
        .iter_mut()
        .find(|entry| entry.id == harness.id)
    {
        *entry = harness;
    }
}

impl Desktop {
    /// Relists harnesses from the server so the model picker catalog stays
    /// current.
    pub(crate) fn load_harnesses(&mut self) {
        let ticket = self.model.tickets.next();
        self.model.connection.live.harness_request = Some(ticket);
        let sent = self.spawn_rpc(
            move |live| async move { live.client.request(&ListHarnesses {}).await },
            move |desktop, tx, res| {
                if desktop.model.connection.live.harness_request != Some(ticket) {
                    return;
                }
                desktop.model.connection.live.harness_request = None;
                match res {
                    Ok(reply) => refresh_harnesses(&mut desktop.model, ticket, reply.harnesses),
                    Err(viz_client::Error::Closed(_)) => {}
                    Err(err) => desktop.show_toast(
                        tx,
                        "Couldn’t load harnesses",
                        Some(viz_client::report(&err)),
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
        self.save_prefs();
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

    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive picker-key dispatch keeps columns and submenus in sync"
    )]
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
                let at = order
                    .iter()
                    .position(|column| *column == menu.column)
                    .unwrap_or(0);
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
        if !self.choose_model(row, None, tx) {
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

    #[expect(
        clippy::too_many_lines,
        reason = "one model choice applies effort and closes the picker as a single transition"
    )]
    fn choose_model(&mut self, row: &ModelRef, effort: Option<OptionChange>, tx: &mut Tx) -> bool {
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
            .find(|option| option.role() == OptionRole::Model)
            .map(|option| option.id.clone());
        let Some(id) = option_id else {
            return false;
        };
        let chosen = OptionValue::Select(row.value.clone());
        if let OptionTarget::Thread(thread) = scope.target {
            if scope.harness != row.harness {
                return false;
            }
            let switching_model = scope
                .options
                .iter()
                .any(|option| option.id == id && option.value() != chosen);
            let changes: Vec<_> = switching_model
                .then_some(OptionChange {
                    option: id,
                    value: chosen,
                })
                .into_iter()
                .chain(effort)
                .collect();
            if !changes.is_empty() {
                let ticket = self.model.tickets.next();
                if switching_model {
                    self.model.composer.model_menu.loading_levels =
                        Some((ticket, row.value.clone()));
                }
                self.spawn_configure_thread(
                    ticket,
                    ConfigureThread {
                        thread,
                        harness: None,
                        changes,
                    },
                    tx,
                );
            }
            return true;
        }
        let effort = match effort {
            Some(OptionChange { option, value }) if scope.selected().as_ref() == Some(row) => {
                self.apply_model_option(option, value, tx);
                return true;
            }
            effort => effort,
        };
        let harnesses = self.model.harnesses().to_vec();
        let Some(draft) = self.model.ensure_editable_launch() else {
            return false;
        };
        draft.launch.set_harness(row.harness.clone(), &harnesses);
        let Some(harness) = harnesses.iter().find(|harness| harness.id == row.harness) else {
            return true;
        };
        draft.launch.set(&harness.options, &id, chosen);
        if let Some(OptionChange { option, value }) = effort {
            draft.launch.set(&harness.options, &option, value);
        }
        if draft.launch.unseen_levels(harness).is_some() {
            let ticket = self.model.tickets.next();
            self.model.composer.model_menu.loading_levels = Some((ticket, row.value.clone()));
            self.spawn_harness_options(ticket, row.harness.clone(), row.value.clone());
        } else {
            self.model.composer.model_menu.loading_levels = None;
        }
        true
    }

    fn choose_model_level(&mut self, row: &ModelRef, option: String, value: String, tx: &mut Tx) {
        let effort = OptionChange {
            option,
            value: OptionValue::Select(value),
        };
        if self.choose_model(row, Some(effort), tx) {
            self.model_picker_close(Some(tx));
        }
    }

    fn apply_model_option(&mut self, option: String, value: OptionValue, tx: &mut Tx) {
        if let Some(thread) = self.model.selection.selected() {
            let ticket = self.model.tickets.next();
            let changes = vec![OptionChange { option, value }];
            self.spawn_configure_thread(
                ticket,
                ConfigureThread {
                    thread,
                    harness: None,
                    changes,
                },
                tx,
            );
        } else {
            let catalog = self
                .model
                .resolve_launch_harness(self.model.selection.new_thread())
                .map(|harness| harness.options.clone())
                .unwrap_or_default();
            if let Some(draft) = self.model.ensure_editable_launch() {
                draft.launch.set(&catalog, &option, value);
            }
        }
    }

    fn spawn_configure_thread(
        &mut self,
        ticket: crate::state::Ticket,
        request: ConfigureThread,
        tx: &mut Tx,
    ) {
        let sent = self.spawn_rpc(
            move |live| async move { live.client.request(&request).await },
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
                    && !matches!(err, viz_client::Error::Closed(_))
                {
                    desktop.show_toast(
                        tx,
                        "Request failed",
                        Some(viz_client::report(&err)),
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
        ticket: crate::state::Ticket,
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
                    .map(|reply| reply.harness)
                    .map_err(|err| viz_client::report(&err));
                (env, res)
            },
            move |desktop, tx, (env, res)| {
                if desktop.model.connection.environment.as_deref() != Some(env.as_str()) {
                    return;
                }
                let res = res.map(|probed| replace_harness(&mut desktop.model, ticket, probed));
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
                if let Err(error) = res {
                    desktop.show_toast(
                        tx,
                        "Couldn’t load model options",
                        Some(error),
                        crate::ui::Tone::Danger,
                    );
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
                        .is_some_and(|first| first.eq_ignore_ascii_case(&ch))
                }) {
                    menu.option_cursor = at;
                }
            }
            PickerKey::Enter | PickerKey::Space | PickerKey::Right { .. } => {
                self.model_options_activate(nav, key, tx);
            }
            PickerKey::Up
            | PickerKey::Down
            | PickerKey::Tab { .. }
            | PickerKey::Escape
            | PickerKey::Digit(_) => {}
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
            PickerKey::Right { .. }
            | PickerKey::Tab { .. }
            | PickerKey::Digit(_)
            | PickerKey::Char(_) => {}
        }
    }
}
