//! Sidebar footer bar: environment switcher (when multiple environments are
//! configured) or connection status popover, quick project access, offline
//! retry button, and read-only shortcuts/config info popover.

use rune::{El, col, icon, row, text};
use rune_kit::{ButtonVariant, IconButtonVariant, Menu, MenuItem, Placement, Popover};
use viz_client::protocol::EnvironmentStatus;

use crate::{
    app::Desktop,
    keymap::Bind,
    state::{FooterMenu, Status},
    theme::{HAIRLINE, ICON_SMALL, RADIUS_CONTROL, S4, S6, S8, S12, Size, Theme},
    ui,
};

const INFO_TRIGGER_KEY: &str = "sidebar-info-trigger";
const FOOTER_HEIGHT: f32 = 40.0;

/// Clean `40px` footer bar anchored below the Settled drawer.
pub(super) fn footer(desktop: &Desktop, theme: &Theme, layer: &mut Vec<El>) -> El {
    let model = &desktop.model;
    let multi = model.connection.environments.len() > 1;
    let transcript = model.transcript();
    let main_has_retry = transcript
        .is_none_or(|thread| thread.items.is_empty() && thread.before.is_none())
        && !model.busy();
    let show_retry = matches!(model.connection.status, Status::Error(_)) && !main_has_retry;

    let mut bar = row()
        .key("sidebar-footer-bar")
        .w_full()
        .h(FOOTER_HEIGHT)
        .px(S4)
        .gap(S4)
        .center_y();

    if multi {
        bar = bar.child(environment_switcher(desktop, theme, layer));
    } else {
        bar = bar
            .child(single_env_status(desktop, theme, layer))
            .child(rune::spacer());
    }

    if show_retry {
        bar = bar.child(
            rune_kit::Button::new("Retry")
                .variant(ButtonVariant::GhostMuted)
                .control_size(Size::Small.kit())
                .on_press_tx(|desktop: &mut Desktop, tx| {
                    desktop.reconnect(tx);
                })
                .build(&theme.kit)
                .key("retry"),
        );
    }

    bar = bar.child(info_button(desktop, theme, layer));

    col()
        .key("sidebar-footer")
        .w_full()
        .child(ui::rule(theme).key("footer-rule"))
        .child(bar)
}

#[expect(
    clippy::too_many_lines,
    reason = "the single-environment footer composes its dot, machine, and menu"
)]
fn single_env_status(desktop: &Desktop, theme: &Theme, layer: &mut Vec<El>) -> El {
    let model = &desktop.model;
    let open = model.sidebar.footer_menu == Some(FooterMenu::Environments);
    let (dot_color, label, detail) = connection_summary(desktop, theme);
    let current = model.active_env_key();
    let display = if model.connected() { current } else { label };
    let machine = match model
        .connection
        .environments
        .iter()
        .find(|env| env.id == current)
        .map(|env| env.status)
    {
        Some(EnvironmentStatus::Local) | None => &ui::LAPTOP,
        Some(EnvironmentStatus::Reachable | EnvironmentStatus::Unreachable) => &ui::SERVER,
    };
    let trigger = row()
        .key("environment-status-trigger")
        .role("button")
        .label(format!("Environment: {current} ({label})"))
        .help(detail)
        .expanded(open)
        .h(Size::Compact.height())
        .px(S6)
        .gap(S6)
        .center_y()
        .radius(RADIUS_CONTROL)
        .hover_group()
        .hover(theme.hover_wash)
        .press(theme.pressed_wash)
        .focusable(true)
        .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
        .on_press(|desktop: &mut Desktop| {
            desktop.sidebar_toggle_footer_menu(FooterMenu::Environments, None);
        })
        .child(ui::dot(dot_color))
        .child(
            icon(machine, ICON_SMALL + 1.0)
                .color(if open { theme.text } else { theme.icon_muted })
                .group_color(theme.text)
                .a11y_hidden(),
        )
        .child(
            text(display)
                .font(theme.small_medium)
                .color(if model.connected() {
                    theme.text
                } else {
                    theme.muted
                })
                .truncate()
                .a11y_hidden(),
        );

    let mut menu = Menu::new("environment-status-menu")
        .placement(Placement::TopStart)
        .min_width(ui::MENU_WIDTH)
        .open(open)
        .on_close(|desktop: &mut Desktop| desktop.sidebar_close_footer_menu())
        .trigger(trigger);
    if open {
        let mut item = MenuItem::new(current)
            .lead(ui::dot(dot_color))
            .checked(true);
        item = item.description(detail);
        menu = menu.item(item);
        if matches!(model.connection.status, Status::Error(_)) {
            menu = menu.separator().item(
                MenuItem::new("Reconnect")
                    .icon(&ui::REFRESH_CW)
                    .on_select_tx(|desktop: &mut Desktop, tx| {
                        desktop.sidebar_close_footer_menu();
                        desktop.reconnect(tx);
                    }),
            );
        }
    }
    menu.build(&theme.overlay, layer)
}

