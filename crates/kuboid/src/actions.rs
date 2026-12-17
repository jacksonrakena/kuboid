//! Every action of the app and the default keymap.
//!
//! # Key contexts
//!
//! | Context           | Set by                                   | Purpose                              |
//! |-------------------|------------------------------------------|--------------------------------------|
//! | `Kuboid`          | every window's shell                     | tab, window and app-level commands   |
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
//!
//! # Tabs and windows
//!
//! A tab (its workspace, sidebar and panes) can be moved to another window while it is live.
//! Code inside a tab therefore must not tie itself to the window it was created in:
//!
//! * Do not use `cx.spawn_in`, `cx.on_focus*`, `cx.observe_window_*` or `observe_global_in`,
//!   and do not capture `window.window_handle()`. Reach the window the tab is in *now* through
//!   `nav.home().update(cx, ..)` (from `cx.defer` or a task).
//! * Use plain `cx.subscribe`/`cx.observe` when the callback does not need the window.
//! * Every text input (`InputState`, `EditorState`) a pane owns is bound to its creation window:
//!   recreate it in the pane's `rehome`, which the workspace calls after a move.
//! * A tab that is not the active one of its window is not rendered: state that must survive
//!   that (scroll offsets, sizes) belongs in a field or handle, not in element state.
//! * Navigation needs little thought: a cmd-click that ends in `nav.navigate`/`nav.open_table`
//!   opens a background tab (shift: a foreground one). Context menus use `nav.open_in`.
//! * A middle click is the exception that needs a line: GPUI never reports it to `on_click`.
//!   Make a link with `.on_link_click(&nav, ..)` instead of `.on_click(..)`, or add
//!   `.on_middle_click(..)` where the plain click does more than navigate
//!   (`components::LinkClick`). Something that is not a link gets neither, and a middle click
//!   on it does nothing.
//! * A tab's cluster is named by its identity (`cluster_identity`): colour, alias and caution
//!   mark come from there, never from a colour picked on the spot.
//!
//! Bare `1`/`2`/`3` are the object tabs; `cmd-1`..`cmd-9` select window tabs. `cmd-shift-w`
//! stays "Switch cluster…" (per tab); `cmd-w` closes the tab, and the window with its last tab.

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
        /// A new tab on the active tab's cluster, or a cluster picker (`cmd-t`).
        NewTab,
        /// A new tab showing the cluster picker (`cmd-alt-t`).
        NewClusterTab,
        NewWindow,
        /// Close the active tab; the last tab closes the window (`cmd-w`).
        CloseTab,
        CloseWindow,
        /// Bring back the tab or window closed last (`cmd-shift-t`).
        ReopenClosedTab,
        NextTab,
        PrevTab,
        SelectTab1,
        SelectTab2,
        SelectTab3,
        SelectTab4,
        SelectTab5,
        SelectTab6,
        SelectTab7,
        SelectTab8,
        SelectLastTab,
        MoveTabLeft,
        MoveTabRight,
        MoveTabToNewWindow,
        DuplicateTab,
        CloseOtherTabs,
        CloseTabsToRight,
        /// `enter`, opening the result in a background tab (`cmd-enter`).
        ConfirmInNewTab,
        /// `enter`, opening the result in a new tab and switching to it (`cmd-shift-enter`).
        ConfirmInNewForegroundTab,
        /// Sort the window's tabs so that each cluster's tabs sit together.
        GroupTabsByCluster,
        /// Close every tab of this window that is on the active tab's cluster.
        CloseClusterTabs,
        /// Alias, colour and caution mark of the active tab's cluster.
        ClusterSettings,
    ]
);

/// Show the open tab with this id, in whichever window it is: the items of the Window menu.
#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = kuboid, no_json)]
pub struct ActivateTab {
    pub tab: u64,
}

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
    pub const NEW_TAB: &str = "cmd-t";
    pub const NEW_CLUSTER_TAB: &str = "cmd-alt-t";
    pub const CLOSE_TAB: &str = "cmd-w";
    pub const YAML: &str = "y";
    pub const MANAGED_FIELDS: &str = "m";
    pub const SECRET_DECODE: &str = "x";
    pub const COPY: &str = "cmd-c";
}

