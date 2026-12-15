//! Kuboid: a native Kubernetes desktop client (Rust + GPUI).
//!
//! Module map: `app` (root view, quit flow) · `welcome` (cluster picker, connect flow) ·
//! `workspace` (connected shell) with `sidebar`, `palette`, `namespace_picker`, `debug_hud` ·
//! panes `overview`, `table_view`, `detail` · shared: `nav` (routes, `Navigator`),
//! `session_state` (`ClusterSession`), `stores` (live tables), `components`, `theme`,
//! `actions` (keymap), `persist` (state file), `selftest`.

mod actions;
mod app;
mod components;
mod debug_hud;
mod detail;
mod namespace_picker;
mod nav;
mod overview;
mod palette;
mod persist;
mod selftest;
mod session_state;
mod sidebar;
mod stores;
mod table_view;
mod theme;
mod welcome;
mod workspace;

use std::sync::Arc;

use gpui::{App, AppContext as _, Bounds, WindowBounds, WindowOptions, px, size};
use gpui_component::{Root, TitleBar};
use kuboid_core::kubeconfig::{KubeconfigProvider, prime_login_shell_path};
use kuboid_core::mock::MockProvider;
use kuboid_core::provider::ProviderRegistry;

use crate::app::KuboidApp;
use crate::persist::Persist;
use crate::session_state::{ActiveSession, Providers, Tokio};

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
        cx.set_global(ActiveSession::default());
        #[cfg(feature = "kitt")]
        if let Some(kitt) = kitt {
            cx.set_global(app::Kitt(kitt));
        }
        theme::apply_theme(Persist::get(cx).theme, None, cx);
        actions::bind_keys(cx);
        cx.set_menus(actions::app_menus());
        cx.on_action(|_: &actions::Quit, cx| app::quit(cx));
        cx.on_window_closed(|cx, _| app::quit(cx)).detach();
        // Terminations that never reach `Quit` (Dock > Quit, logout, restart): clean up before
        // the process is gone. After a regular quit this finds nothing left to do.
        cx.on_app_quit(|cx| {
            app::terminate(cx);
            std::future::ready(())
        })
        .detach();

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(1400.), px(750.)), cx))),
            window_min_size: Some(size(px(800.), px(400.))),
            ..TitleBar::window_options()
        };
        cx.spawn(async move |cx| {
            let opened = cx
                .open_window(options, |window, cx| {
                    let app = cx.new(|cx| KuboidApp::new(window, cx));
                    cx.new(|cx| Root::new(app, window, cx))
                })
                .await;
            match opened {
                Ok(window) if selftest => cx.update(|cx| selftest::run(window, cx)),
                Ok(_) => {}
                Err(error) => {
                    eprintln!("kuboid: could not open the window: {error:#}");
                    cx.update(|cx| cx.quit());
                }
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