#[expect(
    clippy::too_many_lines,
    reason = "the environment switcher composes its current env, menu, and reconnect action"
)]
fn environment_switcher(desktop: &Desktop, theme: &Theme, layer: &mut Vec<El>) -> El {
    let model = &desktop.model;
    let open = model.sidebar.footer_menu == Some(FooterMenu::Environments);
    let current = model
        .connection
        .environment
        .as_deref()
        .or_else(|| {
            model
                .connection
                .environments
                .first()
                .map(|env| env.id.as_str())
        })
        .unwrap_or_else(|| model.active_env_key());
    let active_env = model
        .connection
        .environments
        .iter()
        .find(|env| env.id == current);
    let (color, note, help) = match &model.connection.status {
        Status::Connecting => (
            theme.warning,
            Some("Connecting…"),
            model
                .connection
                .endpoint
                .as_deref()
                .unwrap_or("Connecting…"),
        ),
        Status::Incompatible(message) => (theme.danger, Some("Incompatible"), message.as_str()),
        Status::Error(message) => (theme.danger, Some("Offline"), message.as_str()),
        Status::Connected { .. } => match active_env.map(|env| env.status) {
            Some(EnvironmentStatus::Unreachable) => (
                theme.faint,
                Some("Unreachable"),
                active_env
                    .and_then(|env| env.url.as_deref())
                    .unwrap_or("Unreachable"),
            ),
            Some(EnvironmentStatus::Reachable) => (
                theme.success,
                None,
                active_env
                    .and_then(|env| env.url.as_deref())
                    .unwrap_or("Reachable"),
            ),
            Some(EnvironmentStatus::Local) | None => (theme.success, None, "Local"),
        },
    };
    let machine = match active_env.map(|env| env.status) {
        Some(EnvironmentStatus::Local) | None => &ui::LAPTOP,
        Some(EnvironmentStatus::Reachable | EnvironmentStatus::Unreachable) => &ui::SERVER,
    };
    let trigger = row()
        .key("environment-picker-trigger")
        .role("combobox")
        .label("Environment")
        .a11y_value(current)
        .help(help)
        .expanded(open)
        .focusable(true)
        .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
        .hover_group()
        .hover(theme.hover_wash)
        .press(theme.pressed_wash)
        .w_full()
        .h(Size::Compact.height())
        .px(S8)
        .gap(S6)
        .center_y()
        .radius(RADIUS_CONTROL)
        .on_press(|desktop: &mut Desktop| {
            desktop.sidebar_toggle_footer_menu(FooterMenu::Environments, None);
        })
        .child(ui::dot(color))
        .child(
            icon(machine, ICON_SMALL + 1.0)
                .color(if open { theme.text } else { theme.muted })
                .group_color(theme.text)
                .a11y_hidden(),
        )
        .child(
            text(current)
                .font(theme.small_medium)
                .color(theme.text)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate()
                .a11y_hidden(),
        )
        .children(note.map(|note| {
            text(note)
                .font(theme.micro)
                .color(theme.faint)
                .a11y_hidden()
        }))
        .child(
            icon(&ui::CHEVRONS_UP_DOWN, ICON_SMALL)
                .key("chevron")
                .color(if open { theme.text } else { theme.faint })
                .group_color(theme.text)
                .a11y_hidden(),
        );
    let mut menu = Menu::new("environment-picker")
        .placement(Placement::TopStart)
        .min_width(ui::MENU_WIDTH)
        .open(open)
        .on_close(|desktop: &mut Desktop| desktop.sidebar_close_footer_menu())
        .trigger(trigger);
    if open {
        menu = ui::menu_items(menu, environment_items(desktop, theme));
    }
    menu.build(&theme.overlay, layer)
        .grow(1.0)
        .shrink()
        .min_w(0.0)
}

