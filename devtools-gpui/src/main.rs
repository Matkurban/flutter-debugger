#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod backend;
mod cli;
mod protocol;
mod single_instance;
mod theme;
mod ui;

use std::sync::Arc;

use backend::{BackendCommand, spawn_backend_worker};
use cli::{CliLaunchArgs, print_usage};
use gpui_kit::{
    AppContext as _, Bounds, KeyBinding, Menu, MenuItem, QuitMode, WindowBounds, WindowOptions,
    assets::AllAssets,
    component::{Theme, ThemeMode},
    px, size,
};
use protocol::DevToolsPage;
use single_instance::{SingleInstanceFocusCommand, try_forward_or_bind_single_instance};
use ui::app::{
    CloseWindowAction, HotReloadAction, HotRestartAction, QuitAction, RootView,
    SwitchTabInspector, SwitchTabLogging, SwitchTabMemory, SwitchTabNetwork,
    SwitchTabPerformance,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_usage();
        return;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("flutter-devtools-gpui {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let launch_args = CliLaunchArgs::parse(&args);

    let (single_instance_rx, instance_guard) =
        match try_forward_or_bind_single_instance(&SingleInstanceFocusCommand {
            action: "focus".to_string(),
            page: launch_args.page.map(|p| p.as_slug().to_string()),
            project: launch_args.project.clone(),
            session_id: launch_args.session_id.clone(),
            vm_uri: launch_args.vm_uri.clone(),
        }) {
            Ok(Some((rx, guard))) => (rx, Some(Arc::new(guard))),
            Ok(None) => return,
            Err(err) => {
                eprintln!("[flutter-devtools-gpui] single-instance warning: {err}");
                let (_, rx) = async_channel::unbounded();
                (rx, None)
            }
        };

    let (cmd_tx, event_rx) = spawn_backend_worker(launch_args.clone());

    gpui_kit::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .with_assets(AllAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            Theme::set_scrollbar_mode(
                gpui_kit::component::scroll::ScrollbarMode::Always,
                cx,
            );
            Theme::update(cx, |theme| {
                theme.scrollbar =
                    theme::DevToolsTheme::to_hsla(theme::DevToolsTheme::bg_toolbar(), 0.78);
                theme.tokens.scrollbar_thumb =
                    theme::DevToolsTheme::to_hsla(theme::DevToolsTheme::text_secondary(), 0.62)
                        .into();
                theme.tokens.scrollbar_thumb_hover =
                    theme::DevToolsTheme::to_hsla(theme::DevToolsTheme::accent_blue(), 0.90)
                        .into();
            });

            let guard_on_close = instance_guard.clone();
            let cmd_tx_on_close = cmd_tx.clone();
            cx.on_window_closed(move |cx, _window_id| {
                if cx.windows().is_empty() {
                    if let Some(ref guard) = guard_on_close {
                        guard.begin_shutdown();
                    }
                    let _ = cmd_tx_on_close.try_send(BackendCommand::Shutdown);
                    cx.quit();
                }
            })
            .detach();

            let guard_on_quit = instance_guard.clone();
            let cmd_tx_on_quit = cmd_tx.clone();
            cx.on_app_quit(move |_| {
                if let Some(ref guard) = guard_on_quit {
                    guard.begin_shutdown();
                }
                let _ = cmd_tx_on_quit.try_send(BackendCommand::Shutdown);
                async {}
            })
            .detach();

            cx.on_action(|_: &QuitAction, cx| {
                cx.quit();
            });

            cx.on_action(|_: &CloseWindowAction, cx| {
                if let Some(window) = cx
                    .active_window()
                    .or_else(|| cx.windows().into_iter().next())
                {
                    cx.defer(move |cx| {
                        let _ = window.update(cx, |_, window, _| {
                            window.remove_window();
                        });
                    });
                }
            });

            cx.bind_keys([
                KeyBinding::new("cmd-1", SwitchTabInspector, None),
                KeyBinding::new("cmd-2", SwitchTabNetwork, None),
                KeyBinding::new("cmd-3", SwitchTabLogging, None),
                KeyBinding::new("cmd-4", SwitchTabPerformance, None),
                KeyBinding::new("cmd-5", SwitchTabMemory, None),
                KeyBinding::new("cmd-r", HotReloadAction, None),
                KeyBinding::new("cmd-shift-r", HotRestartAction, None),
                KeyBinding::new("cmd-w", CloseWindowAction, None),
                KeyBinding::new("cmd-q", QuitAction, None),
            ]);

            cx.set_menus(vec![Menu {
                name: "Flutter DevTools".into(),
                items: vec![
                    MenuItem::action("Close Window", CloseWindowAction),
                    MenuItem::separator(),
                    MenuItem::action("Quit Flutter DevTools", QuitAction),
                ],
                disabled: false,
            }]);

            let bounds = Bounds::centered(None, size(px(1280.0), px(820.0)), cx);
            let window_options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(900.0), px(560.0))),
                focus: true,
                show: true,
                ..Default::default()
            };

            let initial_page = launch_args.page.unwrap_or(DevToolsPage::Network);
            let cmd_tx_clone = cmd_tx.clone();
            let event_rx_clone = event_rx.clone();
            let single_rx_clone = single_instance_rx.clone();

            match gpui_kit::open_window(window_options, cx, move |window, cx| {
                cx.new(|cx| {
                    RootView::new(
                        initial_page,
                        cmd_tx_clone,
                        event_rx_clone,
                        single_rx_clone,
                        window,
                        cx,
                    )
                })
            }) {
                Ok(_) => {
                    cx.activate(true);
                }
                Err(err) => {
                    eprintln!("Failed to open Flutter DevTools GPUI window: {err}");
                    if let Some(ref guard) = instance_guard {
                        guard.begin_shutdown();
                    }
                    let _ = cmd_tx.try_send(BackendCommand::Shutdown);
                    cx.quit();
                }
            }
        });
}
