// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! Pod logs: streaming, bounded storage, filtering and structure for the lines of every
//! container of one pod.
//!
//! ```text
//!  per container (tokio task)                       shared                      UI thread
//!  ─────────────────────────────                    ──────                      ─────────
//!  GET …/log?follow&timestamps ─► Processor ─► Inbox ─┐
//!  GET …/log?follow&timestamps ─► Processor ─► Inbox ─┼─► flush ≤ every 40 ms ─► LogView::snapshot()
//!  GET …/log?follow&timestamps ─► Processor ─► Inbox ─┘   merge · evict · filter     rows(range)
//! ```
//!
//! * `stream` — one connection per container, resumed without duplicates, ended cleanly
//!   when the container is; failures sorted into [`StreamState`]s.
//! * `split` — chunk → lines → classified lines (timestamp, level, JSON, continuation), and
//!   the bounded per-container hand-off that drops oldest-first when the reader is behind.
//! * `store` — text in per-container arenas, a 24-byte index entry per line, a line and byte
//!   budget enforced fairly between containers.
//! * `filter` — the index of visible lines, extended in O(new lines).
//! * `view` — what the UI reads: [`LogView`], [`LogSnapshot`], [`LogRow`].
//! * `parse` — level sniffing, and the structured form of JSON, log4j, klog and logfmt lines
//!   for the rows that are actually rendered.
//! * `session` — [`LogSession`], which ties it together for one pod.
//!
//! # Use
//!
//! ```no_run
//! # use kuboid_core::logs::*;
//! # use kuboid_core::session::Session;
//! # use kuboid_core::types::ObjectRef;
//! # async fn example(session: Session, pod: ObjectRef) {
//! // Start: every container, the last 1000 lines of each, then follow.
//! let logs = session.pod_logs(&pod, LogOptions::default());
//! let view = logs.view();
//!
//! // Repaint when something changed (at most ~25 times a second).
//! let mut updates = logs.updates();
//! while updates.changed().await {
//!     let snapshot = view.snapshot(); // a read lock: take it, paint, drop it
//!     let visible = snapshot.len().saturating_sub(50)..snapshot.len();
//!     for row in snapshot.rows(visible) {
//!         let name = snapshot.container_name(row.container);
//!         let time = format_timestamp(row.timestamp, TimestampStyle::Time { utc_offset_secs: 0 });
//!         let line = if row.json { row.parsed().compact() } else { row.text.to_owned() };
//!         println!("{time} {name:>12} {:5} {line}", row.level.label());
//!     }
//! }
//!
//! // Controls, from the UI thread; none of them blocks.
//! logs.set_containers(ContainerSelection::Only(vec!["opensearch".into()]));
//! logs.set_filter(LogFilter { text: "timeout".into(), min_level: Some(Level::Warn), ..LogFilter::default() })
//!     .expect("not a regex, so always valid");
//! logs.set_paused(true);
//! for container in logs.containers() {
//!     println!("{} {} {:.0} lines/s", container.info.name, container.stream.describe(), container.lines_per_second);
//! }
//! # }
//! ```

mod filter;
mod parse;
mod pod;
mod session;
mod split;
mod store;
mod stream;
mod time;
mod view;

pub use filter::{FilterError, LogFilter, TextMode};
pub use parse::{Level, LineFormat, ParsedLine, expand_line, parse_line};
pub use pod::{ContainerInfo, ContainerKind, ContainerState, Termination, containers_of};
pub use session::{
    ContainerSelection, ContainerStatus, FLUSH_INTERVAL, LogOptions, LogSession, LogStats, PodStatus, Since,
};
pub use split::MAX_LINE_BYTES;
pub use stream::{EndReason, LogProblem, StreamState};
pub use time::{TimestampStyle, format_timestamp, parse_timestamp_prefix, write_timestamp};
pub use view::{ExportOptions, LineId, LogBuffer, LogLimits, LogRow, LogSnapshot, LogUpdates, LogView, RowKind};