fn environment_items<'a>(
    desktop: &'a Desktop,
    theme: &'a Theme,
) -> impl Iterator<Item = MenuItem> + 'a {
    let model = &desktop.model;
    model.connection.environments.iter().map(move |env| {
        let id = env.id.clone();
        let selected = model.connection.environment.as_deref() == Some(env.id.as_str());
        let offline = env.status == EnvironmentStatus::Unreachable;
        let (status_label, dot_color) = match env.status {
            EnvironmentStatus::Local => ("Local", theme.success),
            EnvironmentStatus::Reachable => ("Reachable", theme.success),
            EnvironmentStatus::Unreachable => ("Offline", theme.faint),
        };
        let mut item = MenuItem::new(&env.id)
            .lead(ui::dot(dot_color))
            .checked(selected)
            .disabled(offline)
            .on_select_tx(move |desktop: &mut Desktop, tx| {
                desktop.open_in_environment(id.clone(), None, Some(tx));
            });
        if let Some(url) = &env.url {
            item = item.description(url);
        } else if !offline {
            item = item.description(status_label);
        }
        if offline {
            item = item.badge(status_label);
        }
        item
    })
}

fn info_button(desktop: &Desktop, theme: &Theme, layer: &mut Vec<El>) -> El {
    let open = desktop.model.sidebar.footer_menu == Some(FooterMenu::Info);
    let trigger = rune_kit::IconButton::new(&ui::SETTINGS)
        .help("Shortcuts & config")
        .variant(IconButtonVariant::GhostMuted)
        .control_size(Size::Compact.kit())
        .expanded(open)
        .on_press_tx(|desktop: &mut Desktop, tx| {
            desktop.sidebar_toggle_footer_menu(FooterMenu::Info, Some(tx));
        })
        .build(&theme.kit)
        .key(INFO_TRIGGER_KEY);

    if !open {
        return trigger;
    }
    let close = |desktop: &mut Desktop| desktop.sidebar_close_footer_menu();
    let shortcuts = [
        ("Command palette", Bind::Palette),
        ("Toggle sidebar", Bind::Sidebar),
        ("Toggle inspector", Bind::Inspector),
        ("New thread", Bind::NewThread),
        ("Jump to thread", Bind::JumpToThread),
        ("Rename thread", Bind::Rename),
    ];
    let mut body = col().w(220.0).gap(S8);
    for (label, caps) in shortcuts {
        body = body.child(
            row()
                .w_full()
                .gap(S8)
                .center_y()
                .child(text(label).font(theme.small).color(theme.muted).grow(1.0))
                .child(ui::keybind(caps, theme)),
        );
    }
    body = body.child(ui::rule(theme)).child(
        text("Process settings live in config.toml")
            .font(theme.micro)
            .color(theme.faint),
    );
    Popover::new("sidebar-info-popover")
        .trigger(trigger)
        .title("Keyboard shortcuts")
        .padding(S12)
        .placement(Placement::TopEnd)
        .gutter(S6)
        .open(true)
        .on_close(close)
        .child(body)
        .build(&theme.overlay, layer)
}

fn connection_summary<'a>(
    desktop: &'a Desktop,
    theme: &Theme,
) -> (rune::Color, &'static str, &'a str) {
    let model = &desktop.model;
    match &model.connection.status {
        Status::Connecting => (
            theme.warning,
            "Connecting…",
            model
                .connection
                .endpoint
                .as_deref()
                .unwrap_or("Connecting…"),
        ),
        Status::Connected { version } => (
            theme.success,
            "Connected",
            model
                .connection
                .endpoint
                .as_deref()
                .unwrap_or(version.as_str()),
        ),
        Status::Incompatible(message) => (theme.danger, "Incompatible", message.as_str()),
        Status::Error(message) => (theme.danger, "Offline", message.as_str()),
    }
}
