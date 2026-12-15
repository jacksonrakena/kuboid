# kuboid-kitt

Atlassian-only plugin that lets Kuboid list and connect to KITT clusters. It implements
`kuboid_core::provider::ClusterProvider` (id `kitt`) on top of the machine-readable
`atlas kitt agent …` commands (kitt plugin 1.9.3 or later). It is a default feature of the `kuboid` app crate, shown only where `kuboid_kitt::detected()` finds KITT, and left out of public release bundles.

## Building with it

```sh
cargo run -p kuboid
```

The application registers the provider at startup and cleans up on quit:

```rust
let kitt = kuboid_kitt::register(&mut providers, tokio_handle);
// ... on quit:
kitt.cleanup_all().await;
```

Requirements at run time: the `atlas` CLI with the `kitt` plugin (go/kitt-cli), and a populated
KITT cache. If the cluster list is empty, run `atlas kitt context` once in a terminal and choose
**Refresh cluster list**.

## How it works

| Step | What happens |
|---|---|
| List | Reads `~/.kube/kitt/cache/clusters/<customer>/<env>/<region>/<uid>/registry` (both schema generations). Offline; no CLI call. Access grants come from the *names* of the sibling `config-<base64>` files, which are never opened. |
| Status | `atlas kitt agent get-auth-status` (cached for 15 s). |
| Sign in | `atlas kitt agent start-authentication --environment <env>`, only when the user clicks **Sign in (<env>)**. This is the only command that can open a browser. |
| Start | Kubeconfigs journaled by an earlier Kuboid process that no longer runs (crash, kill) are cleaned in the background. |
| Connect | `atlas kitt agent get-kubeconfig <uid> --access-level read --namespace <ns>`, then loads exactly the returned file. |
| Disconnect / quit | `atlas kitt agent clean-kubeconfigs --kubeconfig <that file>`, once per file. |

## Safety policy

- **Read-only.** The access-level policy is a closed allowlist with a single entry, `read`.
  No other level (`admin`, `local`, `devro`, `write`, `istio-admin`, ...) is ever shown in the
  cluster list, searchable, offered or requested, and there is no setting that changes this. A
  kubeconfig that turns out to carry any other level is discarded and cleaned up. A cluster
  with no cached `read` grant is listed as "no read access".
- **No ambient credentials.** `KUBECONFIG` is removed from the environment of every `atlas`
  process Kuboid starts, and `~/.kube/config` and the KITT context pool are never read. The only
  kubeconfig loaded is the disposable one `get-kubeconfig` returned, and only if it is a regular
  file inside KITT's `kitt-agent-<uid>` temp directory with exactly one context for the
  requested cluster and an `atlas` exec plugin.
- **No surprise browser windows.** Listing, status, refresh and connect never authenticate
  interactively. A missing identity is reported as "sign in required" with the matching action.
  (KITT asks for a browser approval when issuing anything above `read` on prod; that is one of
  the reasons nothing above `read` can be requested.)
- **No shell, no trust in CLI output.** Commands are argv arrays with validated values. The
  follow-up command KITT suggests in an `AUTH_REQUIRED` error is used only to learn which
  environment to sign in to, and only if it is exactly
  `atlas kitt agent start-authentication --environment <platdev|staging|prod>`.
- **Bounded.** Every command has a timeout (20 s local, 60 s network, 5 min sign-in). Each
  command runs in its own process group; when the timeout expires the whole group (the `atlas`
  wrapper and the plugin it started) gets `SIGTERM`, then `SIGKILL` after 2 s, and the call
  returns only once it is gone. A timed-out sign-in therefore cannot linger next to a new one.
  Failures are reported, not retried, except one `--refresh-cache` retry on
  `CLUSTER_NOT_CACHED` and one retry of a cleanup that KITT skipped as in-use.
- **Cleanup is tracked until confirmed.** A path returned by `get-kubeconfig` is only tracked,
  and only ever passed to `clean-kubeconfigs`, after it has been verified to be a regular file
  inside the `kitt-agent-<uid>` directory. It then stays in memory and in a journal
  (`kitt-kubeconfigs/<pid>.list` in the application state directory; paths only) until KITT
  confirms the removal or the file is gone. `cleanup_all()` cleans concurrently with a short
  in-use retry and makes the provider refuse new connections; anything still left is cleaned
  by the next Kuboid to start.
- **No secrets in messages.** CLI output shown to the user or logged is truncated and has
  JWTs, bearer tokens and `token=`-style values redacted.

## Configuration

None. `KUBOID_KITT_ALLOW_LEVELS`, which used to opt in to extra access levels, is ignored (a
warning is logged if it is set). `KUBOID_STATE_DIR` moves the cleanup journal together with the
rest of the application state.

## Tests

`cargo test -p kuboid-kitt` is hermetic: synthetic cache fixtures in temp directories and a
scripted process runner. It never runs `atlas`, never reads `~/.kube`, and never contacts a
cluster. The process-group tests spawn `/bin/sh` and `/bin/sleep` only.
