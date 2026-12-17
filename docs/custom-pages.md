# Add a page for your CRD

When you open an object, Kuboid shows a page built for its kind: a header with status badges, sections of fields and tables, and the live status of the resources that belong to it. Pods, Deployments and the other common kinds have pages built in. So do the OpenSearch operator's kinds. Every other kind gets a generic page.

You can add a page for any kind, including your own CRDs, by writing a YAML file. No Rust and no rebuild are needed. The built-in OpenSearchCluster page is written in exactly this format, and this guide uses it as the worked example.

- [Quick start](#quick-start)
- [Worked example: OpenSearchCluster](#worked-example-opensearchcluster)
- [Format reference](#format-reference)
- [Related resources](#related-resources)
- [What you get without writing anything](#what-you-get-without-writing-anything)
- [Errors and limits](#errors-and-limits)
- [What the format cannot do](#what-the-format-cannot-do)

## Quick start

1. Create the pages directory:

   | Platform | Directory |
   |---|---|
   | macOS | `~/Library/Application Support/Kuboid/pages` |
   | Linux | `$XDG_CONFIG_HOME/kuboid/pages` (default `~/.config/kuboid/pages`) |
   | Windows | `%APPDATA%\Kuboid\pages` |

   Set `KUBOID_PAGES_DIR` to use a different directory.

2. Save a definition there as `*.yaml` or `*.yml`. This one is for cert-manager's `Certificate`:

   ```yaml
   match:
     group: cert-manager.io
     kind: Certificate

   header:
     stats:
       - {label: Expires, value: "{.status.notAfter}", as: age}

   related:
     requests:
       title: Certificate requests
       kind: CertificateRequest
       group: cert-manager.io
       owned: true

   sections:
     - title: Certificate
       fields:
         - {label: Common name, value: "{.spec.commonName}"}
         - {label: DNS names, value: "{.spec.dnsNames}", as: list}
         - {label: Secret, value: "{.spec.secretName}", link: {kind: Secret}}
         - {label: Issuer, value: "{.spec.issuerRef.name}", link: {kind: "{.spec.issuerRef.kind|Issuer}", group: cert-manager.io}}
         - {label: Renews, value: "{.status.renewalTime}", as: age}
         - {label: Expires, value: "{.status.notAfter}", as: age}
     - {related: requests}
   ```

3. Open a Certificate. Kuboid picks the file up the next time a page is opened, without a restart. Edits to the file are picked up the same way.

The page also gets a Metadata section, the object's owners, a Conditions section and Ready/phase badges, because `defaults` is on unless you turn it off.

A file may hold several definitions separated by `---` lines. A definition of yours wins over a built-in page for the same kind.

## Worked example: OpenSearchCluster

The full definition is [`crates/kuboid-core/src/pages/kinds/opensearch/opensearchcluster.yaml`](../crates/kuboid-core/src/pages/kinds/opensearch/opensearchcluster.yaml). The pieces below are taken from it.

### Which objects the page is for

```yaml
match:
  group: opensearch.opster.io
  kind: OpenSearchCluster
```

### The header

Badges sit beside the object's name. A badge is shown when its text has a value and its `when` / `unless` conditions hold. `tones` colours it by value.

```yaml
header:
  badges:
    - text: "{.status.health}"
      tones: {green: good, yellow: warn, red: bad}
      tooltip: Cluster health reported by OpenSearch
    - {text: Error, tone: bad, when: .status.error, tooltip: "{.status.reason}"}
    - {text: Initializing, tone: info, unless: .status.initialized}
  stats:
    - {label: Version, value: "{.status.version}"}
    - {label: Nodes, value: "{.status.availableNodes}"}
```

Related lists add their own roll-ups after the stats, such as "Pods 5/6 ready".

### The resources that belong to the cluster

The operator labels pods and volume claims with the cluster's name, and sets an ownerReference on the StatefulSets, services, ConfigMap and jobs it creates. The page declares both kinds of lookup:

```yaml
related:
  pods:
    kind: Pod
    selector:
      labels:
        opster.io/opensearch-cluster: "{.metadata.name}"
    labels: [opster.io/opensearch-nodepool]
    group_by: opster.io/opensearch-nodepool
    columns: [Ready, Status, Restarts, Node]
    want: "{.spec.nodePools[*].replicas}"
  statefulsets:
    kind: StatefulSet
    group: apps
    owned: true
    labels: [opster.io/opensearch-nodepool]
```

- `selector.labels` becomes a label selector sent to the API server, so only the cluster's pods are fetched and watched.
- `owned: true` finds objects whose ownerReferences name this object.
- `labels` captures a label of each related object. Here it is the node pool, used to group the pod list and to join pods to pools in a table.
- `want` is how many are expected. With it the header reads "5/6 ready" while a pod is missing altogether, instead of "5/5 ready".

A related list is shown by a section that names it:

```yaml
sections:
  - {related: pods}
  - {related: statefulsets}
  - {related: pvcs, collapsed: true}
  - {related: budgets, hide_empty: true}
```

Each row shows the object's status with a colour and opens that object when clicked. The lists stay live while the page is open.

### Fields

```yaml
  - title: Cluster
    fields:
      - {label: Health, value: "{.status.health}", tones: {green: good, yellow: warn, red: bad}, keep: true}
      - {label: Version, value: "{.status.version}", as: mono}
      - {label: Service, value: "{.spec.general.serviceName}", link: {kind: Service}}
      - {label: Plugins, value: "{.spec.general.pluginsList}", as: list}
      - {label: Updates blocked, value: "{.spec.general.blockUpdates}", as: bool, tones: {"true": warn}}
```

A field whose value is missing is hidden. `keep: true` shows "-" instead. `link` turns the value into a link to the object of that name.

### A table over an array, joined with live data

The node pools table has one row per entry of `spec.nodePools`. Plain columns read the row. `join` columns look at a related list and pick the rows whose captured label equals a value of the table row:

```yaml
  - title: Node pools
    table:
      rows: .spec.nodePools
      empty: No node pools
      columns:
        - {title: Pool, value: "{.component}", as: mono}
        - {title: Roles, value: "{.roles}", as: list}
        - title: Pods
          join: {related: pods, label: opster.io/opensearch-nodepool, equals: "{.component}", show: ready, want: "{.replicas}"}
        - title: StatefulSet
          join: {related: statefulsets, label: opster.io/opensearch-nodepool, equals: "{.component}", show: links}
```

The result is a row like `nodes | data, ingest | 2/3 | search-main-nodes-green`, where the pod count is live and the StatefulSet is a link with a status dot.

### Progress, messages and conditional sections

```yaml
  - title: Problem
    when: .status.error
    message:
      tone: bad
      title: The operator reports an error
      detail: "{.status.reason|No reason given} (retries: {.status.retryCount|0})"

  - title: Nodes
    when: .status
    progress:
      - {label: Nodes in the cluster, have: "{.status.availableNodes|0}", want: "{.spec.nodePools[*].replicas}"}
```

### Linking back to a parent by name

The operator's other kinds (OpensearchUser, OpensearchRole and so on) name their cluster in `spec.opensearchCluster.name`. Their pages look the cluster up by name and show its health. See [`opensearchuser.yaml`](../crates/kuboid-core/src/pages/kinds/opensearch/opensearchuser.yaml):

```yaml
related:
  cluster:
    title: OpenSearch cluster
    kind: OpenSearchCluster
    group: opensearch.opster.io
    names: "{.spec.opensearchCluster.name}"
    columns: [health, nodes, version]
```

## Format reference

Unknown keys are errors, so a misspelled key is reported instead of being ignored.

### Top level

| Key | Meaning |
|---|---|
| `match` | Required. `group` (omit for the core group), `kind` (one kind or a list), optional `version`. Kind matching ignores case. A definition that names a version wins over one that does not. |
| `header` | `badges` (list of badges) and `stats` (list of fields). |
| `related` | Map of id to related query. See [Related resources](#related-resources). |
| `sections` | The sections, top to bottom. |
| `defaults` | Default `true`. Adds the Metadata section, the owners with their status, a Conditions section when `.status.conditions` exists and no section declares one, and phase / Ready badges when `header.badges` is empty. |

### Paths

A path selects a value in the object.

| Path | Selects |
|---|---|
| `.spec.replicas` | A field. |
| `.spec.containers[0]`, `.items[-1]` | An element by index. Negative counts from the end. |
| `.spec.nodePools[*].replicas` | Every element. The result is always a list. |
| `.status.conditions[type=Ready].status` | The first element whose field equals the value. |
| `.metadata.labels."app.kubernetes.io/name"` | A key that needs quoting. |
| `.` | The current value (useful in a table over a list of strings). |
| `$.metadata.name` | Starts at the object. Use it inside a table row, where plain paths start at the row. |

A path never fails. A missing key or a type mismatch selects nothing.

### Conditions

`when` and `unless` decide whether a badge, field, stat, bar, section or related query is used. Each takes a condition, a list of conditions that must all hold, or `{any: [...]}` where one is enough.

| Condition | Holds when |
|---|---|
| `.status.error` | The value is anything except nothing, `null`, `false`, `0`, `""`, `[]` and `{}`. |
| `.spec.dataStream exists` | The key is there, whatever its value (`{}` and `false` included). |
| `.status.state == ERROR` | The value equals the text. Also `!=`. Numbers compare as numbers, everything else as text. A missing value equals nothing. |
| `.spec.general.version != .status.version` | The right side may be another path (it starts with `.` or `$`). Quote text that starts that way: `.spec.path == "./data"`. |
| `.status.failed > 0` | `>`, `>=`, `<` and `<=` compare numbers. |

```yaml
when: .status.initialized
unless: .status.stable
when: [.spec.tls, '.spec.tls.enable != false']
when: {any: [.spec.template, .spec.replicas exists]}
```

With `[*]` in the path, one matching element is enough.

### Templates

Every `value`, `text`, `title`, `tooltip` and similar key is a template: text with `{path}` placeholders.

- `"{.status.version}"`: a template that is exactly one placeholder keeps the JSON type, so numbers stay numbers and lists stay lists.
- `"{.status.observedGeneration} observed of {.metadata.generation}"`: any other template produces text.
- `"{.status.reason|No reason given}"`: text after `|` is used when the value is missing.
- `"{.spec.policyId|.metadata.name}"`: an alternative that starts with `.` or `$` is another path, tried in order. A literal default may follow as the last one: `"{.spec.a|.spec.b|none}"`.
- `null` and `""` count as missing. A missing placeholder without a default makes the whole template missing, which hides the field or badge.
- Write `{{` and `}}` for literal braces.
- There are no functions, operators or conditionals.

### Tones

`good`, `warn`, `bad`, `info` and `neutral`. Use good for healthy or done, warn for degraded or waiting, bad for failing, info for in progress, and neutral for plain facts.

A `tones` map picks the tone by value:

```yaml
tones: {Running: good, Failed: bad, ">0": warn, "*": info}
```

An exact key is tried first, ignoring case. Then the numeric keys `">N"`, `">=N"`, `"<N"` and `"<=N"` are tried, and the worst matching tone wins. Then `"*"`. Otherwise the tone is neutral.

On a value shown `as: age`, the numeric keys compare how far away the time is: positive for a time in the future, negative once it has passed. Bounds may carry a unit (`s`, `m`, `h`, `d`, `w`, `y`):

```yaml
- {label: CA expires, value: "{.status.generatorCAExpiry}", as: age, tones: {"<30d": warn, "<0s": bad}}
```

### Badges

| Key | Meaning |
|---|---|
| `text` | Required template. The badge is hidden when it is missing. |
| `tone` | A fixed tone. |
| `tones` | Tone by value. |
| `on` | Template the `tones` are keyed on. Default: `text`. |
| `map` | Text by value: `{"true": Enabled, "false": Disabled, "*": Unknown}`. Keys ignore case; `"*"` is anything else. The tones still see the original value. |
| `when`, `unless` | [Conditions](#conditions). |
| `tooltip` | Template. |

### Fields and stats

| Key | Meaning |
|---|---|
| `label` | Required. |
| `value` | Required template. |
| `as` | How to show the value. See the table below. Default `text`. |
| `tones` | Tone by value. Makes the field a badge (a time `as: age` gets a coloured dot instead). |
| `map` | Text by value, as for badges. |
| `link` | Makes the value a link to the object of that name. See below. A list value becomes a list of links. |
| `when`, `unless` | [Conditions](#conditions). |
| `keep` | Show "-" instead of hiding the field when the value is missing. |

A stat in the header takes the same keys. A stat with a `link` opens that object when clicked and takes the colour of its live status when the page also looks the object up (a `names` query).

| `link` key | Meaning |
|---|---|
| `kind` | Required template. |
| `group` | Template. Omit for the core group. |
| `api_version` | Template, instead of `group`, for references that carry one (`"{.spec.scaleTargetRef.apiVersion}"`). When the object has none, the kind is looked up in any group. |
| `namespace` | Template. Default, also when the template is missing: the object's namespace. Ignored for cluster-scoped kinds. |
| `prefix` | Template: muted text before the name, usually the kind (`"{.spec.scaleTargetRef.kind}"`). |

| `as` | Shows |
|---|---|
| `text` | The value as text. Lists are joined with commas. |
| `mono` | The same in a monospace font. Use it for names, images and ids. |
| `badge` | A badge whose tone is guessed from the text (`Running`, `Failed`, `green`, `3/3`, `True`). |
| `age` | A time as an age ("3d"), or as "in 9y" for a time in the future. The time is an RFC 3339 timestamp or a unix time in seconds or milliseconds. |
| `duration` | A number of seconds as a duration (`300` becomes "5m"). |
| `bool` | Yes or No. |
| `bytes` | A number of bytes as `1.5 GiB`. |
| `count` | The number of elements of a list or map. |
| `list` | A list, one chip per element (at most 20). |
| `pairs` | A map as `key=value` chips. |
| `keys` | The keys of a map as chips. |
| `json` | Compact JSON, cut at 400 characters. |

### Sections

| Key | Meaning |
|---|---|
| `title` | Required, except for `related` sections, which default to the query's title. |
| `id` | Default: the related id, else a slug of the title (`Node pools` becomes `node-pools`). Ids must be unique on the page. |
| `when`, `unless` | [Conditions](#conditions). |
| `collapsed` | Start collapsed. |
| `hide_empty` | For `related` sections: hide when the query found nothing or could not be made. A list that is narrowed with `match`, or is `optional`, also stays hidden while it loads. For `metrics: {of: ...}` sections: hide while the query lists no pods. |

Each section has exactly one body:

| Body | Content |
|---|---|
| `fields: [...]` | Label and value rows. The section is hidden when every field is. |
| `badges: [...]` | A row of badges. |
| `progress: [{label, have, want, when, unless}]` | Bars. `have` and `want` are templates that produce a number. A list of numbers is summed. |
| `message: {tone, title, detail}` | A coloured notice. Instead of `tone`, `tones` with `on` picks the tone by value: `{tones: {ERROR: bad, "*": info}, on: "{.status.state}", ...}`. |
| `conditions: <path>` | A Kubernetes conditions array. |
| `table: {rows, columns, empty}` | See below. |
| `related: <id>` | The list of a related query. |
| `metrics: self` or `metrics: {of: <id>}` | Live CPU and memory. See [Metrics](#metrics). |
| `builtin: <name>` | `metadata`, `owners`, `printer_columns`, `spec_scalars`, `status_scalars` or `children`. See [What you get without writing anything](#what-you-get-without-writing-anything). |

### Tables

| Key | Meaning |
|---|---|
| `rows` | Required path to an array. Each element is a row. |
| `columns` | Required, at least one. |
| `empty` | Text for zero rows. Without it, an empty table hides its section. |

A column has a `title` and exactly one of `value` and `join`.

| Column key | Meaning |
|---|---|
| `value` | Template, evaluated on the row. `$` reaches the object. |
| `as`, `tones`, `map`, `link` | As for fields. |
| `flex` | Take the remaining width. At most one column per table. Other columns are as wide as their longest cell. |
| `join` | A cell computed from a related list. |

| `join` key | Meaning |
|---|---|
| `related` | Required. Id of the related query. |
| `label` | Match on this label of the related objects. It must be listed in the query's `labels`. |
| `name: true` | Match on the related object's name instead. Give exactly one of `label` and `name`. |
| `equals` | Required template, evaluated on the row: the value the label or name must equal. |
| `show` | `ready` (default, "2/3" with a bar), `count`, `status` (the worst status among the matches) or `links` (the matches as links with a status dot). |
| `want` | Template, evaluated on the row: the expected number for `ready`. |

### Metrics

A `metrics` section shows live CPU and memory use from the cluster's resource metrics API (`metrics.k8s.io`, served by metrics-server). The definition says whose usage to show. The numbers arrive on their own, are refreshed every 15 seconds while the page is on screen, and are compared with requests and limits (allocatable for a node). On a cluster without the API the section says that metrics are not available; nothing else on the page changes.

```yaml
sections:
  # On a page for pods or nodes: the object itself. A pod gets a total and a line per container.
  - {title: Metrics, metrics: self}

  # On any page: the pods of a related query, summed, with a line per pod.
  - {title: Metrics, metrics: {of: pods}}

  # The same, with a line per value of a label instead of per pod.
  - title: Metrics
    metrics: {of: pods, group_by: opster.io/opensearch-nodepool}
```

| `metrics` key | Meaning |
|---|---|
| `of` | Required. Id of a related query whose `kind` is Pod. |
| `group_by` | A label listed in the query's `labels`: one line per value, pods without the label last as "(none)". Default: the query's own `group_by`; without either, one line per pod. |
| `limit` | Most pod lines listed. Default 20, at most 50. The total still covers every pod the query lists. |

A section is drawn as a total line (when there is more than one line) and one line per container, pod or group: the label (a link for a pod or a group), then for CPU and for memory the value, a bar against the request and limit, the request and limit as text and a sparkline of the last samples. While there are no numbers the section is one muted line saying why ("This cluster does not serve metrics (metrics.k8s.io).", "You are not allowed to read metrics here.", "Loading metrics…"); it never raises an error. The cluster is asked only while the section is expanded on the Overview tab of the tab you are looking at. [metrics.md](metrics.md#in-the-app) has the details.

`metrics: self` is only for pages whose `match` is the core kind Pod or Node. One-shot init containers have no line: they are not running, so nothing reports them. Sidecars (init containers with `restartPolicy: Always`) do.

The total covers every pod the related query finds, whatever the `limit`s. Requests and limits are read from the pods' specs, for at most 200 pods of a section; a larger section shows usage alone. When the query narrows by label selector alone, the metrics request carries the same selector. Otherwise the namespace's pod metrics are fetched once, shared with every other page and table that shows them, and the page picks its pods out.

## Related resources

A related query says which other objects belong to the one being shown. Kuboid keeps each list live while the page is open, and pages that ask for the same list share it. The namespace filter of the app does not apply to them.

The id of a query is the key it is declared under. It cannot be empty or contain `/`, and `owners`, `self` and `children` are reserved for the page's own lookups (`owners` may be used by the one entry that says `owners: true`).

| Key | Meaning |
|---|---|
| `kind` | Template. Required unless `owners`. |
| `group` | Template. Omit for the core group. |
| `api_version` | Template, instead of `group`, for references that carry one (`"{.spec.scaleTargetRef.apiVersion}"`). When the object has none, the kind is looked up in any group. |
| `namespace` | Template. Default: the object's namespace. Cluster-scoped kinds are always looked up cluster-wide. |
| `cluster` | Search all namespaces. |
| `title` | Default: the plural of the kind. |
| `when`, `unless` | [Conditions](#conditions). A query whose conditions do not hold is not made, and its section is not shown. |

How the objects are found. Give exactly one (only `owned` may accompany `selector`):

| Key | Finds |
|---|---|
| `selector` | Objects matching a label or field selector. `from: <path>` reads a LabelSelector (`matchLabels` / `matchExpressions`) or a plain label map from the object. `labels: {key: template}` adds equality requirements. `fields: {field: template}` adds field selector requirements such as `spec.nodeName`. |
| `owned: true` | Children: objects whose ownerReferences contain this object's uid. May be combined with `selector`, which is cheaper on a large namespace: without one the whole list of that kind in the namespace is kept (shared by every open page) and the children are picked out of it. |
| `names` | Template producing a name or a list of names (at most 8). A name that does not exist is listed as "Not found" and counts in the roll-up; with `optional: true` it is left out instead. |
| `owners: true` | Parents: one lookup per entry of `metadata.ownerReferences`. At most one entry per page. |
| `all: true` | Everything of that kind in the namespace. Not allowed with `cluster`. Usually narrowed with `match`. |

`match` narrows a `selector`, `owned` or `all` list to the rows whose table cell says so. It is for relations the API server cannot select on: the objects name this one in their own spec.

| `match` key | Meaning |
|---|---|
| `column` | Required. Header of the cell to test, as `kubectl get -o wide` prints it (`Reference`, `Selector`). |
| `equals` | Template: the cell must equal it. An autoscaler of this Deployment: `{column: Reference, equals: "Deployment/{.metadata.name}"}`. |
| `selects` | Path to a label map: the cell is a selector (`app=api,tier=web`) and every requirement must be among those labels. The Services that select this pod: `{column: Selector, selects: .metadata.labels}`. |

Give exactly one of `equals` and `selects`. A list narrowed this way has no "open table" link, because the table would show the whole namespace.

How the list is shown:

| Key | Meaning |
|---|---|
| `labels` | Label keys to capture from each object, for `group_by` and joins. |
| `group_by` | One of `labels`. Groups the list by that label's value, with a roll-up per group. |
| `columns` | Column headers of the kind's table to show beside each name, as `kubectl get` prints them (`[Ready, Status, Restarts]`). Default: a sensible set per kind. |
| `status` | `{column, tones}`. Reads each row's health from one of its table columns instead of the kind's default rule. Rows whose tone is good count as ready. |
| `want` | Template: how many are expected. A number, or a list of numbers that is summed. |
| `limit` | Most rows listed. Default 50, at most 200. Roll-ups still count every row. |
| `sort` | `name` (default): problems first, then by name. `newest` or `oldest`: by creation time whatever the status, for a history such as the Jobs of a CronJob. With a `limit`, the list keeps the first rows of that order. |
| `header` | Roll the list up into the header ("Pods 5/6 ready"). Default `true` for `selector` and `owned` queries, `false` otherwise. |

Without `status`, health is read the way the tables colour rows: pods by their status and ready count, workloads by ready replicas, jobs by completion, volume claims by `Bound`. For other kinds, including CRDs, the first of the columns `Status`, `Phase`, `Health`, `State`, `Ready` and `Available` is used. A CRD with a status printer column therefore shows a meaningful colour without any configuration.

A list that spans namespaces (`cluster: true`, or a field selector such as the pods of a node) shows the namespace of each row.

A selector whose value is missing, or that would match everything, is not sent. The section says why, or is hidden with `hide_empty`. A list the cluster does not let you read shows as "forbidden" in its own section and leaves the rest of the page intact.

## What you get without writing anything

A kind without a page gets the generic one, defined in [`generic.yaml`](../crates/kuboid-core/src/pages/generic.yaml):

| Section | Content |
|---|---|
| Metadata | Age, namespace, uid, labels, annotations, owners with their live status, finalizers. |
| Summary | The kind's printer columns: what `kubectl get -o wide` prints for the object. |
| Replicas | Ready, available and updated replicas against `spec.replicas`, when the kind has them. |
| Spec, Status | The top-level scalar fields. |
| Reconciliation | `status.observedGeneration` against `metadata.generation`. |
| References | Links for the conventional names `spec.secretName`, `spec.secretRef.name`, `spec.configMapRef.name`, `spec.serviceName`, `spec.serviceAccountName`, `spec.storageClassName` and `spec.ingressClassName`. |
| Scale target, Target | The object named by `spec.scaleTargetRef` or `spec.targetRef`, with its status. |
| Pods matching the selector | The pods selected by `spec.selector`, when it is a label selector and the object looks like a workload (it has `spec.template` or `spec.replicas`). A selector of another kind of object, such as a ServiceMonitor's, selects something else and is left alone. |
| Children | Deployments, StatefulSets, DaemonSets, Jobs, Services, ConfigMaps and volume claims owned by the object. Pods are not looked for by owner: on a large namespace that list is too big to keep for a guess. |
| Conditions | `status.conditions`. |

The `builtin:` sections give your own page the same pieces:

| `builtin` | Section |
|---|---|
| `metadata` | Metadata. Added automatically with `defaults`. |
| `owners` | The owners as a list with status. It shows the page's `owners: true` query, whatever its id. |
| `printer_columns` | The Summary section. |
| `spec_scalars`, `status_scalars` | Top-level scalar fields of `spec` / `status`. |
| `children` | The Children section. |

## Errors and limits

A definition that cannot be used never crashes the app. The kind keeps its built-in or generic page, and the problem is reported in three places: a notification when the file is loaded, a banner on objects of the kinds the file was for, and the debug HUD, which lists every definition problem with its file and position.

Messages name the place, for example:

```text
user:certificate.yaml line 5 column 10: unknown field `lable`, expected one of label, value, as, tones, map, link, when, unless, keep
user:certificate.yaml sections[0].table.columns[0].join.label: the label "pool" is not captured by related.pods: add it to its `labels`
user:certificate.yaml related.children: the related id "children" is reserved for the page's own lookups: choose another name
user:page.yaml sections[0].metrics: `metrics: self` is for pages of the core kinds Pod and Node; use `metrics: {of: <related id>}` for the pods of a related query
user:page.yaml sections[0].metrics.of: related.configs does not list pods: metrics are shown for a query whose `kind` is Pod
```

A problem of the YAML itself is reported with its line and column. A problem of the definition is reported with the path of the key.

Files in the pages directory must be regular files (or links to one) of at most 1 MiB. Anything else is skipped and reported.

Limits that keep a page cheap on large clusters:

| Limit | Value |
|---|---|
| Related lookups per page | 24. A query costs one lookup, a `names` or `owners` query one per name. Queries past the budget are not made: their sections say "Too many related lookups on this page" and the page reports which ones. |
| Names per `names` query | 8 |
| Rows listed per related section | 50 (`limit`, at most 200) |
| Rows per table | 200 |
| Pod lines per metrics section | 20 (`limit`, at most 50) |
| Elements per list value | 20 |
| Characters per text or JSON value | 400 |

The values of a Secret cannot be put on a page. Whatever definition matches a Secret, it sees the sizes of the values in `data` and `stringData` instead of the values, and a note in place of the last-applied annotation.

## What the format cannot do

These need a built-in page with a Rust hook today:

- Arithmetic: a bar against `replicas - partition`, a percentage, a sum of two fields.
- Finding related objects by one of their spec fields that their table does not print (for example every OpensearchUser whose `spec.opensearchCluster.name` is this cluster). Related objects are found by label, owner, name or a printed column (`match`).
- Joining a table row on more than one label.
- Relations over two hops (the pods behind the Services an Ingress routes to).
