//! Kuboid: a native Kubernetes desktop client (Rust + GPUI).
//!
//! Module map: `windows` (every window, moving tabs between them, the saved layout) ·
//! `window_shell` (a window: tab strip and active tab) with `tab_list`, `tab_drag` · `tab`
//! (cluster picker or workspace) · `welcome` (cluster picker, connect flow) · `workspace`
//! (a connected tab) with `sidebar`, `palette`, `namespace_picker`, `debug_hud` · panes
//! `overview`, `table_view`, `detail` · shared: `nav` (routes, `Navigator`), `sessions` (one
//! session per cluster, shared by its tabs), `session_state` (`ClusterSession`), `stores` (live
//! tables), `metrics` (CPU and memory usage), `components`, `theme`, `actions` (keymap),
//! `persist` (state file), `app` (quit flow), `selftest`.

mod actions;
mod app;
mod cluster_identity;
mod cluster_settings;
mod components;
mod debug_hud;
mod detail;
mod logs_view;
mod metrics;
mod namespace_picker;
mod nav;
mod overview;
mod palette;
mod persist;
mod selftest;
mod selftest_logs;
mod selftest_metrics;
mod selftest_tabs;
mod session_state;
mod sessions;
mod sidebar;
mod stores;
mod tab;
mod tab_drag;
mod tab_list;
mod table_view;
mod theme;
mod welcome;
mod window_shell;
mod windows;
mod workspace;

use std::sync::Arc;

use gpui::App;
use kuboid_core::kubeconfig::{KubeconfigProvider, prime_login_shell_path};
use kuboid_core::mock::MockProvider;
use kuboid_core::provider::ProviderRegistry;

use crate::persist::Persist;
use crate::session_state::{Providers, Tokio};
use crate::sessions::Sessions;
use crate::windows::Windows;

fn main() {
    let selftest = selftest::enabled();
    if selftest {
        selftest::install_panic_hook();
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("kuboid-tokio").build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("kuboid: could not start the async runtime: {error}");
            std::process::exit(1);
        }
    };
    let rt = runtime.handle().clone();

    // `KUBOID_DEMO` is the development/self-test mode: only the built-in demo provider is
    // enabled, so nothing on this machine (kubeconfig, credentials helpers) is touched.
    let demo_only = std::env::var_os("KUBOID_DEMO").is_some_and(|id| !id.is_empty());
    let mut registry = ProviderRegistry::new();
    #[cfg(feature = "kitt")]
    let mut kitt = None;
    if !demo_only {
        std::thread::spawn(prime_login_shell_path);
        registry.register(Arc::new(KubeconfigProvider::new(rt.clone())));
        // The KITT plugin is Atlassian-only: it appears only where KITT is actually installed.
        #[cfg(feature = "kitt")]
        if kuboid_kitt::detected() {
            kitt = Some(kuboid_kitt::register(&mut registry, rt.clone()));
        }
    }
    registry.register(Arc::new(MockProvider::new(rt.clone())));

    gpui_platform::application().with_assets(gpui_kit_assets::Assets).run(move |cx: &mut App| {
        gpui_component::init(cx);
        cx.set_global(Tokio(rt));
        cx.set_global(Providers(registry));
        cx.set_global(if selftest { Persist::in_memory() } else { Persist::load() });
        cx.set_global(Sessions::new(Sessions::default_linger(selftest)));
        // Demo tabs never overwrite a real layout. The self-test keeps its state in memory, so
        // there the layout is saved (and checked) without touching a file.
        cx.set_global(Windows::new(selftest || !demo_only, selftest));
        tab_drag::init(cx);
        #[cfg(feature = "kitt")]
        if let Some(kitt) = kitt {
            cx.set_global(app::Kitt(kitt));
        }
        theme::apply_theme(Persist::get(cx).theme, None, cx);
        actions::bind_keys(cx);
        logs_view::bind_keys(cx);
        cx.set_menus(actions::app_menus(&[]));
        // The Window menu lists every open tab, named in words (a native menu shows no colour):
        // rebuilt whenever a tab opens, closes, moves or is renamed.
        cx.set_global(cluster_identity::OpenTabs::default());
        cx.observe_global::<cluster_identity::OpenTabs>(|cx| {
            cx.set_menus(actions::app_menus(&Windows::menu_tabs(cx)));
        })
        .detach();
        cx.on_action(|action: &actions::ActivateTab, cx| {
            let tab = nav::TabId(action.tab);
            cx.defer(move |cx| Windows::activate_tab(tab, cx));
        });
        cx.on_action(|_: &actions::Quit, cx| app::quit(cx));
        // Closing the last window quits; its layout is what the next start brings back.
        cx.on_window_closed(|cx, window| {
            if Windows::window_closed(window, cx) {
                app::quit(cx);
            }
        })
        .detach();
        // Terminations that never reach `Quit` (Dock > Quit, logout, restart): clean up before
        // the process is gone. After a regular quit this finds nothing left to do.
        cx.on_app_quit(|cx| {
            app::terminate(cx);
            std::future::ready(())
        })
        .detach();

        // The windows of the last run, or a first one (which connects to `KUBOID_DEMO` when set).
        let saved = if Windows::persists(cx) { Persist::get(cx).windows.clone() } else { Vec::new() };
        let opening = Windows::launch(saved, cx);
        cx.spawn(async move |cx| match opening.await {
            Some(window) if selftest => cx.update(|cx| selftest::run(window, cx)),
            Some(_) => {}
            None => {
                eprintln!("kuboid: could not open a window");
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        // The self-test must not steal focus from whoever runs it.
        if !selftest {
            cx.activate(true);
        }
    });
    // Do not wait for stuck blocking tasks (e.g. a hung credential helper).
    runtime.shutdown_timeout(std::time::Duration::from_millis(500));
}
