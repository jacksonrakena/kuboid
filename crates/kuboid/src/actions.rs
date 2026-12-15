//! Every action of the app and the default keymap.
//!
//! # Key contexts
//!
//! | Context           | Set by                                   | Purpose                              |
//! |-------------------|------------------------------------------|--------------------------------------|
//! | `Kuboid`          | the app root                             | app-level commands                   |
//! | `Workspace`       | the connected shell                      | navigation and pane shortcuts        |
//! | `ListNav`         | welcome, sidebar, palette, namespace picker | `up/down/enter/escape` over a list |
//! | `NamespacePicker` | the namespace picker                     | `space`, `cmd-a`                     |
//!
//! # Rules for pane authors
//!
//! * Handle actions with `.on_action(cx.listener(..))` on your root element, which must
//!   `.track_focus(&self.focus_handle)`. The workspace focuses the pane after navigating to it.
//! * Single-letter shortcuts (`j`, `k`, `y`, `m`, `x`, `1`..`3`, `/`, `:`) never fire while a text
//!   input is focused: [`bind_keys`] masks each of them with `NoAction` in the `Input` context, so
//!   the key is typed instead. Handlers need no `has_focused_input` check.
//! * [`Cancel`] (escape) bubbles: clear your search if it has text, otherwise call
//!   `cx.propagate()` so the workspace can close an overlay or go back.
//! * [`SelectNext`], [`SelectPrev`] and [`Confirm`] reach a pane only when no deeper context
//!   (gpui-component's `Table`, `Input`) claims `up`/`down`/`enter`; `j`/`k` always do.
//! * The workspace itself handles [`ObjectTab1`]..[`ObjectTab3`] and [`JumpToYaml`] by calling
//!   `DetailView::set_tab`, and forwards [`FocusSearch`] to the pane when focus is elsewhere.

use gpui::{App, KeyBinding, Menu, MenuItem, NoAction, actions};

actions!(
    kuboid,
    [
        /// Open the command palette (`cmd-k`, `:`).
        OpenPalette,
        /// Focus the current pane's search field (`/`).
        FocusSearch,
        /// Escape: clear search, else close the overlay, else go back.
        Cancel,
        GoBack,
        GoForward,
        /// Move the selection down (`down`, `j`).
        SelectNext,
        /// Move the selection up (`up`, `k`).
        SelectPrev,
        /// Open or apply the selection (`enter`).
        Confirm,
        /// Toggle the highlighted item of a multi-select list (`space`).
        ToggleSelected,
        /// Select everything in a multi-select list (`cmd-a`).
        SelectEverything,
        /// Open the namespace picker (`cmd-shift-n`).
        PickNamespaces,
        /// Clear the namespace filter (`cmd-0`).
        AllNamespaces,
        /// Re-run API discovery (`cmd-r`).
        RefreshDiscovery,
        ToggleDebugHud,
        ToggleSidebar,
        /// Switch the object pane to its YAML tab (`y`).
        JumpToYaml,
        /// YAML tab: show or hide `metadata.managedFields` (`m`).
        ToggleManagedFields,
        /// YAML tab: decode secret data (`x`).
        ToggleSecretDecode,
        /// YAML tab: copy the document (`cmd-c`).
        CopyYaml,
        ObjectTab1,
        ObjectTab2,
        ObjectTab3,
        GoToOverview,
        /// Close the session and return to the welcome screen (`cmd-shift-w`).
        Disconnect,
        /// Cycle the appearance: system, light, dark.
        CycleTheme,
        Quit,
    ]
);

/// Key context of the app root.
pub const APP_CONTEXT: &str = "Kuboid";
/// Key context of the connected shell; pane shortcuts are bound here.
pub const WORKSPACE_CONTEXT: &str = "Workspace";
/// Key context of a search field that drives a list.
pub const LIST_NAV_CONTEXT: &str = "ListNav";
pub const NAMESPACE_PICKER_CONTEXT: &str = "NamespacePicker";
/// Key context of the object pane's YAML tab (set by the detail pane while that tab is shown).
pub const YAML_CONTEXT: &str = "YamlTab";

/// Display strings for tooltips and menus.
pub mod keys {
    pub const PALETTE: &str = "cmd-k";
    pub const SEARCH: &str = "/";
    pub const NAMESPACES: &str = "cmd-shift-n";
    pub const ALL_NAMESPACES: &str = "cmd-0";
    pub const REFRESH: &str = "cmd-r";
    pub const DEBUG_HUD: &str = "cmd-shift-d";
    pub const SIDEBAR: &str = "cmd-b";
    pub const OVERVIEW: &str = "cmd-shift-o";
    pub const DISCONNECT: &str = "cmd-shift-w";
    pub const YAML: &str = "y";
    pub const MANAGED_FIELDS: &str = "m";
    pub const SECRET_DECODE: &str = "x";
    pub const COPY: &str = "cmd-c";
}