/// Installs the default keymap. Call after `gpui_component::init` so these bindings take
/// precedence over the built-in ones at equal context depth.
pub fn bind_keys(cx: &mut App) {
    let ws = Some(WORKSPACE_CONTEXT);
    let app = Some(APP_CONTEXT);
    let mut bindings = vec![
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new(keys::NEW_TAB, NewTab, app),
        KeyBinding::new(keys::NEW_CLUSTER_TAB, NewClusterTab, app),
        KeyBinding::new("cmd-n", NewWindow, app),
        KeyBinding::new(keys::CLOSE_TAB, CloseTab, app),
        KeyBinding::new("cmd-shift-t", ReopenClosedTab, app),
        KeyBinding::new("ctrl-tab", NextTab, app),
        KeyBinding::new("cmd-shift-]", NextTab, app),
        KeyBinding::new("cmd-}", NextTab, app),
        KeyBinding::new("ctrl-shift-tab", PrevTab, app),
        KeyBinding::new("cmd-shift-[", PrevTab, app),
        KeyBinding::new("cmd-{", PrevTab, app),
        KeyBinding::new("cmd-1", SelectTab1, app),
        KeyBinding::new("cmd-2", SelectTab2, app),
        KeyBinding::new("cmd-3", SelectTab3, app),
        KeyBinding::new("cmd-4", SelectTab4, app),
        KeyBinding::new("cmd-5", SelectTab5, app),
        KeyBinding::new("cmd-6", SelectTab6, app),
        KeyBinding::new("cmd-7", SelectTab7, app),
        KeyBinding::new("cmd-8", SelectTab8, app),
        KeyBinding::new("cmd-9", SelectLastTab, app),
        KeyBinding::new("ctrl-shift-pageup", MoveTabLeft, app),
        KeyBinding::new("ctrl-shift-pagedown", MoveTabRight, app),
        KeyBinding::new("cmd-enter", ConfirmInNewTab, ws),
        KeyBinding::new("cmd-shift-enter", ConfirmInNewForegroundTab, ws),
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
            KeyBinding::new("cmd-enter", ConfirmInNewTab, Some(context)),
            KeyBinding::new("cmd-shift-enter", ConfirmInNewForegroundTab, Some(context)),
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

/// The native menu bar. `tabs` are the open tabs of every window, as the Window menu lists
/// them: the id to switch to and the tab's name in words (route, cluster, caution mark and
/// state: a native menu has no colour to show), a separator between windows.
pub fn app_menus(tabs: &[Vec<(u64, String)>]) -> Vec<Menu> {
    let menu = |name: &'static str, items: Vec<MenuItem>| Menu { name: name.into(), items, disabled: false };
    let mut window_tabs = Vec::new();
    for window in tabs.iter().filter(|window| !window.is_empty()) {
        window_tabs.push(MenuItem::separator());
        window_tabs.extend(window.iter().map(|(tab, name)| MenuItem::action(name.clone(), ActivateTab { tab: *tab })));
    }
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
            "File",
            vec![
                MenuItem::action("New Tab", NewTab),
                MenuItem::action("New Tab on Another Cluster…", NewClusterTab),
                MenuItem::action("New Window", NewWindow),
                MenuItem::action("Reopen Closed Tab", ReopenClosedTab),
                MenuItem::separator(),
                MenuItem::action("Duplicate Tab", DuplicateTab),
                MenuItem::separator(),
                MenuItem::action("Close Tab", CloseTab),
                MenuItem::action("Close Other Tabs", CloseOtherTabs),
                MenuItem::action("Close Tabs on This Cluster", CloseClusterTabs),
                MenuItem::action("Close Window", CloseWindow),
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
        menu(
            "Cluster",
            vec![
                MenuItem::action("Refresh API resources", RefreshDiscovery),
                MenuItem::separator(),
                MenuItem::action("Cluster Settings: Alias, Colour, Caution…", ClusterSettings),
            ],
        ),
        menu(
            "Window",
            [
                MenuItem::action("Next Tab", NextTab),
                MenuItem::action("Previous Tab", PrevTab),
                MenuItem::separator(),
                MenuItem::action("Move Tab Left", MoveTabLeft),
                MenuItem::action("Move Tab Right", MoveTabRight),
                MenuItem::action("Move Tab to New Window", MoveTabToNewWindow),
                MenuItem::action("Group Tabs by Cluster", GroupTabsByCluster),
            ]
            .into_iter()
            .chain(window_tabs)
            .collect(),
        ),
    ]
}
