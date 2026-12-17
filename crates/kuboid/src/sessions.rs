//! The live connections of the app: one [`ClusterSession`] per cluster, shared by every tab and
//! window showing that cluster.
//!
//! A tab holds a [`SessionLease`]; the session (its stores, watches, provider credentials and the
//! namespace selection) lives for as long as any lease on it does, plus a short grace after the
//! last one is dropped, so closing and reopening a tab does not reconnect. Whoever drops a lease
//! calls [`Sessions::sweep`], which is idempotent: holders are counted, never tracked.
//!
//! Connecting goes through [`Sessions::connect`]: it attaches to the live session of the cluster,
//! joins the connect already in flight for it, or starts one ([`ConnectAttempt`]). Only a choice
//! made in the cluster picker can swap the connection under the tabs of a live cluster
//! ([`Join`]); a tab that is restored or reopened takes what is there. Quitting
//! empties the registry exactly once ([`Sessions::drain`]).

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{App, AppContext as _, Context, Entity, Global, Task, WeakEntity};
use kuboid_core::session::Session;

use crate::session_state::{
    ClusterSession, ConnectError, ConnectStage, ConnectTarget, Connected, Pending, close_session, connect,
};

/// How long a session nobody shows any more is kept before it is closed.
const DEFAULT_LINGER: Duration = Duration::from_secs(10);

/// Identifies a cluster across tabs and windows: `provider/cluster`, the key its preferences are
/// saved under. Option choices are not part of it: a cluster has one session.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ClusterKey(Arc<str>);

impl ClusterKey {
    pub fn of(target: &ConnectTarget) -> Self {
        Self(target.prefs_key().into())
    }
}

/// One cluster's place in the registry. Generic over what it holds so that the counting can be
/// tested without a UI.
struct Slot<S, A> {
    /// The one strong owner of the session besides the leases.
    session: Option<S>,
    /// Every lease holds a clone: holders = strong count - 1.
    token: Rc<()>,
    /// The connect in flight for this cluster.
    attempt: Option<A>,
    linger: Option<Task<()>>,
}

impl<S, A> Default for Slot<S, A> {
    fn default() -> Self {
        Self { session: None, token: Rc::new(()), attempt: None, linger: None }
    }
}

impl<S, A> Slot<S, A> {
    fn holders(&self) -> usize {
        Rc::strong_count(&self.token) - 1
    }
}

/// What [`Sessions::sweep`] does with a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sweep {
    Keep,
    /// A live session lost its last holder: start the grace period.
    StartLinger,
    /// A lingering session is held again.
    CancelLinger,
    /// Neither a session nor a connect in flight: forget the slot.
    Forget,
}

fn sweep_action(live: bool, holders: usize, lingering: bool, attempt_alive: bool) -> Sweep {
    match (live, holders, lingering) {
        (true, 0, false) => Sweep::StartLinger,
        (true, 0, true) => Sweep::Keep,
        (true, _, true) => Sweep::CancelLinger,
        (true, _, false) => Sweep::Keep,
        (false, ..) if attempt_alive => Sweep::Keep,
        (false, ..) => Sweep::Forget,
    }
}

/// What happens to a connection that has just been established.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Install {
    /// Nobody waits for it any more (or the app is quitting): close it again.
    Close,
    /// The cluster has a live session: swap the connection into it, for all its tabs.
    Retarget,
    Create,
}

fn install_decision(quitting: bool, attempt_alive: bool, attempt_current: bool, live: bool) -> Install {
    if quitting || !attempt_alive || !attempt_current {
        Install::Close
    } else if live {
        Install::Retarget
    } else {
        Install::Create
    }
}

/// How a tab asks for a cluster's session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    /// A choice made in the cluster picker: option choices other than the live ones re-target
    /// the session, for every tab on the cluster.
    Chosen,
    /// A tab coming back (restored, reopened, duplicated): it takes whatever is live or on its
    /// way. The choices it was saved with are only used when nothing is.
    Whatever,
}

