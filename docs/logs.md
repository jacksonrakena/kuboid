# Pod logs

Open a pod and press `4` or `l` (or click **Logs**) to read its logs. Every container of the pod is read at once and merged into one list by time: regular, init and ephemeral containers, including ones that start later. The tab is built for pods with many containers where one or two of them write far more than the rest.

- [Reading](#reading)
- [Containers](#containers)
- [Tabs and windows](#tabs-and-windows)
- [Filtering and searching](#filtering-and-searching)
- [JSON and other structured lines](#json-and-other-structured-lines)
- [Selecting, copying and saving](#selecting-copying-and-saving)
- [What the notes in the list mean](#what-the-notes-in-the-list-mean)
- [Limits](#limits)
- [Keys](#keys)
- [Measuring it](#measuring-it)
- [How it is built](#how-it-is-built)

## Reading

The tab fetches the last 1,000 lines of each container and then follows what is written. **Tail** changes how much history is fetched (100, 1,000, 10,000 lines, or the whole log); **Previous** reads what each container wrote before its last restart instead.

**Follow** keeps the newest line in view. Scrolling up, dragging the scrollbar or picking a row pauses it, and the view then stays on the lines you are reading however many arrive or are dropped above them. A pill at the bottom counts the new lines; click it, press `end`, or scroll back to the bottom to follow again. Pressing `f` turns following off for good, until you turn it on again.

**Pause** freezes the list itself. Lines keep being read while it is paused and appear when you resume.

**Wrap** gives each row up to three visual lines. For the whole of a long line, click the row (or press `enter`): a panel below the list shows the line in full, with JSON pretty-printed and with the rest of its record, such as the stack trace under an exception.

**Time** switches between local time, UTC, age and no timestamps. Timestamps are the cluster's, not the application's.

## Containers

Each container has a chip above the list that shows what its stream is doing and how fast it writes. Click a chip to show or hide that container; alt-click it to show only that one. **All** shows every container, including ones that appear later; **None** hides them all.

Hiding a container hides its lines at once and keeps them: showing it again brings them back without asking the cluster. A hidden container's connection is closed after 15 seconds, and reading resumes after the last line held when the container is shown again.

A container that cannot be read says why on its chip and under the chips:

| State | Meaning |
|---|---|
| Waiting | The container has not started (`ContainerCreating`, `PodInitializing`, an image that cannot be pulled). Reading starts when it does. |
| Reconnecting | The connection was lost. It is retried with backoff and resumes without repeating or losing lines. **Try again now** skips the wait. |
| Exited | The container has stopped and its log was read to the end. A restart is picked up by itself. |
| Forbidden | Your role may not `get` `pods/log` here. Nothing is retried until you press **Check again**. |
| No previous instance | **Previous** is on and the container has never been restarted. |

A log counts as read to the end only when the cluster ended the response itself. If the connection breaks while the log of a stopped container is being downloaded, the download is resumed from the last line received.

## Tabs and windows

A Logs tab reads only while its app tab is the one its window shows. When you switch to another app tab, its containers stop being read as if you had hidden them all: the lines held stay, and the connections close 15 seconds later. Switching back reads on from the last line held, with the list at the line you were reading and the detail panel as you left it.

Moving the tab to another window (by dragging it, or with **Move Tab to New Window**) moves the view as it is: the same lines, the same position, and no connection is closed or opened. Closing the tab or the window closes its connections; `cmd-shift-t` reopens the tab on Logs, which reads the log again.

## Filtering and searching

Type in the filter field (`/`) to show only the lines that contain the text. The search ignores case unless **Aa** is on, and **.\*** treats the text as a regular expression. A multi-line record is kept whole when any of its lines matches.

**Highlight** keeps every line and marks the matches instead; `n` and `shift-n` step through them.

**Level** hides lines below a level. Lines whose level cannot be recognised stay unless you also choose to hide them.

Filtering runs off the UI thread over everything held. The previous result stays on screen until the new one is ready, and lines that arrive later are filtered as they come.

## JSON and other structured lines

With **Pretty JSON** on (`p`), a JSON line is shown as its message followed by its other fields as `key=value`, with the level in its own column. The level, message and timestamp fields of the common loggers are recognised (zap, pino, Elastic Common Schema, Google Cloud's `severity`, among others). Log4j, logfmt and klog lines get their level recognised too.

Turn it off to see every line exactly as it was written. The detail panel always shows the complete JSON, indented.

Only the rows on screen are parsed, so a container that writes thousands of JSON lines a second costs no more to show than a quiet one.

## Selecting, copying and saving

Click a row to select it, shift-click or drag for a range, and press `cmd-c` to copy the lines as the containers wrote them. The **Copy** menu also copies the visible lines and saves everything that passes the current filter to a file, each line with its timestamp (and its container, when several are shown).

A selection is the lines you picked, not a place in the list:

- When a selected line is dropped to stay within the memory limit, it leaves the selection. A selection whose lines are all gone is cleared; nothing else is selected or copied in its place.
- A selected line hidden by the filter is not selected while it is hidden, and is again when it comes back.

**Copy** in the detail panel copies the record as written. When a record is too long for the panel (more than 2,000 lines or 1 MiB), the panel says so beside the text and the notification says how many lines were copied.

## What the notes in the list mean

Lines in italics between dashes are from Kuboid, not from a container:

| Note | Meaning |
|---|---|
| `N lines skipped: they arrived faster than they could be shown` | A container wrote faster than its queue could be emptied (or the view was paused for long). The count is exact. |
| `reconnected: some lines may be missing here` | The connection was re-established and the cluster's answer did not join up with the last line held. |
| `container restarted` | What follows was written by a new instance of the container. |

## Limits

| Limit | Value |
|---|---|
| Lines held, all containers together | 200,000 |
| Memory held (text and index) | 64 MiB |
| Lines of one container waiting to be shown | 32,768 (8 MiB) |
| Longest line kept | 64 KiB; the rest is cut and the row says so |
| Text drawn per row | 2,048 bytes; the detail panel shows the whole line |
| Record shown in the detail panel | 2,000 lines or 1 MiB |

When the limit is reached the oldest lines of the containers that hold the most are dropped first, so a noisy container pushes out its own history rather than the few lines a quiet neighbour wrote an hour ago. The status line under the list shows the lines shown and held, the arrival rate, the memory held, and how many lines were skipped or dropped.

## Keys

| Key | Action |
|---|---|
| `4`, `l` | Open the Logs tab of a pod |
| `/` | Filter |
| `f` | Follow on or off |
| `end`, `shift-g` | Go to the newest line and follow |
| `home`, `g` | Go to the oldest line held |
| `up`, `down` | Move the cursor |
| `enter` | Open or close the detail panel for the cursor's line |
| `n`, `shift-n` | Next and previous match |
| `w` | Wrap |
| `p` | Pretty JSON |
| `t` | Cycle the timestamp display |
| `cmd-c` | Copy the selected lines |
| `escape` | Close the detail panel, then drop the selection, then clear the filter |

## Measuring it

`kuboid-probe` reads a pod's logs the way the tab does and prints counts, rates, timings and sizes (never a line of the log):

```sh
env -u KUBECONFIG cargo run --release -p kuboid-probe -- \
  --provider demo --cluster demo-small \
  --logs default/search-main-nodes-green-0 --seconds 130
```

That pod of the demo cluster has eight containers, one of which (`audit-forwarder`) writes 2,000 JSON lines a second. On an Apple Silicon laptop, over 130 seconds:

| Measure | Result |
|---|---|
| Lines read | 277,152 (2,132 per second, 0.7 MiB/s) |
| First line of each container | 2 to 4 ms after opening |
| Lines skipped | 0 |
| Held at the end | 176,892 lines in 55.8 MiB (peak 199,988 lines, 63.3 MiB) |
| Dropped to stay within the limit | 100,184, all from `audit-forwarder`; the other seven containers kept every line |
| Repainting the last 60 rows | 0.57 ms mean, 12.1 ms worst, over 3,133 repaints |
| Substring filter over 177,107 lines | 43 ms |
| Level filter, container filter, clearing a filter | under 0.5 ms each |
| Process memory | 70 MiB peak |

Add `--container <name>` (repeatable) to read only some containers and `--tail N` to change the history fetched.

## How it is built

The engine is `kuboid_core::logs` (`crates/kuboid-core/src/logs/`); its module documentation has the details.

- One connection and one task per container, so a noisy container never delays the others. Each has a bounded queue that drops its oldest lines, and counts them, when the reader is behind.
- Lines become visible at most every 40 ms, however fast they arrive, and the view repaints at most that often.
- Text is stored in per-container arenas with a 24-byte index entry per line, ordered by timestamp across containers. Nothing is allocated per line and nothing is sorted.
- The list is virtual: a frame formats only the rows in the viewport, and a row that stays on screen is formatted once.
- The tab holds its log session only while it is shown. Leaving the tab, the pod or the pane closes every stream. A tab in the background stops reading after 15 seconds and resumes when it is shown again.

The view is `crates/kuboid/src/logs_view.rs`, with what a row, chip or status line says in `logs_format.rs` and the follow and scroll-anchor logic in `logs_scroll.rs`. Both helper files are tested without a window.
