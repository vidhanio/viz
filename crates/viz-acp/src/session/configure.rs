//! Applies settings to a bound session and reconciles the reported values.

use viz_protocol::{ConfigOption, OptionChange, OptionValue};

use super::{Session, SessionCommand};
use crate::{
    Error,
    error::Result,
    options::{
        Desired, LEGACY_MODE, Selection, defaults, model_option, reconcile, thinking_option,
    },
    schema::{ConfigOptionUpdate, CurrentModeUpdate, SessionInfoUpdate, SessionUpdate},
};

impl Session {
    /// Applies the thread's saved settings after [`Session::open`]: `desired`
    /// values, the configured defaults for a new session (with
    /// `default_model` in place of the configured model), and an exact
    /// `selection`, which fails unless the runner keeps it. Returns the
    /// settings to persist.
    ///
    /// # Errors
    /// Returns selection errors or errors while applying options.
    pub async fn restore(
        &self,
        desired: &Desired,
        selection: Option<&Selection>,
        default_model: Option<&str>,
    ) -> Result<Desired> {
        let mut base = if self.restored() {
            Desired::new()
        } else {
            defaults(&self.config, default_model, &self.options().await)
        };
        base.extend(
            desired
                .iter()
                .map(|(id, value)| (id.clone(), value.clone())),
        );
        let model = selection.and_then(|selection| selection.model.as_deref());
        let thinking = selection.and_then(|selection| selection.thinking.as_deref());
        let mut preferred = base.clone();
        let mut model_id = model_option(&self.options().await).map(|option| option.id.clone());
        if let Some(model) = model {
            let id = self.set_exact(model_option, "Model", model).await?;
            preferred.insert(id.clone(), OptionValue::Select(model.to_owned()));
            model_id = Some(id);
        } else if let Some(id) = &model_id
            && let Some(value) = base.get(id)
        {
            self.set_option(id, value).await?;
        }
        if !self.restored() {
            let mut with_defaults = defaults(&self.config, default_model, &self.options().await);
            with_defaults.extend(preferred);
            preferred = with_defaults;
        }
        let thinking_id = if thinking.is_some() {
            thinking_option(&self.options().await).map(|option| option.id.clone())
        } else {
            None
        };
        for (id, value) in &preferred {
            if Some(id) != model_id.as_ref() && Some(id) != thinking_id.as_ref() {
                self.set_option(id, value).await?;
            }
        }
        if let Some(thinking) = thinking {
            let id = self
                .set_exact(thinking_option, "Thinking level", thinking)
                .await?;
            preferred.insert(id, OptionValue::Select(thinking.to_owned()));
        }
        if let Some(model) = model {
            let retained = model_option(&self.options().await)
                .is_some_and(|option| option.value == OptionValue::Select(model.to_owned()));
            if !retained {
                return Err(Error::Selection(format!("model {model:?}")));
            }
        }
        Ok(reconcile(&self.options().await, &preferred))
    }

    /// Applies changes in order, looking up each option after all earlier
    /// changes. A model-only change retains the preferred effort.
    ///
    /// # Errors
    /// Returns an error for an invalid option or a failed setting request.
    pub async fn configure(
        &self,
        changes: &[OptionChange],
        mut desired: Desired,
    ) -> Result<Desired> {
        for (index, OptionChange { option, value }) in changes.iter().enumerate() {
            let options = self.options().await;
            let setting = options
                .iter()
                .find(|known| known.id == *option)
                .ok_or_else(|| Error::Unavailable(format!("option {option}")))?;
            if !setting.accepts(value) {
                return Err(Error::InvalidOption(option.clone()));
            }
            desired.insert(option.clone(), value.clone());
            self.set_option(option, value).await?;
            if setting.role() == viz_protocol::OptionRole::Model
                && let Some(thinking) = thinking_option(&self.options().await)
                && !changes[index + 1..]
                    .iter()
                    .any(|change| change.option == thinking.id)
            {
                let preferred = desired
                    .get(&thinking.id)
                    .cloned()
                    .or_else(|| self.config.effort.clone().map(OptionValue::Select));
                if let Some(preferred) = preferred {
                    self.set_option(&thinking.id, &preferred).await?;
                }
            }
        }
        Ok(reconcile(&self.options().await, &desired))
    }

    /// Sets a mode from the latest mode catalog.
    ///
    /// # Errors
    /// Returns an error for an unavailable mode or a failed ACP request.
    pub async fn set_mode(&self, mode: &str) -> Result<()> {
        let offered = self.snapshot().await.modes.as_ref().is_some_and(|modes| {
            modes
                .available_modes
                .iter()
                .any(|offered| offered.id.0.as_ref() == mode)
        });
        if !offered {
            return Err(Error::Unavailable(format!("mode {mode:?}")));
        }
        self.agent.set_mode(&self.id, mode).await?;
        self.report(SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(
            mode.to_owned(),
        )))
        .await;
        Ok(())
    }

    /// Sets the title and returns the value to persist, using a local title
    /// when needed.
    ///
    /// # Errors
    /// Returns protocol and transport failures after native title delivery.
    pub async fn set_title(&self, title: &str) -> Result<String> {
        let title = self
            .agent
            .set_title(&self.id, title)
            .await?
            .map_or_else(|| title.to_owned(), |response| response.title);
        self.report(SessionUpdate::SessionInfoUpdate(
            SessionInfoUpdate::new().title(title.clone()),
        ))
        .await;
        Ok(title)
    }

    async fn options(&self) -> Vec<ConfigOption> {
        self.agent.connection.session(SessionCommand::Options).await
    }

    async fn report(&self, update: SessionUpdate) {
        self.agent
            .connection
            .session(|reply| SessionCommand::Report(Box::new(update), reply))
            .await;
    }

    async fn set_option(&self, id: &str, value: &OptionValue) -> Result<()> {
        if id == LEGACY_MODE {
            if let OptionValue::Select(mode) = value {
                let active = self
                    .snapshot()
                    .await
                    .modes
                    .as_ref()
                    .is_some_and(|modes| modes.current_mode_id.0.as_ref() == mode.as_str());
                if !active {
                    self.set_mode(mode).await?;
                }
            }
            return Ok(());
        }
        let unchanged = self
            .options()
            .await
            .iter()
            .find(|option| option.id == id)
            .is_none_or(|option| option.value == *value || !option.accepts(value));
        if unchanged {
            return Ok(());
        }
        let response = self.agent.set_option(&self.id, id, value).await?;
        self.report(SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(
            response.config_options,
        )))
        .await;
        Ok(())
    }

    /// Sets the option `find` locates to exactly `value`, returning its id.
    async fn set_exact(
        &self,
        find: fn(&[ConfigOption]) -> Option<&ConfigOption>,
        label: &str,
        value: &str,
    ) -> Result<String> {
        let wanted = OptionValue::Select(value.to_owned());
        let id = find(&self.options().await)
            .filter(|option| option.accepts(&wanted))
            .map(|option| option.id.clone())
            .ok_or_else(|| Error::Unavailable(format!("{label} {value:?}")))?;
        self.set_option(&id, &wanted).await?;
        let options = self.options().await;
        match find(&options) {
            Some(applied) if applied.value == wanted => Ok(applied.id.clone()),
            _ => Err(Error::Selection(format!(
                "{} {value:?}",
                label.to_lowercase()
            ))),
        }
    }
}