/// What [`Sessions::connect`] does for a target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Attach {
    /// Take a lease on the live session.
    Lease,
    /// Wait for the connect in flight.
    Follow,
    /// Start a connect; one in flight with other choices is superseded.
    Start,
}

/// `wanted` are the target's option choices, `live` those of the cluster's live session and
/// `running` those of the connect in flight for it. A target without choices has no preference.
fn attach_decision<C: PartialEq>(join: Join, wanted: &[C], live: Option<&[C]>, running: Option<&[C]>) -> Attach {
    let any = join == Join::Whatever || wanted.is_empty();
    if live.is_some_and(|live| any || live == wanted) {
        Attach::Lease
    } else if running.is_some_and(|running| any || running == wanted) {
        Attach::Follow
    } else {
        Attach::Start
    }
}

/// Empties `slots`, returning every session exactly once. Linger timers die with the slots.
fn drain_slots<S, A>(slots: &mut HashMap<ClusterKey, Slot<S, A>>) -> Vec<S> {
    std::mem::take(slots).into_values().filter_map(|slot| slot.session).collect()
}

/// A share in a cluster's session. The session outlives every lease on it.
#[derive(Clone)]
pub struct SessionLease {
    session: Entity<ClusterSession>,
    _token: Rc<()>,
}

impl SessionLease {
    pub fn session(&self) -> &Entity<ClusterSession> {
        &self.session
    }
}

#[derive(Clone, Debug)]
pub enum AttemptState {
    Running(ConnectStage),
    Failed(ConnectError),
    /// The cluster's session is live: take a lease with [`Sessions::lease`].
    Connected,
    /// A connect with other option choices was started for the same cluster: whoever waited
    /// for this one waits for that one from now on. What this one opens is closed again.
    Superseded(Entity<ConnectAttempt>),
}

/// One connect in flight, observed by every cluster picker waiting for it. Dropping the last
/// handle cancels it; the engine cleans up after itself.
pub struct ConnectAttempt {
    target: ConnectTarget,
    state: AttemptState,
    _task: Task<()>,
}

impl ConnectAttempt {
    fn start(key: ClusterKey, target: ConnectTarget, cx: &mut Context<Self>) -> Self {
        let task = cx.spawn({
            let target = target.clone();
            async move |this, cx| {
                let progress = this.clone();
                let result = connect(target, cx, move |stage, cx| {
                    progress
                        .update(cx, |attempt, cx| {
                            // Never out of a final state: a superseded attempt runs on until
                            // its last follower has let go of it.
                            if matches!(attempt.state, AttemptState::Running(_)) {
                                attempt.state = AttemptState::Running(stage);
                                cx.notify();
                            }
                        })
                        .ok();
                })
                .await;
                cx.update(|cx| Sessions::finish(&key, &this, result, cx));
            }
        });
        Self { target, state: AttemptState::Running(ConnectStage::Credentials), _task: task }
    }

    pub fn target(&self) -> &ConnectTarget {
        &self.target
    }

    pub fn state(&self) -> &AttemptState {
        &self.state
    }
}

/// The answer of [`Sessions::connect`].
pub enum Connecting {
    /// The cluster is live with these choices.
    Ready(SessionLease),
    /// Observe the attempt; on `Connected` take a lease.
    Pending(Entity<ConnectAttempt>),
}

/// Every live session, by cluster, and what quitting waits for (see `app::quit`).
pub struct Sessions {
    slots: HashMap<ClusterKey, Slot<Entity<ClusterSession>, WeakEntity<ConnectAttempt>>>,
    linger: Duration,
    /// Quitting has begun: no new session may be installed (see [`Sessions::begin_quit`]).
    quitting: bool,
    /// Cleanup has run to completion; a later termination hook has nothing left to do.
    pub cleaned: bool,
    pending: Pending,
    /// Flips to true when quitting begins; every connect flow in flight is cancelled by it.
    quit: tokio::sync::watch::Sender<bool>,
}

