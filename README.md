<div align="center">
<img src="assets/128x128@2x.png" alt="logo" width="128">

# Kuboid

A GUI companion for managing Kubernetes clusters at scale.

Heavily inspired by [k9s](https://k9scli.io/), a tool I use every day at work and love dearly.
</div>

Kuboid is a native desktop app written in Rust on [GPUI](https://www.gpui.rs/), the GPU-accelerated UI framework behind Zed. There is no web view, no JavaScript and no bundled browser: one binary, drawn with Metal.

## Principles

Kuboid's development is driven by my own needs as a Kubernetes engineer at a large organisation, with some key principles guiding development:
- Efficiency and speed for program and user is critical
  - Quick traversal between namespaces, resource types, and resources
  - Keybind-driven workflow (with a `k9s`-like keymap) with minimal mouse usage (except when necessary)
  - Design with scale first - 20,000+ pods, 300+ namespaces, CRDs, operators, ArgoCD, Kargo, etc.
- Support for difficult and complex kubeconfig setups
  - Running scripts to generate kubeconfigs, etc (commonly used in enterprise Kube)
  - Namespace isolation
- Get out of the way
  - Always back out to YAML when user interface paradigms fail

## Feature roadmap
- **Connectivity**
  - [x] Select from available kubeconfig contexts (`$KUBECONFIG` or `~/.kube/config`, re-read on refresh)
  - [x] Exec credential plugins that work from a Finder-launched app (login-shell `PATH`, never prompts)
  - [x] Pluggable cluster providers (see [Cluster providers](#cluster-providers))
  - [x] Recent clusters, quick switching, and reconnect after a lost session
  - [x] Built-in demo clusters (no real cluster needed)
  - [ ] Generate kubeconfigs from script (possible today as a provider plugin; no generic one yet)
  - [ ] Distinguish clusters from various cloud providers
  - [ ] Multi-cluster composition
  - [ ] Proxy support (kube's `proxy-url` handling is compiled in, but untested)
- **Navigation**
  - [x] Command palette / type switcher with fuzzy search (`po`, `pod api-7c`, `ns kube`)
  - [x] Sidebar of every discovered resource type, with search, favourites and collapsible API groups
  - [x] Global multi-namespace filter, applied locally without re-listing
  - [x] Back/forward history
  - [x] Light and dark appearance, following the system
- **Tabs and windows**
  - [x] Tabs in every window, each with its own route, history, search, selection and sidebar; titles follow the route
  - [x] Tabs on different clusters side by side, each marked with its cluster's colour, name and connection state (see [Telling clusters apart](#telling-clusters-apart))
  - [x] Open anything in a new tab or window (`⌘`-click, middle-click, `⌘Enter`, context menus), reopen closed tabs and windows
  - [x] Drag a tab to reorder it, out of the strip into a window of its own, or onto another window's strip; the tab moves as it is, without reloading
  - [x] One connection per cluster, shared by all its tabs and windows; a window can hold tabs on different clusters
  - [x] Windows and tabs restored at the next start, reconnecting only the tabs you look at
  - [ ] A torn-off window that follows the cursor while it is dragged (it appears on release)
- **Resource table**
  - [x] Server-side columns for every type, including CRD `additionalPrinterColumns`
  - [x] Live updates (list + watch), tens of thousands of rows
  - [x] Automatic fallback to a single namespace when cluster-wide lists are forbidden
  - [x] Click-to-sort on any column (ascending, descending, off), typed per column
  - [x] Instant search by name, or across all columns
  - [x] Wide mode (every server column, like `kubectl get -o wide`)
  - [x] Status, readiness and event-type cells coloured by health
  - [x] Copy name or namespace/name from the row menu
  - [x] Search, sort and selection remembered per type for the session
  - [x] Live CPU and memory columns for pods and nodes, sortable, polled only while on screen (see [Resource metrics](#resource-metrics))
  - [ ] Dedicated layouts for well-known types (the server's columns are used for everything)
  - [ ] Custom column layouts
- **Resource view**
  - [x] Live: follows the object as it changes, and keeps the last state visible if it is deleted
  - [x] Overview: metadata, labels and annotations, owner links, finalizers, conditions, spec and status summary
  - [x] Pages for your own CRDs, written in YAML with live related resources (see [Add a page for your CRD](docs/custom-pages.md))
  - [x] YAML view with syntax highlighting and search
    - [x] Hide managed fields
    - [x] Auto-decode secrets
    - [x] Copy
    - [ ] Edit
  - [x] Events view (refreshes while open)
  - Well-known resource types:
    - Pod
      - [x] View container info on pane (image, state, readiness, restarts, last termination)
      - [x] Logs of every container, merged into one live list: per-container filter, text and level filters, pretty JSON, copy and save (see [Pod logs](#pod-logs))
      - [ ] Logs of all the pods of a workload or service
      - [ ] Port forwarding
      - [ ] Exec into pod
      - [ ] Copy to/from pod
- **Cluster overview**
  - [x] Health cards for well-known kinds, counted live from the same tables, respecting the namespace filter
  - [x] Click a card or one of its states to open the matching table
  - [x] Recent warning events, linking to the object they are about

Kuboid is currently read-only: it never creates, edits or deletes anything in a cluster.

The native app (0.2.0) is a recent rewrite of the original Tauri + React version (0.1.x). It has been built and tested only on macOS, and only against the built-in demo clusters and the mock API server; it has not been verified against a real cluster, so expect rough edges there.

### Platform support

**0.2.0 is macOS only.** The 0.1.x releases shipped Linux and Windows installers as well; the rewrite drops them for now:

- **macOS 12 or later** (Apple silicon and Intel): supported; this is what CI builds and what the release `.dmg` images are for. Development and testing so far have been on Apple silicon.
- **Linux**: no release artifact and no working GUI. The workspace does not enable a Linux windowing backend (`gpui_platform`'s `x11` / `wayland` features), so a hand-built binary is not expected to open a window, and nobody has tried. The engine crates (`kuboid-core`, `kuboid-kitt`, `kuboid-probe`) are portable and are tested on Linux in CI.
- **Windows**: no release artifact; never built or run.

If you need Linux or Windows today, the last release with installers for them is the 0.1.x line.

## Building and running

You need Rust 1.100.1 (pinned in `rust-toolchain.toml`, so `rustup` picks it up by itself; `mise install` works too) and macOS 12 or later. The app does not currently run on Linux or Windows; see [Platform support](#platform-support).

```sh
cargo run -p kuboid                              # debug build
cargo run -p kuboid --release                    # what you want for big clusters
KUBOID_DEMO=demo-large cargo run -p kuboid       # straight into a demo cluster
```

**Demo mode.** The "Demo" provider on the welcome screen starts a fake API server inside the app: `demo-small` (4 namespaces), `demo-large` (300 namespaces, 20,400 pods, steady churn) and `demo-churn`. Setting `KUBOID_DEMO=<id>` connects to one at startup and disables every other provider, so nothing on your machine (kubeconfig, credential helpers) is touched. It is the easiest way to develop.

**Xcode.** The Command Line Tools are enough. GPUI's Metal shaders are normally compiled at build time by the `metal` compiler, which only ships with full Xcode; Kuboid instead embeds the shader source and lets Metal compile it when the window opens (GPUI's `runtime_shaders` feature). Release bundles built on a machine with full Xcode can precompile them; `scripts/bundle-macos.sh` does that automatically when it can.

**Packaging.**

```sh
scripts/bundle-macos.sh            # dist/Kuboid.app, ad-hoc signed
scripts/bundle-macos.sh --dmg      # ...and dist/Kuboid-<version>-<arch>.dmg
scripts/bundle-macos.sh --help
scripts/test-bundle-macos.sh       # the script's own regression test
```

The bundle is ad-hoc signed, which is enough to run it on the machine that built it. A downloaded copy (including the release `.dmg`) is blocked by Gatekeeper on first launch until you allow it. Shipping without that prompt needs a Developer ID certificate (`CODESIGN_IDENTITY`) **and** notarisation (`NOTARY_KEYCHAIN_PROFILE`); the script has both paths, but neither has been exercised because no identity is set up.

With `--no-build` the script packages whatever binary is in `target/`, so it inspects that binary and refuses to continue if it contains the KITT provider and `--kitt` was not given (or the other way round). A KITT build can therefore never be packaged under the public image's name.

**Environment variables.**

| Variable | Effect |
|---|---|
| `KUBECONFIG` | Kubeconfig files to read, as for `kubectl`. |
| `KUBOID_DEMO` | Demo cluster id to connect to at startup; also disables the other providers. |
| `KUBOID_STATE_DIR` | Directory for `state.json` (recents, favourites, namespace selection, each cluster's alias, colour and caution mark, appearance). Default: `~/Library/Application Support/Kuboid`. It never holds credentials. |
| `KUBOID_SELFTEST` | With `KUBOID_DEMO`, runs a scripted UI self-test and prints timings. |
| `KUBOID_LOGS_GRACE_MS` | How long a pod's log connection stays open after its container is hidden or its tab goes to the background, in milliseconds. Default: 15000 (1000 in the self-test). |
| `KUBOID_METRICS_INTERVAL_MS` | Poll interval of resource metrics in milliseconds; the other metrics durations scale with it. Default: 15000 (the self-test's metrics steps need 1000 and are skipped without it). |
| `KUBOID_KITT_ALLOW_LEVELS` | KITT builds only. Ignored (a warning is logged if it is set): no setting can widen KITT access beyond `read`. See [the KITT plugin](#the-kitt-plugin-atlassian-only). |

## Keyboard shortcuts

| Key | Action |
|---|---|
| `⌘K` or `:` | Command palette / type switcher |
| `/` | Focus the current pane's search |
| `Esc` | Clear the search, else close the overlay, else go back |
| `⌘[` / `⌘]` | Back / forward |
| `↑` `↓` or `k` `j` | Move the selection |
| `Enter` | Open the selection |
| `⌘⇧N` | Namespace picker (`Space` toggles, `⌘A` selects all, `Enter` applies) |
| `⌘0` | All namespaces |
| `⌘⇧O` | Cluster overview |
| `⌘B` | Toggle the sidebar |
| `⌘R` | Refresh API resources (re-run discovery) |
| `⌘⇧D` | Toggle the debug HUD |
| `1` `2` `3` | Object tabs: Overview, YAML, Events |
| `4` or `l` | A pod's Logs tab (see [Pod logs](#pod-logs)) |
| `y` | Jump to the YAML tab |
| `m` | YAML tab: show or hide managed fields |
| `x` | YAML tab: decode secret values |
| `⌘C` | YAML tab: copy the document |
| `⌘⇧W` | Disconnect this tab and return to the cluster picker |
| `⌘Q` | Quit |

Tabs and windows:

| Key | Action |
|---|---|
| `⌘T` | New tab on the same cluster (`⌥⌘T`: a new tab on the cluster picker) |
| `⌘N` | New window on the same cluster |
| `⌘W` | Close the tab; the last tab closes the window (a middle-click on a tab closes it too) |
| `⌘⇧T` | Reopen the tab or window closed last |
| `⌃Tab` / `⌃⇧Tab`, `⌘⇧]` / `⌘⇧[` | Next / previous tab |
| `⌘1` … `⌘8`, `⌘9` | Select that tab; the last tab |
| `⌘`-click, `⌘Enter` | Open in a new background tab (`⌘⇧`: in the foreground) |
| Middle-click on a link | Open it in a new background tab (`⇧` middle-click: in the foreground) |
| `⌃⇧PageUp` / `⌃⇧PageDown` | Move the tab left / right |
| `Esc` while dragging a tab | Put the tab back where it was |

In a tab's context menu: New Tab to the Right, Duplicate, Move Tab to New Window, Move Tab to Window, Group Tabs by Cluster, Close, Close Others, Close Tabs to the Right, Close Tabs on (that cluster) and Cluster Settings. The Window menu has the moves and the grouping as well, and lists every open tab of every window by title and cluster, so nothing needs the mouse.

**Middle-click.** A middle-click on anything that leads to a resource opens it in a new tab behind the one you are in, on the same connection: a table row, a link or a related row on an object page, the breadcrumb and the namespace in an object's header, a card, a state or a warning event on the cluster overview, a resource type in the sidebar and a result in the command palette. With `⇧` held the new tab comes to the front. A middle-click on a tab still closes it, and anywhere else it does nothing. It never selects or opens the row in the tab you are in.

Dragging a tab:

- **Along the strip** reorders it as you drag. A strip with more tabs than fit scrolls when the tab is held near one of its ends. Drifting a little above or below the strip (also over the window's top edge) is still a reorder.
- **Out of the strip**, released anywhere else, gives the tab a window of its own with the tab under the cursor, kept clear of the menu bar and the Dock. The window appears when you let go. A window's only tab moves its window this way.
- **Onto another window's strip** moves it there, at the gap shown, and brings that window forward. Windows on another display are reached too (not yet tried on a real second display). Windows you cannot see (minimized, on another Space, or wholly covered) take no drop.
- A window that loses its last tab closes. A tab that is moved keeps its live panes: tables keep their rows, selection, scroll position and search, and nothing is reloaded. Only an object page's scroll position starts again at the top.

Tabs and windows on one cluster share a single connection, and with it the namespace selection, the live tables and the reconnect after a lost session. The connection closes about ten seconds after the cluster's last tab does. Connecting again from the cluster picker with other options switches the connection for all of the cluster's tabs; a tab that is merely restored or reopened joins whatever connection the cluster has.

The windows and tabs open at quit come back at the next start with their routes, history, searches and positions. Only the tab showing in each window connects; the others connect when you switch to them.

Single-letter shortcuts never fire while you are typing in a text field. The keymap lives in [`crates/kuboid/src/actions.rs`](crates/kuboid/src/actions.rs).

### Telling clusters apart

A window can hold tabs on different clusters, so every tab says which cluster it is on:

- **A colour per cluster.** Each cluster gets one of eight colours, worked out from its provider and name, so it is the same in every window and after a restart. The colour is a dot on the tab, a line under it, a chip in the tab's toolbar, and a dot in the "all tabs" menu (`…` at the end of the strip), the command palette and the dragged tab. Neighbouring tabs on one cluster share one unbroken line, so they read as a group; Group Tabs by Cluster sorts the strip that way.
- **The name next to it.** Colour is never the only sign. As soon as tabs on more than one cluster are open, in any window, every tab also shows its cluster's name (or alias) next to its title; the toolbar chip and the window title always do. Hovering a tab shows the provider, cluster, kubeconfig context where there is one, the connection state and the namespace filter.
- **Connection state.** A tab that is connecting or reconnecting shows a spinner, one that lost its cluster a crossed circle and a hollow dot, and a restored tab that has not connected yet a moon; the tooltip says the same in words.
- **Your own alias, colour and caution mark.** Cluster Settings (click the chip in the toolbar, the tab's context menu, the Cluster menu or the palette) sets a short alias, picks one of the eight colours by name, and can mark the cluster "caution", which puts a warning triangle on its tabs and a border on its chip. Kuboid never guesses which clusters are production; the mark is only ever yours. These settings are kept per cluster in `state.json`.
- **A tab on another cluster.** The arrow next to `+` (or a right-click on `+`) lists the clusters that are connected, then the recent ones, then "Choose Cluster…" for the full picker (`⌥⌘T`). The palette lists the same ("New tab on …") and the other open tabs, and finds both by cluster name or alias. A tab opened on a connected cluster joins its connection; nothing is authenticated again. `⌘T` still opens a tab on the cluster of the tab you are in.

The namespace selection belongs to the cluster; the route, history, search, sort and selection belong to the tab. Moving a tab to another window, tearing it off or restoring it at the next start keeps its cluster and its marker.

## Pod logs

Open a pod and press `4` or `l` (or click **Logs**). Every container of the pod is read at once (regular, init and ephemeral ones, also those that start later) and merged into one list by time. The full guide is [docs/logs.md](docs/logs.md); in short:

- **Container filter.** Each container has a chip showing what its stream is doing and how fast it writes. Click a chip to show or hide that container, alt-click it to show only that one; **All** and **None** do what they say. A hidden container keeps the lines already read, and its connection is closed 15 seconds later.
- **Text and level.** The filter field (`/`) shows only the lines containing the text, optionally case-sensitive or as a regular expression; **Highlight** keeps every line and marks the matches instead. **Level** hides lines below a level. A multi-line record, such as an exception with its stack trace, stays whole.
- **Pretty JSON** (`p`). A JSON line is shown as its message followed by its other fields as `key=value`, with the level in a column of its own. Turn it off to see each line as it was written. Clicking a row opens the whole record below the list, with JSON indented.
- **Follow, Pause, Tail, Previous, Wrap, Time.** Following stops when you scroll up and the list then stays on the lines you are reading; a pill counts the new ones. **Tail** sets how much history is fetched (the last 1,000 lines of each container by default), and **Previous** reads what each container wrote before its last restart.
- **Copy** the selected lines with `⌘C`, or save everything that passes the filter to a file.

| Key | Action |
|---|---|
| `4`, `l` | Open the Logs tab of a pod |
| `/` | Filter |
| `f` | Follow on or off |
| `End`, `⇧G` | Go to the newest line and follow |
| `Home`, `g` | Go to the oldest line held |
| `↑` `↓` | Move the cursor |
| `Enter` | Open or close the detail panel for the cursor's line |
| `n`, `⇧N` | Next and previous match |
| `w` | Wrap |
| `p` | Pretty JSON |
| `t` | Cycle the timestamp display |
| `⌘C` | Copy the selected lines |
| `Esc` | Close the detail panel, then drop the selection, then clear the filter |

Limits:

| Limit | Value |
|---|---|
| Lines held, all containers together | 200,000 |
| Memory held (text and index) | 64 MiB |
| Longest line kept | 64 KiB; the rest is cut and the row says so |
| Text drawn per row | 2,048 bytes; the detail panel shows the whole line |
| Record shown in the detail panel | 2,000 lines or 1 MiB |

When a limit is reached, the oldest lines of the containers that hold the most are dropped first, so a noisy container pushes out its own history, not a quiet neighbour's.

With tabs and windows: a Logs tab reads only while its app tab is the one showing. In a background tab its lines are kept and its connections close after the same 15 seconds; switching back reads on from the last line held, at the line you were reading. A tab moved to another window keeps its lines, position and open connections. Closing the tab, or leaving the Logs tab, closes them; a tab reopened with `⌘⇧T` comes back on Logs and reads the log again.

Logs are read-only like everything else, and need permission to `get` `pods/log`. The tab has only been run against the demo clusters, not against a real cluster.

## Resource metrics

When the cluster serves the resource metrics API (`metrics.k8s.io`, metrics-server), Kuboid shows live CPU and memory use:

- **Pods and nodes tables** get **CPU** and **Memory** columns: the value over a bar against the request (pods) or with the share of allocatable (nodes), coloured as it nears a limit. Click a header to sort, largest first. The columns have a fixed width, and a new answer only repaints: it does not re-sort (unless you sorted by usage), resize a column or move the scroll position.
- **Detail pages** of pods, nodes, workloads and OpenSearch clusters have a **Metrics** section: a total and a line per container, pod or node pool, each with bars against requests and limits and a sparkline. It is a normal section of the declarative pages, so your own pages can have one: `{title: Metrics, metrics: self}` or `metrics: {of: pods}` (see [docs/custom-pages.md](docs/custom-pages.md#metrics)).

Polling happens only for what is on screen: the table of the active tab, or an expanded Metrics section on the Overview tab of the active tab. Background tabs ask for nothing, and requests are shared between tabs and windows of a cluster. A cluster without the API, or a role that may not read it, costs one request: tables simply have no such columns and a page says so in one muted line. The default interval is 15 seconds (30 for all pods of a cluster), longer when the cluster answers slowly.

Details, the engine and measurements are in [docs/metrics.md](docs/metrics.md). Metrics have only been run against the demo clusters, not against a real metrics-server.

## Architecture

A Cargo workspace of four crates:

| Crate | What it is |
|---|---|
| [`kuboid-core`](crates/kuboid-core) | The UI-independent engine: cluster providers, sessions, API discovery, live tables, the row model, formatting, fuzzy matching, the overview classifier, and a mock API server. |
| [`kuboid`](crates/kuboid) | The GPUI application. |
| [`kuboid-kitt`](crates/kuboid-kitt) | Optional, Atlassian-only cluster provider (cargo feature `kitt`). |
| [`kuboid-probe`](crates/kuboid-probe) | Headless CLI that drives the engine and prints timings. |

**Why it is fast**

- **The server does the rendering.** Every list is requested as a `meta.k8s.io/v1` Table (`Accept: application/json;as=Table`), the same columns `kubectl get` prints, with `includeObject=Metadata`. A table of 20,000 pods is a few interned strings per row, not 20,000 full JSON objects, and CRDs get their `additionalPrinterColumns` for free. Full objects are only fetched for the one you open.
- **List once, then watch.** Lists arrive as a first page of 500 rows, so something is on screen quickly, then pages of 2,500, and render as they land. The watch (also as Table) starts from the list's resource version; a dropped stream resumes from the last version without re-listing, and only `410 Gone` triggers a re-list. Events are coalesced per object, so a busy cluster costs memory proportional to the number of objects, not the number of events.
- **Parse once.** Each response is decoded straight from bytes into borrowed structs, skipping everything except the handful of metadata fields needed. Cell text is interned, so the thousands of `Running` cells share one allocation.
- **Shared stores.** One live table per `(resource type, scope)` per session, shared by every view that needs it (a table, the overview, the namespace picker). A store nobody is looking at stays warm for 60 seconds, so going back is instant.
- **Local filtering.** The namespace filter, search and sort run over the in-memory model (about 2 ms for 20,000 rows), never as new API requests. If a cluster-wide list is forbidden and exactly one namespace is selected, the store transparently becomes namespace-scoped instead.
- **A calm UI thread.** Kubernetes IO runs on tokio; the UI applies at most one batch per frame per store, recomputes a view only when data, filter or sort changed, and only builds elements for rows on screen.
- **Two-request discovery.** Aggregated discovery answers "which types exist" in two requests however many CRD groups there are, with a fallback for older servers.

## Cluster providers

"Where do clusters come from and how do we authenticate" is a plugin seam: the [`ClusterProvider`](crates/kuboid-core/src/provider.rs) trait. Each provider is a tab on the welcome screen. Built in:

- **Kubeconfig**: contexts from `$KUBECONFIG` or `~/.kube/config`.
- **Demo**: the in-process fake clusters described above.

To add one, implement the trait and register it in `crates/kuboid/src/main.rs`:

```rust
#[async_trait]
impl ClusterProvider for MyProvider {
    fn id(&self) -> &'static str { "mine" }
    fn name(&self) -> &'static str { "My clusters" }
    fn description(&self) -> &'static str { "Clusters from our internal registry" }

    /// Health and offered actions (sign in, refresh, ...). Must not authenticate interactively.
    async fn status(&self) -> ProviderStatus { .. }
    /// The clusters to show. Must not authenticate interactively.
    async fn list(&self) -> Result<Vec<ClusterEntry>, ProviderError> { .. }
    /// Optional pickers shown before connecting (access level, namespace, ...).
    async fn options(&self, entry: &ClusterEntry) -> Result<Vec<ConnectOption>, ProviderError> { .. }
    /// Produce a `kube::Config`, plus an optional cleanup hook that runs when the session ends.
    async fn connect(&self, entry: &ClusterEntry, request: &ConnectRequest) -> Result<Connection, ProviderError> { .. }
    /// Run an action advertised by `status`.
    async fn run_action(&self, action_id: &str) -> Result<String, ProviderError> { .. }
}

registry.register(Arc::new(MyProvider::new(rt.clone())));
```

The rules are in the module docs: every `async fn` must be awaitable from any executor (do the work on the tokio handle you were given), never block, never prompt, and never open a browser unless the user triggered an action marked `interactive`. Use `kuboid_core::kubeconfig::harden_exec` on any config with exec plugins. [`crates/kuboid-kitt`](crates/kuboid-kitt) is a complete example, including disposable credentials that are cleaned up on disconnect.

### The KITT plugin (Atlassian-only)

`kuboid-kitt` lists and connects to KITT clusters through the `atlas kitt agent` commands. A source build includes it (`kitt` is a default cargo feature of the `kuboid` crate), and the app shows a **KITT** tab on the welcome screen only when it detects KITT on the machine: the `~/.kube/kitt` directory, or an `atlas` binary in `/opt/atlassian/bin` or on `PATH`. Everywhere else the plugin is invisible.

```sh
cargo run -p kuboid                         # KITT tab appears if KITT is installed
cargo run -p kuboid --no-default-features --features runtime-shaders   # build without the plugin
scripts/bundle-macos.sh --kitt              # bundle that includes the plugin
```

The KITT tab lists every cluster in the local KITT cache (`~/.kube/kitt/cache/clusters`), not just the context of the current shell. The **Kubeconfig** tab is separate: it shows the contexts in `$KUBECONFIG` / `~/.kube/config`, which after `atlas kitt context` is the single context of that terminal session.

It is for Atlassian staff only: it needs the internal `atlas` CLI and is of no use to anyone else. The public release artifacts are built without it: CI never passes `--kitt` when bundling, and `scripts/bundle-macos.sh` refuses to package a binary containing the provider unless `--kitt` is given, in which case the image is named `Kuboid-<version>-<arch>-kitt.dmg`.

It is read-only by policy: `read` is the only access level it ever offers or requests. There is no opt-in to anything else: `admin` and `local` (and any level containing those words) are on a hard-coded denylist, and the `KUBOID_KITT_ALLOW_LEVELS` variable that earlier builds honoured is now ignored. Its tests use synthetic fixtures and a scripted process runner; listing, connecting with `read` and cleanup were also exercised by hand through `kuboid-probe` against a real staging cluster. See [`crates/kuboid-kitt/README.md`](crates/kuboid-kitt/README.md) for how it works and the full safety policy.

## The probe

`kuboid-probe` runs the same engine without a UI: it connects, runs discovery, lists and watches tables, and reports timings, bytes and memory. Use it to benchmark a change or to diagnose a slow cluster.

```sh
cargo run --release -p kuboid-probe                                   # list the demo clusters
cargo run --release -p kuboid-probe -- --cluster demo-large --type pods --type deployments
cargo run --release -p kuboid-probe -- --cluster demo-large --all-types
cargo run --release -p kuboid-probe -- --provider kubeconfig --cluster my-context --type pods --seconds 30 --json
cargo run --release -p kuboid-probe -- --cluster demo-small --logs default/search-main-nodes-green-0 --seconds 20
```

Output of the second command on an Apple silicon laptop (abridged: `compute_view` prints one line per filter and sort, for each type):

```
cluster     Demo (large) via demo (300 namespaces · 20400 pods · 5 changes/s, server v1.35.0)
connect     16.06 ms (credentials 15.39 ms)
discovery   0.45 ms, 19 types (17 listable)
lists
  v1/pods                first page  11.08 ms  done  404.76 ms  20400 rows  9 cols  18109454 B  9 pages  peak batch 2500
  apps/v1/deployments    first page   7.53 ms  done   35.05 ms   2400 rows  8 cols   1496190 B  2 pages  peak batch 1900
watch       5.01 s: 15 server events (3.00/s) -> 18 batches, 16 row changes (3.19/s), peak batch 1, worst frame apply 0.03 ms
compute_view
  v1/pods (20400 rows)
    default order                 0.51 ms    20400 rows
    filter "db-b"                 0.64 ms      500 rows
    filter "db-b" + cells         2.24 ms      500 rows
    sort Name asc                 1.52 ms    20400 rows
    ...
memory      22800 rows held: RSS 408.0 MiB, peak RSS 408.0 MiB
            (includes the demo API server, which runs inside this process)
session     16 requests, 19629480 bytes, 16 watch events, 0 re-lists, 0 errors
```

The page counts follow from the page sizes above: 20,400 pods are one page of 500 plus eight of up to 2,500. Timings are from a single run against the in-process demo server and are not a guarantee for a real API server.

With `--logs <namespace>/<pod>` the probe follows the logs of one pod for `--seconds`, the way the Logs tab does, instead of listing tables. `--container <name>` (repeatable) limits it to some containers and `--tail N` sets the lines of history fetched per container; neither `--type`, `--all-types` nor `--object` can be combined with it. It prints counts, rates, timings and sizes (lines read, skipped and dropped, the time to each container's first line, filter and repaint timings, memory), and never a line of the log. [docs/logs.md](docs/logs.md#measuring-it) has a sample run and its numbers.

The probe only reads. Built with `--features kitt` it will only ever request the `read` access level.

## Load testing

[`tools/cluster_load/api_intense`](tools/cluster_load/api_intense) is a [kube-burner](https://github.com/kube-burner/kube-burner) job that fills a cluster you own with 5,000 namespaces' worth of deployments, configmaps, secrets and services, then patches them, to see how Kuboid behaves against a real, busy API server:

```sh
cd tools/cluster_load/api_intense
kube-burner init -c api-intensive.yml
```

Point it at a disposable cluster (kind, a sandbox), never at one you care about.

## Testing

```sh
cargo test --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all --check
scripts/test-bundle-macos.sh       # macOS only; packages fake binaries, compiles nothing
```

The tests are hermetic. The engine is tested end to end against the mock API server on `127.0.0.1` (pagination, watch resume, `410` re-lists, forbidden lists, churn at scale), and the KITT provider against synthetic fixtures and a scripted process runner. Nothing contacts a real cluster, reads `~/.kube` or runs `atlas`.

CI (`.github/workflows/build.yml`) runs the above on macOS for both architectures and builds the `.dmg`, and runs the engine crates' checks and tests on Linux; pushing to the `release` branch (`publish.yml`) drafts a GitHub release with the two macOS images attached.

What has and has not been verified:

- Verified locally on macOS (Apple silicon): the test suite, the app and the probe against the demo clusters, and ad-hoc signed `.app` / `.dmg` packaging.
- Not verified: any real cluster (kubeconfig or KITT), the Intel build, the GitHub workflows themselves (they have not run since the rewrite), Developer ID signing and notarisation, and anything on Linux or Windows.

## Screenshots

To be updated: the images under [`readme/`](readme) show the previous, web-based version of the app.

## License

&copy; 2025 Jackson Rakena, MIT License

Please go support [k9s](https://k9scli.io/) — genuinely one of the best tools ever made in the Kubernetes world.
