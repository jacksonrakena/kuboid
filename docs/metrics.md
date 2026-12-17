# Resource metrics

Kuboid reads the CPU and memory use of pods and nodes from the cluster's resource metrics API (`metrics.k8s.io/v1beta1`, served by metrics-server). This page describes what the app shows, then the engine: `kuboid_core::metrics`, the mock endpoint and the probe.

- [In the app](#in-the-app)
  - [Tables](#tables)
  - [Detail pages](#detail-pages)
  - [What a section says when it has no numbers](#what-a-section-says-when-it-has-no-numbers)
  - [When the cluster is asked](#when-the-cluster-is-asked)
  - [Settings and diagnostics](#settings-and-diagnostics)
  - [How the app is built](#how-the-app-is-built)
- [Engine](#engine)
  - [Source](#source)
  - [Demands and subscriptions](#demands-and-subscriptions)
  - [States](#states)
  - [Timing](#timing)
  - [History](#history)
  - [Requests and limits](#requests-and-limits)
  - [Pages](#pages)
  - [Sorting a table by usage](#sorting-a-table-by-usage)
- [The demo clusters](#the-demo-clusters)
- [Measuring it](#measuring-it)
- [Not verified](#not-verified)

## In the app

Metrics are read-only and need no setup: when the cluster serves `metrics.k8s.io` and you may read it, the numbers appear. When it does not, or you may not, nothing else changes.

### Tables

The pods and nodes tables get two columns, **CPU** and **Memory**, placed before **Age**. No other table has them.

- A pod's cell shows its usage (`125m`, `1.2Gi`) over a thin bar: usage against the pod's request, or against its limit when it has no request. A node's cell shows usage and the share of allocatable (`2.1 / 38%`).
- The bar and the value turn amber and red as memory nears its limit (75% and 90%), CPU reaches 90% of its limit, or a node passes 75% and 90% of allocatable.
- A pod or node without a sample shows a muted dash. Hovering a cell shows the value, the request and the limit (or allocatable) with percentages, and how old the sample is.
- Click the header to sort: the first click puts the largest first, the second the smallest, the third goes back to the default order. Rows without a sample come last either way. The sort is remembered per type like any other.
- The columns appear with the first answer. They stay, dimmed, while answers are late or failing, and go away only when the cluster does not serve metrics or refuses every request. Nothing is shown in their place.
- With at most 8 namespaces selected, the pods table asks per namespace, so a role that may read pod metrics only in some namespaces still gets them there. With more, or none, it asks for all pods at once.

The columns are built not to disturb the table:

- They have a fixed width (96 px for pods, 120 px for nodes) and are never fitted to their content, so a poll cannot move a column. You can still drag them; double-clicking the divider returns to the fixed width.
- A new answer repaints the visible rows and does nothing else: the row order, the selection and the scroll position are untouched. Only while the table is sorted by CPU or Memory is the view recomputed, once per answer, and the selected object stays selected.
- The columns arriving or leaving rebuilds the column list without re-fitting the other columns.
- Requests and limits are not part of a table row. For pods they are read for the rows on screen once scrolling has rested for 200 ms (one small request per pod, rate-limited and cached by the engine for 10 minutes); for nodes the app reads allocatable for the visible nodes, 8 at a time, and keeps it 10 minutes. Until they arrive a cell shows the value without a bar.

### Detail pages

The built-in pages of pods, nodes, Deployments, StatefulSets, DaemonSets, ReplicaSets, Jobs and OpenSearch clusters, and the generic page of any object that owns pods, have a **Metrics** section. It is an ordinary page section (collapsible, listed in the section rail) declared in YAML; see [custom-pages.md](custom-pages.md#metrics) to add one to your own pages.

- **Pod**: a total, then a line per running container.
- **Node**: one line, measured against allocatable.
- **Workload**: a total over its pods ("7 of 8 pods" when some report nothing), then a line per pod, up to the section's `limit`; the rest are counted in the total and a last line says how many they are.
- **OpenSearch cluster**: a total, then a line per node pool.

Every line shows CPU and memory: the value, a bar scaled to the largest of usage, request and limit with ticks at the request and the limit, the request and limit as text (`req 500m · lim 1`), and a sparkline of the last samples (up to 60, kept only for lines that are on screen). A line is measured against requests and limits only when they are known for all of its pods. Lines that name a pod or a node pool link to it.

### What a section says when it has no numbers

One muted line, and the rest of the page is unaffected:

| State | Text |
|---|---|
| The cluster has no metrics API | This cluster does not serve metrics (metrics.k8s.io). |
| Reading is refused (403) | You are not allowed to read metrics here. |
| First answer not in yet | Loading metrics… |
| The request fails | Metrics are unavailable: *reason*. Retrying. |
| Answered, nothing to show | No metrics reported yet. |
| The page definition cannot be evaluated | the definition's problem |

When answers stop arriving, the last values stay, dimmed, with "as of 2m ago". None of these states raises a banner, a toast or an error badge. The one exception is a 401: an expired login is reported like any other expired login, because the whole session needs it fixed.

### When the cluster is asked

Nothing is polled unless something on screen needs it:

- A pods or nodes table polls while it is the route of the active tab of its window. A tab in the background, a table behind another route, and a table of any other type ask for nothing.
- A page polls while its tab is active, the object's **Overview** tab is showing and its Metrics section is expanded. Collapsing the section, switching to YAML, Events or Logs, or leaving the page stops it. (A section that is expanded but scrolled out of view still counts.)
- After the last user of a request went away, the engine keeps polling for 10 seconds, so going back and forth does not start over; then it stops. The last answer is kept 5 minutes and shown dimmed until a fresh one replaces it.
- Two panes that need the same request share it: there is one poll per cluster for "all pods", however many tabs and windows show the pods table.
- A refused or missing API is not asked again until discovery is refreshed (`⌘R`).

The intervals are in [Timing](#timing): 15 seconds, 30 for all pods of a cluster, longer when the cluster answers slowly.

### Settings and diagnostics

| | |
|---|---|
| `KUBOID_METRICS_INTERVAL_MS` | The poll interval in milliseconds (at least 100). Every other duration (the all-pods interval, the linger, how long answers are kept) is scaled with it. For tests and the self-test, which needs 1000. |
| Debug HUD | A **Metrics** line (requests, bytes, pods, containers and nodes held, series, budgets) and one line per request being polled with its state, interval, subscribers and last timings. |

The self-test (`KUBOID_SELFTEST=1 KUBOID_DEMO=demo-small KUBOID_METRICS_INTERVAL_MS=1000`) has metrics steps in `crates/kuboid/src/selftest_metrics.rs`: the columns appear; polls change values without a recompute or a width change; sorting by CPU; the nodes table; a pod, an OpenSearch cluster and a Deployment page; a forbidden namespace; a background tab stops polling. On `demo-churn`, which has no metrics API: no columns, the one-line note, and no request at all. Without the variable the steps are skipped.

### How the app is built

`crates/kuboid/src/metrics.rs` holds everything shared:

- `MetricsHub`, one per cluster session (`ClusterSession::metrics()`): the engine's store and the cache of node allocatable.
- `MetricsLease`: a pane's subscription. Dropping it is the unsubscribe; `set_paused` is what a background tab does. Its callback runs at most once a frame and only for changes to the demands the pane named.
- `TableMetrics`: the answers a table paints and sorts from, swapped when the lease reports a change. `Meter` is a cell's text, bar fraction and tone.
- `Phase` and `phase_text`: the states above. `usage_bar` and `sparkline` are the two drawn elements.

The table's part is in `table_view.rs` (the lease, the scroll watch) and `table_view_delegate.rs` (the virtual columns `@cpu` and `@memory`, `SortBy::Metric`); the page's in `detail.rs` (the lease follows what is visible) and `detail_page.rs` (the section's blocks). A poll never rebuilds a page: the page holds no numbers, and drawing reads them from the store.

Not done: opening a workload's pods in a table narrowed to that workload (table panes take no label selector), and pausing when the whole app is in the background (the active tab of each window keeps polling).

## Engine

### Source

The API has no watch and no Table form, so usage is polled as plain JSON and kept apart from the row model: a poll never touches a `TableModel`, its generation or its columns.

```
GET /apis/metrics.k8s.io/v1beta1/pods                       every pod
GET /apis/metrics.k8s.io/v1beta1/namespaces/{ns}/pods       one namespace
GET /apis/metrics.k8s.io/v1beta1/namespaces/{ns}/pods/{n}   one pod (404: no sample for it)
GET /apis/metrics.k8s.io/v1beta1/nodes[/{n}]                every node, or one
    ?labelSelector=...                                      on the pod lists
```

`limit` is never sent. The answer carries no pod uid, so a sample is joined to a row by `(namespace, name)`. CPU is kept in nanocores and memory in bytes (`Usage`); `metrics::quantity` is the one quantity parser of the engine (`parse_cpu`, `parse_memory`, `format_cpu`, `format_memory`).

Whether the cluster serves the API is read from discovery, with no extra request: `Session::discover()` records on the session's store whether the group lists `pods` and `nodes` (`MetricsStore::availability()`).

### Demands and subscriptions

`Session::metrics()` returns the session's `MetricsStore` (one per session, cheap to clone). A pane says what it needs with `MetricsDemand`s and holds them through a `MetricsSubscription`:

| Demand | Request |
|---|---|
| `AllPods` | every pod of the cluster |
| `NamespacePods(ns)` | the pods of one namespace |
| `SelectedPods { namespace, label_selector }` | the pods a label selector matches |
| `Pod(PodKey)` | one pod |
| `AllNodes`, `Node(name)` | every node, one node |

Each distinct demand is one request per interval, however many subscriptions hold it. A narrow demand is never folded into a wide one. Nothing is requested while nobody subscribes: the poller is one session task that starts with the first subscription, sleeps while there is nothing to do, and ends with `Session::close()`.

```rust
let store = session.metrics();
let mut sub = store.subscribe(vec![MetricsDemand::AllPods, MetricsDemand::AllNodes]);
while sub.changed().await {                      // false once the session is closed
    if let Some(pods) = store.pods(&MetricsDemand::AllPods) {
        let sample = pods.get("team-a", "api-7c9");   // Option<&PodSample>
    }
}
```

`set_paused(true)` takes a subscription out of the count without forgetting what it asked for; the app pauses the subscription of a tab in the background. Dropping the subscription unsubscribes.

### States

`MetricsStore::state(&demand)` is per demand, because a role may read one namespace and not the cluster, or pods and not nodes.

| State | Meaning | Polling |
|---|---|---|
| `Unknown` | Discovery has not answered yet. | none |
| `Unsupported` | The group is not in discovery, or the collection answered 404. | none until `refresh()` |
| `Forbidden` | 403 for this demand. | none until `refresh()` |
| `Loading` | Served; the first answer is pending. | in flight |
| `Ready { at, window_ms }` | The last poll succeeded. | on the interval |
| `Stale { at, error }` | There are values, but the last poll failed, or nobody has asked for longer than 2.5 intervals. The values are still served. | backoff |
| `Error(ApiError)` | No values, and the last poll failed (503, network, timeout, decode). | backoff |

A 404 for one pod or node while the API is served means "no sample for this object": the demand is `Ready` and holds no value. `MetricsStore::refresh()` forgets `Forbidden`, `Unsupported` and `Error` and asks again; call it after discovery was refreshed. `was_ready(&demand)` says whether a demand had an answer at any time in this session.

### Timing

| | Default |
|---|---|
| Interval of every demand but `AllPods` | 15 s |
| Interval of `AllPods` | 30 s |
| Adaptive interval | at least 10 times the last request-plus-decode time, at most 120 s |
| Failures | the interval doubling up to 120 s, with jitter |
| Linger after the last subscriber left or paused | 10 s |
| Last answer kept without a subscriber | 5 minutes (served as `Stale`) |
| One request may take | 20 s |

A demand is polled at once on subscribe when it has no answer or its answer is older than its interval. The request deadline exists because the session's HTTP client retries a 503 by itself for up to a minute; an unavailable metrics API is reported as an `Error` of kind `Timeout` after the deadline instead.

`MetricsStore::set_intervals(MetricsIntervals::scaled_to(narrow))` scales every duration to a shorter narrow interval, for tests and the self-test.

### History

The store keeps a ring of the last 60 samples (`HISTORY_LEN`) only for series a subscription names with `set_series`, never for every pod. A series is a `SeriesId` chosen by the caller and its `Members` (a node, a pod, one container, or a set of pods that is summed). Because the ring is keyed by the id, a workload's total keeps its history while its pods are replaced. A sample whose timestamp equals the previous one is not appended. A ring is kept 5 minutes after the last subscription naming it left; at most 512 rings exist (`MAX_SERIES`).

### Requests and limits

A `Budget` is the four optional numbers a usage is measured against. `pod_budget(spec)` sums the containers and the sidecars (init containers with `restartPolicy: Always`); one-shot init containers are ignored. `node_budget(node)` reads allocatable and capacity. `fraction` gives usage against the request, else the limit; `tone` and `node_tone` say when a value is worth colouring (memory at 75% and 90% of its limit, CPU at 90% of its limit, a node at 75% and 90% of allocatable).

Table rows carry no pod spec, so the store has a pod-spec cache:

- `want_budgets(&[PodKey])` asks for the specs of the rows on screen: one GET per pod, 8 at a time, at most 64 a second, deduplicated; at most 512 wait, the newest first.
- `want_selected_budgets(namespace, selector)` asks with one list for the pods of a selector, at most 200 (`MAX_ROLLUP_BUDGETS`); a larger selection gets no budgets and `selected_budgets_skipped` says so.
- An entry lives 10 minutes; at most 5,000 are held (`MAX_BUDGETS`). Only names and resources are kept.
- `budget(&PodKey)` and `budget_sum(&[PodKey])` read the cache. A new entry wakes every subscription.

### Pages

A page section with `metrics:` (see [custom-pages.md](custom-pages.md#metrics)) evaluates to `SectionBody::Metrics(MetricsBlock)`: the demands to subscribe to and, per line, a series id, a label, the members and where the budget comes from. It holds no numbers, so a poll does not change the page. When drawing, `metrics::resolve(line, store, &block.demands)` returns a `LineView` with the usage, the budget, how many members report and the sample time. `metrics::request_budgets(block, store)` asks for the pod specs a block's budgets need; call it after a page was rebuilt.

### Sorting a table by usage

`TableModel::compute_view_by(spec, key, descending)` applies the spec's filter and base order and then sorts stably by a key from outside the model. Rows without a key come last in both directions.

## The demo clusters

The mock API server serves the endpoint (`crates/kuboid-core/src/mock/metrics.rs`). Nothing is stored: a container's usage is a function of the cluster's seed, the pod, the container and the 15-second bucket of the request, so two requests in one bucket agree and successive buckets differ. Most containers idle below their request, some run above their CPU request and a few sit near their memory limit. A pod has no sample when it is not Running, is younger than 30 seconds, or is one of a fixed 2%. Node usage is its own function, between 20% and 85% of allocatable; it is not the sum of the node's pods.

| | |
|---|---|
| `demo-small`, `demo-large` | serve metrics |
| `demo-churn` | does not have the API (`MockMetrics::Absent`) |
| namespace `kube-public` | namespaced metrics requests answer 403 (`METRICS_FORBIDDEN_NAMESPACE`) |
| `watch=true` | 405: the API lists `get` and `list` only |

`MockConfig::metrics` (and `MockCluster::set_metrics` at run time) chooses `Served`, `Absent`, `Forbidden`, `ForbiddenClusterWide` (namespaced requests work) or `Unavailable` (503). `MockCluster::metrics_requests()` counts the requests of one cluster and `mock::metrics_activity()` those of the process. `MockCluster::advance_metrics(seconds)` moves the endpoint's clock so a test can step to the next bucket.

## Measuring it

```
kuboid-probe --cluster demo-large --metrics [--metrics-namespace <ns>] [--seconds N] [--json]
```

The probe lists the pods table once, subscribes to all pods (or one namespace) and all nodes at the app's own intervals, and prints states, counts, sizes and timings only: per demand the bytes, request and decode time of the last poll and the share of wall time polling takes; pods, containers and nodes held; the time to look up every table row; the time of `compute_view_by` sorted by CPU; RSS. `--metrics` cannot be combined with `--type`, `--all-types`, `--object` or `--logs`.

Measured on `demo-large` (20,400 pods, 200 nodes; an optimised build, the mock server in the same process, one run on an Apple silicon laptop):

| | All pods | All nodes |
|---|---|---|
| Answer | 7.1 MB, 15,089 pods with a sample | 104 KB, 200 nodes |
| Request | 106 ms | 2.5 ms |
| Decode | 9.2 ms | 0.3 ms |
| Interval | 30 s | 15 s |
| Share of wall time | 0.38% | 0.02% |

Looking up all 20,480 table rows took 3.3 ms and sorting them by CPU 3.4 ms. Process RSS grew by about 61 MiB over the run, which includes the mock server building the answers. `cargo test -p kuboid-core --release --features mock --test metrics_throughput -- --nocapture` prints the same for one poll.

## Not verified

Nothing here has been run against a real metrics-server. The app's part was built without launching the app: its unit tests pass, but the self-test's metrics steps and the look of the cells, bars and sparklines have not been seen running. Taken from memory, not checked: that the pod lists honour `labelSelector`, that answers are not paginated, that a pod without a sample answers 404, and the size of real answers (the mock's are uncompressed and carry the pods' labels). What the load is on a real metrics-server or aggregator is unknown. The first run on a real cluster should be the probe with `--metrics`.