impl Global for Sessions {}

impl Sessions {
    pub fn new(linger: Duration) -> Self {
        Self {
            slots: HashMap::new(),
            linger,
            quitting: false,
            cleaned: false,
            pending: Pending::default(),
            quit: tokio::sync::watch::channel(false).0,
        }
    }

    /// The grace period: `KUBOID_SESSION_LINGER_MS` when set, short in the self-test.
    pub fn default_linger(selftest: bool) -> Duration {
        std::env::var("KUBOID_SESSION_LINGER_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .map(Duration::from_millis)
            .unwrap_or(if selftest { Duration::from_millis(300) } else { DEFAULT_LINGER })
    }

    pub fn pending(&self) -> &Pending {
        &self.pending
    }

    /// A receiver that turns true when quitting begins.
    pub fn quit_signal(&self) -> tokio::sync::watch::Receiver<bool> {
        self.quit.subscribe()
    }

    /// Marks the app as quitting and cancels every connect flow in flight. Returns whether
    /// quitting had already begun.
    pub fn begin_quit(&mut self) -> bool {
        let already = std::mem::replace(&mut self.quitting, true);
        self.quit.send_replace(true);
        already
    }

    /// Whether `cx` is quitting (false in contexts without the global, e.g. tests).
    pub fn quitting(cx: &App) -> bool {
        cx.try_global::<Sessions>().is_some_and(|sessions| sessions.quitting)
    }

    /// Sessions that are live right now, lingering ones included.
    pub fn live_count(cx: &App) -> usize {
        cx.try_global::<Sessions>()
            .map_or(0, |sessions| sessions.slots.values().filter(|s| s.session.is_some()).count())
    }

    /// The clusters with a live session right now (lingering ones included), as they are
    /// connected: a new tab on one of them attaches to it, and nothing is authenticated again.
    pub fn live_targets(cx: &App) -> Vec<crate::persist::SavedTarget> {
        let Some(sessions) = cx.try_global::<Sessions>() else { return Vec::new() };
        sessions.slots.values().filter_map(|slot| Some(slot.session.as_ref()?.read(cx).target().to_saved())).collect()
    }

    /// Attaches to the live session of the target's cluster, follows the connect in flight for
    /// it, or starts one: see [`Join`] for when the target's option choices decide. Starting a
    /// connect while another one runs supersedes that one; its followers are handed over.
    pub fn connect(target: ConnectTarget, join: Join, cx: &mut App) -> Connecting {
        let key = ClusterKey::of(&target);
        let slot = cx.global::<Sessions>().slots.get(&key);
        let live = slot.and_then(|slot| slot.session.as_ref()).map(|session| session.read(cx).target().choices.clone());
        let running = slot
            .and_then(|slot| slot.attempt.as_ref()?.upgrade())
            .filter(|attempt| matches!(attempt.read(cx).state, AttemptState::Running(_)));
        let running_choices = running.as_ref().map(|attempt| attempt.read(cx).target.choices.clone());
        match attach_decision(join, &target.choices, live.as_deref(), running_choices.as_deref()) {
            Attach::Lease => {
                if let Some(lease) = Self::lease(&key, cx) {
                    return Connecting::Ready(lease);
                }
            }
            Attach::Follow => {
                if let Some(attempt) = running {
                    return Connecting::Pending(attempt);
                }
            }
            Attach::Start => {}
        }
        let attempt = cx.new(|cx| ConnectAttempt::start(key.clone(), target, cx));
        cx.global_mut::<Sessions>().slots.entry(key).or_default().attempt = Some(attempt.downgrade());
        // The older attempt is no longer the registered one: when it finishes it closes what
        // it opened. Whoever waits for it is told to wait for this one instead.
        if let Some(older) = running {
            let newer = attempt.clone();
            older.update(cx, |older, cx| {
                older.state = AttemptState::Superseded(newer);
                cx.notify();
            });
        }
        Connecting::Pending(attempt)
    }

    /// A lease on the cluster's live session, if it has one. Ends its grace period.
    pub fn lease(key: &ClusterKey, cx: &mut App) -> Option<SessionLease> {
        let slot = cx.global_mut::<Sessions>().slots.get_mut(key)?;
        let session = slot.session.clone()?;
        slot.linger = None;
        Some(SessionLease { session, _token: slot.token.clone() })
    }

    /// The connect of `attempt` finished.
    fn finish(
        key: &ClusterKey,
        attempt: &WeakEntity<ConnectAttempt>,
        result: Result<Connected, ConnectError>,
        cx: &mut App,
    ) {
        let alive = attempt.upgrade();
        let connected = match result {
            Ok(connected) => connected,
            Err(error) => {
                if let Some(attempt) = alive {
                    attempt.update(cx, |attempt, cx| {
                        // A superseded attempt has handed its followers over: its own end is
                        // nobody's business any more.
                        if matches!(attempt.state, AttemptState::Running(_)) {
                            attempt.state = AttemptState::Failed(error);
                            cx.notify();
                        }
                    });
                }
                return cx.defer(Self::sweep);
            }
        };
        let sessions = cx.global::<Sessions>();
        let slot = sessions.slots.get(key);
        let current = slot.and_then(|slot| slot.attempt.as_ref()).is_some_and(|registered| registered == attempt);
        let live = slot.and_then(|slot| slot.session.clone());
        match install_decision(sessions.quitting, alive.is_some(), current, live.is_some()) {
            Install::Close => {
                // Too late to be shown, and it must not be left behind.
                close_session(connected.session.clone(), cx).detach();
                // Nobody may be left waiting for it: a superseded attempt has handed its
                // followers over already, anything else ends here.
                if let Some(attempt) = alive {
                    attempt.update(cx, |attempt, cx| {
                        if matches!(attempt.state, AttemptState::Running(_)) {
                            attempt.state = AttemptState::Failed(ConnectError::Cancelled);
                            cx.notify();
                        }
                    });
                }
                return cx.defer(Self::sweep);
            }
            Install::Retarget => {
                if let Some(session) = live {
                    session.update(cx, |session, cx| session.install(connected, cx));
                }
            }
            Install::Create => {
                let session = cx.new(|cx| ClusterSession::new(connected, cx));
                let slot = cx.global_mut::<Sessions>().slots.entry(key.clone()).or_default();
                slot.session = Some(session);
                slot.token = Rc::new(());
                slot.linger = None;
            }
        }
        if let Some(attempt) = alive {
            attempt.update(cx, |attempt, cx| {
                attempt.state = AttemptState::Connected;
                cx.notify();
            });
        }
        // Whoever observes the attempt takes its lease first; a session nobody took lingers.
        cx.defer(Self::sweep);
    }

    /// Idempotent. Starts the grace period of every live session without a holder, ends it for
    /// those that have one again, and forgets slots with neither a session nor a connect.
    pub fn sweep(cx: &mut App) {
        let Some(sessions) = cx.try_global::<Sessions>() else { return };
        let linger = sessions.linger;
        let mut start = Vec::new();
        let mut changed = false;
        for (key, slot) in &sessions.slots {
            let attempt = slot.attempt.as_ref().is_some_and(|attempt| attempt.upgrade().is_some());
            match sweep_action(slot.session.is_some(), slot.holders(), slot.linger.is_some(), attempt) {
                Sweep::Keep => {}
                Sweep::StartLinger => start.push(key.clone()),
                Sweep::CancelLinger | Sweep::Forget => changed = true,
            }
        }
        if changed {
            cx.global_mut::<Sessions>().slots.retain(|_, slot| {
                let attempt = slot.attempt.as_ref().is_some_and(|attempt| attempt.upgrade().is_some());
                match sweep_action(slot.session.is_some(), slot.holders(), slot.linger.is_some(), attempt) {
                    Sweep::CancelLinger => slot.linger = None,
                    Sweep::Forget => return false,
                    Sweep::Keep | Sweep::StartLinger => {}
                }
                true
            });
        }
        for key in start {
            let expired = key.clone();
            let task = cx.spawn(async move |cx| {
                cx.background_executor().timer(linger).await;
                cx.update(|cx| Self::expire(&expired, cx));
            });
            if let Some(slot) = cx.global_mut::<Sessions>().slots.get_mut(&key) {
                slot.linger = Some(task);
            }
        }
    }

    /// The grace period of `key` is over: close its session unless it is held again.
    fn expire(key: &ClusterKey, cx: &mut App) {
        let sessions = cx.global_mut::<Sessions>();
        let Some(slot) = sessions.slots.get_mut(key) else { return };
        // This runs inside that very task.
        if let Some(task) = slot.linger.take() {
            task.detach();
        }
        if slot.holders() > 0 {
            return;
        }
        let Some(session) = slot.session.take() else { return };
        if !slot.attempt.as_ref().is_some_and(|attempt| attempt.upgrade().is_some()) {
            sessions.slots.remove(key);
        }
        session.update(cx, |session, cx| session.close(cx)).detach();
    }

    /// Quit only: empties the registry (dropping the grace timers) and returns every engine
    /// session, each once, for the caller to close.
    pub fn drain(cx: &mut App) -> Vec<Session> {
        let sessions = drain_slots(&mut cx.global_mut::<Sessions>().slots);
        sessions.into_iter().map(|session| session.read(cx).session().clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestSlot = Slot<&'static str, ()>;

    fn key(name: &str) -> ClusterKey {
        ClusterKey(name.into())
    }

    #[test]
    fn a_cluster_is_keyed_by_provider_and_id_not_by_choices() {
        let mut target = ConnectTarget::by_id("kitt", "prod-east");
        let plain = ClusterKey::of(&target);
        target.choices.push(("role".into(), "admin".into()));
        assert_eq!(ClusterKey::of(&target), plain, "other choices are the same cluster");
        assert_ne!(ClusterKey::of(&ConnectTarget::by_id("kubeconfig", "prod-east")), plain);
        assert_ne!(ClusterKey::of(&ConnectTarget::by_id("kitt", "prod-west")), plain);
    }

    #[test]
    fn holders_are_counted_by_the_leases_alive() {
        let slot = TestSlot { session: Some("s"), ..TestSlot::default() };
        assert_eq!(slot.holders(), 0);
        let first = slot.token.clone();
        let second = first.clone();
        assert_eq!(slot.holders(), 2, "a cloned lease (a duplicated tab) counts");
        drop(first);
        assert_eq!(slot.holders(), 1);
        drop(second);
        assert_eq!(slot.holders(), 0, "dropping can never release twice");
    }

    #[test]
    fn a_session_lingers_only_while_nobody_holds_it() {
        // live, holders, lingering, attempt alive
        assert_eq!(sweep_action(true, 2, false, false), Sweep::Keep);
        assert_eq!(sweep_action(true, 0, false, false), Sweep::StartLinger, "the last tab closed");
        assert_eq!(sweep_action(true, 0, true, false), Sweep::Keep, "sweeping twice starts one timer");
        assert_eq!(sweep_action(true, 1, true, false), Sweep::CancelLinger, "a tab was reopened in time");
        assert_eq!(sweep_action(false, 0, false, true), Sweep::Keep, "a connect is in flight");
        assert_eq!(sweep_action(false, 0, false, false), Sweep::Forget, "a cancelled connect leaves nothing");
        assert_eq!(sweep_action(true, 0, false, true), Sweep::StartLinger, "a re-target does not hold the session");
    }

    #[test]
    fn a_connection_nobody_waits_for_is_closed_again() {
        // quitting, attempt alive, attempt current, live
        assert_eq!(install_decision(false, true, true, false), Install::Create);
        assert_eq!(install_decision(false, true, true, true), Install::Retarget, "other choices, same cluster");
        assert_eq!(install_decision(false, false, true, false), Install::Close, "every picker went away");
        assert_eq!(install_decision(false, false, true, true), Install::Close);
        assert_eq!(install_decision(false, true, false, false), Install::Close, "superseded by a newer attempt");
        assert_eq!(install_decision(true, true, true, false), Install::Close, "quitting has collected the sessions");
        assert_eq!(install_decision(true, true, true, true), Install::Close);
    }

    #[test]
    fn only_a_choice_in_the_picker_re_targets_a_cluster() {
        let (read, admin): (&[&str], &[&str]) = (&["role=read"], &["role=admin"]);
        let none: &[&str] = &[];
        // join, wanted, live, running
        assert_eq!(attach_decision(Join::Chosen, read, Some(read), None), Attach::Lease);
        assert_eq!(attach_decision(Join::Chosen, admin, Some(read), None), Attach::Start, "other choices: re-target");
        assert_eq!(attach_decision(Join::Chosen, admin, None, Some(admin)), Attach::Follow);
        assert_eq!(attach_decision(Join::Chosen, admin, None, Some(read)), Attach::Start, "supersedes the connect");
        assert_eq!(
            attach_decision(Join::Chosen, admin, Some(read), Some(admin)),
            Attach::Follow,
            "a re-target in flight"
        );
        assert_eq!(attach_decision(Join::Chosen, none, Some(read), None), Attach::Lease, "no preference");
        assert_eq!(attach_decision(Join::Chosen, none, None, Some(read)), Attach::Follow, "no preference");
        assert_eq!(attach_decision(Join::Chosen, read, None, None), Attach::Start);
        // A restored or reopened tab never re-targets with the choices it was saved with, and
        // two of them with different stale choices do not supersede each other.
        assert_eq!(attach_decision(Join::Whatever, admin, Some(read), None), Attach::Lease);
        assert_eq!(attach_decision(Join::Whatever, admin, None, Some(read)), Attach::Follow);
        assert_eq!(attach_decision(Join::Whatever, admin, Some(read), Some(admin)), Attach::Lease);
        assert_eq!(attach_decision(Join::Whatever, admin, None, None), Attach::Start, "nothing live: as saved");
    }

    #[test]
    fn draining_returns_every_session_exactly_once() {
        let mut slots: HashMap<ClusterKey, TestSlot> = HashMap::new();
        slots.insert(key("a/1"), TestSlot { session: Some("one"), ..TestSlot::default() });
        slots.insert(key("a/2"), TestSlot { session: Some("two"), ..TestSlot::default() });
        slots.insert(key("a/3"), TestSlot { attempt: Some(()), ..TestSlot::default() });
        // A held session is drained like any other: quitting does not wait for tabs to close.
        let held = slots.get(&key("a/1")).map(|slot| slot.token.clone());
        let mut drained = drain_slots(&mut slots);
        drained.sort_unstable();
        assert_eq!(drained, ["one", "two"]);
        assert!(slots.is_empty());
        assert!(drain_slots(&mut slots).is_empty(), "a second cleanup (terminate after quit) finds nothing");
        drop(held);
    }

    #[test]
    fn beginning_to_quit_is_idempotent_and_signals_connects() {
        let mut sessions = Sessions::new(Duration::from_secs(1));
        let mut quit = sessions.quit_signal();
        assert!(!sessions.quitting && !*quit.borrow());
        assert!(!sessions.begin_quit(), "first call");
        assert!(sessions.begin_quit(), "already quitting");
        assert!(sessions.quitting && quit.has_changed().unwrap_or(false) && *quit.borrow_and_update());
    }
}