/// Installs the default keymap. Call after `gpui_component::init` so these bindings take
/// precedence over the built-in ones at equal context depth.
pub fn bind_keys(cx: &mut App) {
    let ws = Some(WORKSPACE_CONTEXT);
    let mut bindings = vec![
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-k", OpenPalette, ws),
        KeyBinding::new("cmd-[", GoBack, ws),
        KeyBinding::new("cmd-]", GoForward, ws),
        KeyBinding::new("cmd-shift-n", PickNamespaces, ws),
        KeyBinding::new("cmd-0", AllNamespaces, ws),
        KeyBinding::new("cmd-r", RefreshDiscovery, ws),
        KeyBinding::new("cmd-shift-d", ToggleDebugHud, ws),
        KeyBinding::new("cmd-b", ToggleSidebar, ws),
        KeyBinding::new("cmd-shift-o", GoToOverview, ws),
        KeyBinding::new("cmd-shift-w", Disconnect, ws),
        KeyBinding::new("escape", Cancel, ws),
        KeyBinding::new("up", SelectPrev, ws),
        KeyBinding::new("down", SelectNext, ws),
        KeyBinding::new("enter", Confirm, ws),
        KeyBinding::new("cmd-c", CopyYaml, Some(YAML_CONTEXT)),
    ];

    // Single-letter shortcuts, each masked while typing.
    let mut single = |key: &'static str, binding: KeyBinding| {
        bindings.push(binding);
        bindings.push(KeyBinding::new(key, NoAction, Some("Input")));
    };
    single(":", KeyBinding::new(":", OpenPalette, ws));
    single("shift-;", KeyBinding::new("shift-;", OpenPalette, ws));
    single("/", KeyBinding::new("/", FocusSearch, ws));
    single("j", KeyBinding::new("j", SelectNext, ws));
    single("k", KeyBinding::new("k", SelectPrev, ws));
    single("y", KeyBinding::new("y", JumpToYaml, ws));
    single("1", KeyBinding::new("1", ObjectTab1, ws));
    single("2", KeyBinding::new("2", ObjectTab2, ws));
    single("3", KeyBinding::new("3", ObjectTab3, ws));
    single("m", KeyBinding::new("m", ToggleManagedFields, Some(YAML_CONTEXT)));
    single("x", KeyBinding::new("x", ToggleSecretDecode, Some(YAML_CONTEXT)));

    // A search field that drives a list: these sit at the same depth as the input's own
    // bindings and, being bound later, win over them.
    for context in ["ListNav", "ListNav > Input"] {
        bindings.extend([
            KeyBinding::new("up", SelectPrev, Some(context)),
            KeyBinding::new("down", SelectNext, Some(context)),
            KeyBinding::new("enter", Confirm, Some(context)),
            KeyBinding::new("escape", Cancel, Some(context)),
        ]);
    }
    for context in ["NamespacePicker", "NamespacePicker > Input"] {
        bindings.extend([
            KeyBinding::new("space", ToggleSelected, Some(context)),
            KeyBinding::new("cmd-a", SelectEverything, Some(context)),
        ]);
    }
    cx.bind_keys(bindings);
}

/// The native menu bar.
pub fn app_menus() -> Vec<Menu> {
    let menu = |name: &'static str, items: Vec<MenuItem>| Menu { name: name.into(), items, disabled: false };
    vec![
        menu(
            "Kuboid",
            vec![
                MenuItem::action("Switch cluster…", Disconnect),
                MenuItem::separator(),
                MenuItem::action("Quit Kuboid", Quit),
            ],
        ),
        menu(
            "View",
            vec![
                MenuItem::action("Command palette…", OpenPalette),
                MenuItem::action("Toggle sidebar", ToggleSidebar),
                MenuItem::action("Toggle debug HUD", ToggleDebugHud),
                MenuItem::action("Cycle appearance", CycleTheme),
            ],
        ),
        menu(
            "Go",
            vec![
                MenuItem::action("Back", GoBack),
                MenuItem::action("Forward", GoForward),
                MenuItem::separator(),
                MenuItem::action("Overview", GoToOverview),
                MenuItem::separator(),
                MenuItem::action("Pick namespaces…", PickNamespaces),
                MenuItem::action("All namespaces", AllNamespaces),
            ],
        ),
        menu("Cluster", vec![MenuItem::action("Refresh API resources", RefreshDiscovery)]),
    ]
}
