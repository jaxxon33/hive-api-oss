//! The desktop service: on-demand, shared status/frame fetches behind a
//! fenced cache, and Stop/Resume on their own transport.
//!
//! Fencing, in short. Every Stop/Resume bumps a local sequence number and
//! empties the cache; a status or frame call remembers the sequence it started
//! under and is thrown away if that changed, or if a Stop/Resume is in flight
//! (so a pre-Stop answer can never be shown as current). Separately, answers
//! must not go backwards in the daemon's own `(epoch, gen)` order or in capture
//! time. The epoch is an opaque id that changes on every daemon start, so it
//! has no order of its own. Every read takes a ticket when it starts; an epoch
//! is adopted by the first answer that carries it, and an answer from any
//! other epoch whose read started before that adoption is stale (so a late
//! reply from an old daemon cannot displace a newer one, even an old daemon
//! the service never saw). An adopted epoch retires the previous one for good.
//!
//! Only `cache.frame` ever holds an image, and every fence change clears it. No lock is held across an await, and Stop never waits on any of the
//! status/frame machinery.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use serde::Serialize;
use serde_json::{json, Map, Value};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

use super::wire::{check_ok, parse_frame_reply, parse_status, DeskState, Display, FrameReply, Status};
use super::{DesktopTransport, TransportError};

/// Slack added to a call's deadline before the service gives up on a transport
/// that ignored it.
const BACKSTOP: Duration = Duration::from_millis(250);
/// Concurrent Stop/Resume calls; each is a separate ssh process.
const CONTROL_SLOTS: usize = 8;
/// Retired epochs remembered (a daemon restart per entry).
const RETIRED_EPOCHS: usize = 16;
/// Cap on a daemon-reported frame age (a frame this old is never served).
const MAX_REPORTED_AGE_MS: u64 = 60_000;
/// Frame width asked of the daemon.
const MAX_W: u64 = 1280;

/// Deadlines and cache windows.
#[derive(Debug, Clone, Copy)]
pub struct Tuning {
    /// `status` deadline.
    pub status_timeout: Duration,
    /// `view_frame` deadline (must stay above the daemon's capture timeout).
    pub frame_timeout: Duration,
    /// `stop` deadline.
    pub stop_timeout: Duration,
    /// `reset` deadline.
    pub reset_timeout: Duration,
    /// A status newer than this is reused.
    pub status_ttl: Duration,
    /// At most one capture per this interval; a frame younger than it is reused.
    pub min_frame_interval: Duration,
    /// A cached frame older than this is never served.
    pub max_frame_age: Duration,
    /// Whether Resume may reach the daemon at all. Off in production: the
    /// SSH key on buzz is the `watch` role (status, view_frame, stop), and
    /// Resume needs owner authority that must not live there. When off,
    /// Resume is refused before any transport call.
    pub resume_available: bool,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            status_timeout: Duration::from_secs(3),
            frame_timeout: Duration::from_secs(4),
            stop_timeout: Duration::from_secs(3),
            reset_timeout: Duration::from_secs(5),
            status_ttl: Duration::from_millis(750),
            min_frame_interval: Duration::from_secs(1),
            max_frame_age: Duration::from_secs(3),
            resume_available: false,
        }
    }
}

/// Why a desktop call produced no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopError {
    /// The feature is not configured.
    Disabled,
    /// The daemon could not be reached or answered nonsense (HTTP 502).
    Unavailable(String),
    /// The daemon refused with a code.
    Refused {
        /// Daemon code, e.g. `rate_limited`.
        code: String,
        /// Suggested wait.
        retry_after_ms: Option<u64>,
    },
    /// Resume carried an old epoch/gen (HTTP 409).
    Stale,
    /// A Stop/Resume is running; status and frames wait for it (HTTP 503).
    ControlInProgress,
    /// Too many Stop/Resume calls at once (HTTP 429).
    Busy,
    /// Resume is not offered by this server (HTTP 503); nothing was sent.
    ResumeUnavailable,
    /// A Stop/Resume timed out or the link failed after sending: it may or
    /// may not have happened. `observed` is what a follow-up status showed.
    UnknownOutcome {
        /// State seen by the reconciling status call, if it worked.
        observed: Option<DeskState>,
    },
    /// The answer was overtaken by a Stop/Resume or a newer one; retry.
    Superseded,
}

/// `GET /api/desktop`.
#[derive(Debug, Clone, Serialize)]
pub struct StateView {
    /// Always true here (a disabled service answers `enabled: false` itself).
    pub enabled: bool,
    /// Who holds it.
    pub state: DeskState,
    /// Holder label.
    pub holder: Option<String>,
    /// Daemon epoch, an opaque id (needed by Resume).
    pub epoch: String,
    /// Daemon generation (needed by Resume).
    pub gen: u64,
    /// Age of the cached frame, if one is held.
    pub frame_age_ms: Option<u64>,
    /// Age of this status.
    pub status_age_ms: u64,
    /// Display of the cached frame.
    pub display: Option<Display>,
    /// Whether this server can Resume (apps hide or explain the button).
    pub resume_available: bool,
    /// Whitelisted daemon fields (`persist_ok`, `uncontained`, …).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A frame ready to serve, with the identity it was captured under.
#[derive(Debug, Clone)]
pub struct FrameView {
    /// JPEG bytes.
    pub jpeg: Bytes,
    /// Scaled size.
    pub width: u32,
    /// Scaled size.
    pub height: u32,
    /// Epoch it belongs to.
    pub epoch: String,
    /// Generation it belongs to.
    pub gen: u64,
    /// State when captured.
    pub state: DeskState,
    /// Display identity.
    pub display: Option<Display>,
    /// Capture time (daemon clock), ms since the epoch.
    pub captured_at_ms: i64,
    /// Daemon-reported capture age plus everything since the request: an upper bound.
    pub age_ms: u64,
}

/// What a frame request yields.
#[derive(Debug, Clone)]
pub enum FrameOutcome {
    /// A current frame.
    Frame(FrameView),
    /// No frame to show (HTTP 204), with whatever is known.
    Absent {
        /// Last known state.
        state: Option<DeskState>,
        /// Short machine reason.
        reason: &'static str,
    },
}

/// `POST /api/desktop/stop`.
#[derive(Debug, Clone, Serialize)]
pub struct StopOutcome {
    /// State the daemon reports. Not proof every producer is reaped yet.
    pub state: DeskState,
    /// Whether the stop was persisted (`None` when the daemon did not say).
    pub persisted: Option<bool>,
    /// Still tearing down.
    pub draining: bool,
    /// The daemon's `uncontained` flag, when it sent one.
    pub uncontained: Option<Value>,
    /// True when the stop call timed out and a status read confirmed it.
    pub reconciled: bool,
}

/// `POST /api/desktop/resume`.
#[derive(Debug, Clone, Serialize)]
pub struct ResumeOutcome {
    /// State after the reset.
    pub state: DeskState,
}

struct CachedStatus {
    status: Status,
    at: Instant,
}

struct CachedFrame {
    jpeg: Bytes,
    width: u32,
    height: u32,
    epoch: String,
    gen: u64,
    state: DeskState,
    display: Option<Display>,
    captured_at_ms: i64,
    /// When the request that produced it was sent.
    at: Instant,
    /// The capture's age as the daemon reported it (before `at` at most).
    prior: Duration,
}

impl CachedFrame {
    /// Never less than the real age: the daemon's age plus the whole round trip since.
    fn age(&self) -> Duration {
        self.at.elapsed() + self.prior
    }

    fn view(&self) -> FrameView {
        FrameView {
            jpeg: self.jpeg.clone(),
            width: self.width,
            height: self.height,
            epoch: self.epoch.clone(),
            gen: self.gen,
            state: self.state,
            display: self.display.clone(),
            captured_at_ms: self.captured_at_ms,
            age_ms: millis(self.age()),
        }
    }
}

struct Latest {
    epoch: String,
    gen: u64,
    /// The read counter when it was adopted: every read with a ticket at or
    /// below it started before this epoch was known.
    adopted_at: u64,
}

/// What a read remembers from when it started.
#[derive(Debug, Clone, Copy)]
struct Ticket {
    /// `Cache::seq` then.
    seq: u64,
    /// Start order among reads.
    read: u64,
}

#[derive(Default)]
struct Cache {
    /// Bumped by every Stop/Resume; in-flight reads started under an older
    /// value are discarded.
    seq: u64,
    /// Stop/Resume calls running now.
    control_inflight: u32,
    /// Tickets handed to reads, in start order.
    reads: u64,
    /// The current epoch, its newest gen, and the read counter when it was
    /// adopted.
    latest: Option<Latest>,
    /// Epochs a newer one replaced, newest last.
    retired: VecDeque<String>,
    /// Newest capture time accepted for `latest`.
    newest_captured_ms: Option<i64>,
    status: Option<CachedStatus>,
    frame: Option<CachedFrame>,
    last_fetch_start: Option<Instant>,
    next_allowed: Option<Instant>,
    /// The last frame attempt that produced no image (never an image: those
    /// live only in `frame`, under the fence).
    last_attempt: Option<Result<FrameOutcome, DesktopError>>,
    last_known_state: Option<DeskState>,
}

impl Cache {
    fn ticket(&mut self) -> Ticket {
        self.reads += 1;
        Ticket { seq: self.seq, read: self.reads }
    }

    /// Whether `(epoch, gen)` from a read that began at `read` is behind what
    /// was already seen: a retired epoch, a lower generation of the current
    /// one, or a different epoch from a read older than the current epoch's
    /// adoption. Another epoch from a later read is a daemon restart.
    fn is_stale(&self, epoch: &str, gen: u64, read: u64) -> bool {
        self.retired.iter().any(|old| old == epoch)
            || self.latest.as_ref().is_some_and(|latest| {
                if latest.epoch == epoch {
                    gen < latest.gen
                } else {
                    read <= latest.adopted_at
                }
            })
    }

    fn invalidate(&mut self) {
        self.seq += 1;
        self.status = None;
        self.frame = None;
        self.last_attempt = None;
    }

    fn accepts(&self, ticket: Ticket, epoch: &str, gen: u64) -> bool {
        self.seq == ticket.seq && self.control_inflight == 0 && !self.is_stale(epoch, gen, ticket.read)
    }
}

/// One shared in-flight call. The work runs in its own task, so a viewer that
/// disconnects does not cancel it for the others.
struct Flight<T> {
    slot: Mutex<Option<watch::Receiver<Option<T>>>>,
}

struct ClearSlot<'a, T>(&'a Flight<T>);

impl<T> Drop for ClearSlot<'_, T> {
    fn drop(&mut self) {
        *self.0.slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl<T: Clone + Send + Sync + 'static> Flight<T> {
    fn new() -> Self {
        Self { slot: Mutex::new(None) }
    }

    /// Join the running call, or start one if `start` yields work. `None`
    /// when nothing is running and `start` declined.
    fn join_or_start<F>(self: &Arc<Self>, start: impl FnOnce() -> Option<F>) -> Option<watch::Receiver<Option<T>>>
    where
        F: Future<Output = T> + Send + 'static,
    {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rx) = slot.as_ref() {
            return Some(rx.clone());
        }
        let work = start()?;
        let (tx, rx) = watch::channel(None);
        *slot = Some(rx.clone());
        drop(slot);
        let flight = self.clone();
        tokio::spawn(async move {
            let guard = ClearSlot(&flight);
            let value = work.await;
            drop(guard);
            let _ = tx.send(Some(value));
        });
        Some(rx)
    }

    async fn wait(mut rx: watch::Receiver<Option<T>>) -> Option<T> {
        rx.wait_for(Option::is_some).await.ok().and_then(|value| value.clone())
    }
}

struct Core {
    observe: Arc<dyn DesktopTransport>,
    control: Arc<dyn DesktopTransport>,
    tuning: Tuning,
    cache: Mutex<Cache>,
    status_flight: Arc<Flight<Result<StateView, DesktopError>>>,
    frame_flight: Arc<Flight<Result<FrameOutcome, DesktopError>>>,
    control_slots: Arc<Semaphore>,
}

/// Ends a Stop/Resume: lets reads resume and empties the cache once more, so
/// nothing that overlapped the call survives it.
struct ControlGuard(Arc<Core>);

impl Drop for ControlGuard {
    fn drop(&mut self) {
        let mut cache = self.0.lock();
        cache.control_inflight = cache.control_inflight.saturating_sub(1);
        cache.invalidate();
    }
}

fn unavailable(error: &TransportError) -> DesktopError {
    DesktopError::Unavailable(error.to_string())
}

impl Core {
    fn lock(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn call(
        &self,
        transport: &Arc<dyn DesktopTransport>,
        request: Value,
        timeout: Duration,
    ) -> Result<Value, TransportError> {
        match tokio::time::timeout(timeout + BACKSTOP, transport.call(request, timeout)).await {
            Ok(result) => result,
            Err(_) => Err(TransportError::Timeout),
        }
    }

    fn state_view(&self, cache: &Cache) -> Option<StateView> {
        let held = cache.status.as_ref()?;
        let status = &held.status;
        Some(StateView {
            enabled: true,
            state: status.state,
            holder: status.holder.clone(),
            epoch: status.epoch.clone(),
            gen: status.gen,
            frame_age_ms: cache.frame.as_ref().map(|f| millis(f.age())),
            status_age_ms: millis(held.at.elapsed()),
            display: cache.frame.as_ref().and_then(|f| f.display.clone()),
            resume_available: self.tuning.resume_available,
            extra: status.extra.clone(),
        })
    }

    /// Move `latest` forward (never back); a newly adopted epoch retires the
    /// old one. Any advance drops the held image and the last no-image result.
    fn note_fence(cache: &mut Cache, epoch: &str, gen: u64, read: u64) {
        if cache.is_stale(epoch, gen, read) {
            return;
        }
        let advanced = match cache.latest.as_mut() {
            Some(latest) if latest.epoch == epoch => {
                let moved = gen > latest.gen;
                latest.gen = latest.gen.max(gen);
                moved
            }
            _ => {
                let adopted = Latest { epoch: epoch.to_string(), gen, adopted_at: cache.reads };
                if let Some(old) = cache.latest.replace(adopted) {
                    cache.retired.push_back(old.epoch);
                    if cache.retired.len() > RETIRED_EPOCHS {
                        cache.retired.pop_front();
                    }
                }
                true
            }
        };
        if advanced {
            cache.newest_captured_ms = None;
            cache.last_attempt = None;
            if cache.frame.as_ref().is_some_and(|f| f.epoch != epoch || f.gen != gen) {
                cache.frame = None;
            }
            if cache.status.as_ref().is_some_and(|s| s.status.epoch != epoch || s.status.gen != gen) {
                cache.status = None;
            }
        }
    }

    async fn fetch_status(self: Arc<Self>) -> Result<StateView, DesktopError> {
        let ticket = self.lock().ticket();
        let request = json!({"id": "s", "op": "status"});
        let reply = self.call(&self.observe, request, self.tuning.status_timeout).await.map_err(|e| unavailable(&e))?;
        let status = parse_status(&reply)?;
        let mut cache = self.lock();
        if !cache.accepts(ticket, &status.epoch, status.gen) {
            return Err(DesktopError::Superseded);
        }
        Self::note_fence(&mut cache, &status.epoch, status.gen, ticket.read);
        if cache.frame.as_ref().is_some_and(|f| f.state != status.state) {
            cache.frame = None;
            cache.last_attempt = None;
        }
        cache.last_known_state = Some(status.state);
        cache.status = Some(CachedStatus { status, at: Instant::now() });
        self.state_view(&cache).ok_or(DesktopError::Superseded)
    }

    async fn fetch_frame(self: Arc<Self>) -> Result<FrameOutcome, DesktopError> {
        let ticket = self.lock().ticket();
        let request = json!({"id": "o", "op": "view_frame", "max_w": MAX_W});
        // The daemon reports the capture's age on its monotonic clock when it
        // replies; adding the whole round trip on top never understates it.
        let sent = Instant::now();
        let result = match self.call(&self.observe, request, self.tuning.frame_timeout).await {
            Ok(reply) => parse_frame_reply(&reply),
            Err(error) => Err(unavailable(&error)),
        };
        let mut cache = self.lock();
        let outcome = match result {
            Ok(reply) => Self::apply_frame(&mut cache, ticket, reply, sent),
            Err(DesktopError::Refused { code, retry_after_ms }) => {
                let absent = match code.as_str() {
                    "draining" => Some(("draining", Some(DeskState::Draining))),
                    "capture_cancelled" => Some(("capture_cancelled", cache.last_known_state)),
                    // A capture helper's death is unproven: no frames until the owner resets.
                    "uncontained" => Some(("uncontained", cache.last_known_state)),
                    _ => None,
                };
                if cache.seq == ticket.seq {
                    if absent.is_some() {
                        cache.frame = None;
                    }
                    if let Some(ms) = retry_after_ms {
                        cache.next_allowed = Some(Instant::now() + Duration::from_millis(ms.min(60_000)));
                    }
                }
                match absent {
                    Some((reason, state)) => Ok(FrameOutcome::Absent { state, reason }),
                    None => Err(DesktopError::Refused { code, retry_after_ms }),
                }
            }
            Err(other) => Err(other),
        };
        if cache.seq == ticket.seq
            && cache.control_inflight == 0
            && !matches!(outcome, Ok(FrameOutcome::Frame(_)) | Err(DesktopError::Superseded))
        {
            cache.last_attempt = Some(outcome.clone());
        }
        outcome
    }

    fn apply_frame(
        cache: &mut Cache,
        ticket: Ticket,
        reply: FrameReply,
        sent: Instant,
    ) -> Result<FrameOutcome, DesktopError> {
        if !cache.accepts(ticket, &reply.epoch, reply.gen) {
            return Err(DesktopError::Superseded);
        }
        Self::note_fence(cache, &reply.epoch, reply.gen, ticket.read);
        cache.last_known_state = Some(reply.state);
        if cache.status.as_ref().is_some_and(|s| {
            s.status.state != reply.state || s.status.epoch != reply.epoch || s.status.gen != reply.gen
        }) {
            cache.status = None;
        }
        let Some(frame) = reply.frame else {
            cache.frame = None;
            cache.last_attempt = None;
            return Ok(FrameOutcome::Absent { state: Some(reply.state), reason: "no_display" });
        };
        let captured_at_ms = reply.captured_at_ms.unwrap_or_default();
        if cache.newest_captured_ms.is_some_and(|newest| captured_at_ms < newest) {
            return Err(DesktopError::Superseded);
        }
        cache.newest_captured_ms = Some(captured_at_ms);
        cache.last_attempt = None;
        let held = CachedFrame {
            jpeg: Bytes::from(frame.jpeg),
            width: frame.width,
            height: frame.height,
            epoch: reply.epoch,
            gen: reply.gen,
            state: reply.state,
            display: reply.display,
            captured_at_ms,
            at: sent,
            // Captured at most this long before the daemon replied, and the reply came after `sent`.
            prior: Duration::from_millis(reply.age_ms.unwrap_or(u64::MAX).min(MAX_REPORTED_AGE_MS)),
        };
        let view = held.view();
        cache.frame = Some(held);
        Ok(FrameOutcome::Frame(view))
    }

    /// After a Stop/Resume whose outcome is unknown: read the state instead
    /// of guessing.
    async fn observe_after_unknown(&self) -> Option<Status> {
        let read = self.lock().ticket().read;
        let request = json!({"id": "s", "op": "status"});
        let reply = self.call(&self.control, request, self.tuning.status_timeout).await.ok()?;
        let status = parse_status(&reply).ok()?;
        Self::note_fence(&mut self.lock(), &status.epoch, status.gen, read);
        Some(status)
    }

    async fn do_stop(self: Arc<Self>) -> Result<StopOutcome, DesktopError> {
        let request = json!({"id": "o", "op": "stop"});
        match self.call(&self.control, request, self.tuning.stop_timeout).await {
            Ok(reply) => {
                check_ok(&reply)?;
                let state = reply
                    .get("state")
                    .and_then(Value::as_str)
                    .and_then(DeskState::parse)
                    .ok_or_else(|| DesktopError::Unavailable("unexpected desktop reply: state".into()))?;
                self.lock().last_known_state = Some(state);
                Ok(StopOutcome {
                    state,
                    persisted: reply.get("persisted").and_then(Value::as_bool),
                    draining: state == DeskState::Draining,
                    uncontained: reply.get("uncontained").cloned(),
                    reconciled: false,
                })
            }
            Err(TransportError::NotSent(why)) => Err(DesktopError::Unavailable(why)),
            Err(_) => match self.observe_after_unknown().await {
                Some(status) if status.state == DeskState::Stopped => {
                    self.lock().last_known_state = Some(DeskState::Stopped);
                    Ok(StopOutcome {
                        state: DeskState::Stopped,
                        persisted: status.extra.get("persist_ok").and_then(Value::as_bool),
                        draining: false,
                        uncontained: status.extra.get("uncontained").cloned(),
                        reconciled: true,
                    })
                }
                Some(status) => Err(DesktopError::UnknownOutcome { observed: Some(status.state) }),
                None => Err(DesktopError::UnknownOutcome { observed: None }),
            },
        }
    }

    async fn do_resume(self: Arc<Self>, epoch: String, gen: u64) -> Result<ResumeOutcome, DesktopError> {
        let request = json!({"id": "o", "op": "reset", "ctl": {"epoch": epoch, "gen": gen}});
        match self.call(&self.control, request, self.tuning.reset_timeout).await {
            Ok(reply) => match check_ok(&reply) {
                Ok(()) => {
                    let state = reply
                        .get("state")
                        .and_then(Value::as_str)
                        .and_then(DeskState::parse)
                        .ok_or_else(|| DesktopError::Unavailable("unexpected desktop reply: state".into()))?;
                    self.lock().last_known_state = Some(state);
                    Ok(ResumeOutcome { state })
                }
                Err(DesktopError::Refused { code, .. }) if code == "stale_owner_request" => Err(DesktopError::Stale),
                Err(other) => Err(other),
            },
            Err(TransportError::NotSent(why)) => Err(DesktopError::Unavailable(why)),
            // Never claim success and never retry a reset on a guess.
            Err(_) => {
                Err(DesktopError::UnknownOutcome { observed: self.observe_after_unknown().await.map(|s| s.state) })
            }
        }
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// The handle the routes use. Cheap to clone; off when not configured.
#[derive(Clone, Default)]
pub struct DesktopService {
    core: Option<Arc<Core>>,
}

impl DesktopService {
    /// The feature is off.
    pub fn disabled() -> Self {
        Self { core: None }
    }

    /// `observe` carries status and frame calls; `control` carries Stop,
    /// Resume and their reconciliation. Keep them separate transports so a
    /// hung observer can never queue a Stop.
    pub fn new(observe: Arc<dyn DesktopTransport>, control: Arc<dyn DesktopTransport>, tuning: Tuning) -> Self {
        Self {
            core: Some(Arc::new(Core {
                observe,
                control,
                tuning,
                cache: Mutex::new(Cache::default()),
                status_flight: Arc::new(Flight::new()),
                frame_flight: Arc::new(Flight::new()),
                control_slots: Arc::new(Semaphore::new(CONTROL_SLOTS)),
            })),
        }
    }

    /// Is the feature configured?
    pub fn enabled(&self) -> bool {
        self.core.is_some()
    }

    /// Can this server Resume? (Never without a configured desktop.)
    pub fn resume_available(&self) -> bool {
        self.core.as_ref().is_some_and(|core| core.tuning.resume_available)
    }

    fn core(&self) -> Result<&Arc<Core>, DesktopError> {
        self.core.as_ref().ok_or(DesktopError::Disabled)
    }

    /// Current state, from a shared status call at most every `status_ttl`.
    pub async fn state(&self) -> Result<StateView, DesktopError> {
        let core = self.core()?;
        for _ in 0..2 {
            {
                let cache = core.lock();
                if cache.control_inflight > 0 {
                    return Err(DesktopError::ControlInProgress);
                }
                if cache.status.as_ref().is_some_and(|s| s.at.elapsed() < core.tuning.status_ttl) {
                    if let Some(view) = core.state_view(&cache) {
                        return Ok(view);
                    }
                }
            }
            let worker = core.clone();
            let joined = core.status_flight.join_or_start(move || Some(worker.fetch_status()));
            let Some(rx) = joined else { continue };
            match Flight::wait(rx).await {
                Some(Err(DesktopError::Superseded)) => continue,
                Some(result) => return result,
                None => return Err(DesktopError::Unavailable("the status call was lost".into())),
            }
        }
        Err(DesktopError::Superseded)
    }

    /// The current frame: one shared capture at most per `min_frame_interval`,
    /// started only by a request, never older than `max_frame_age`.
    pub async fn frame(&self) -> Result<FrameOutcome, DesktopError> {
        let core = self.core()?;
        {
            let cache = core.lock();
            if cache.control_inflight > 0 {
                return Ok(FrameOutcome::Absent { state: cache.last_known_state, reason: "control_in_progress" });
            }
            if let Some(frame) = cache.frame.as_ref().filter(|f| f.age() < core.tuning.min_frame_interval) {
                return Ok(FrameOutcome::Frame(frame.view()));
            }
        }
        let worker = core.clone();
        let gate = core.clone();
        let joined = core.frame_flight.join_or_start(move || {
            let mut cache = gate.lock();
            let now = Instant::now();
            let too_soon = cache.last_fetch_start.is_some_and(|t| t.elapsed() < gate.tuning.min_frame_interval)
                || cache.next_allowed.is_some_and(|t| t > now);
            if too_soon || cache.control_inflight > 0 {
                return None;
            }
            cache.last_fetch_start = Some(now);
            Some(worker.fetch_frame())
        });
        let result = match joined {
            Some(rx) => Flight::wait(rx)
                .await
                .unwrap_or_else(|| Err(DesktopError::Unavailable("the frame call was lost".into()))),
            None => {
                // Rate gate: serve what the last attempt produced, nothing older than the limit.
                let cache = core.lock();
                if let Some(frame) = cache.frame.as_ref().filter(|f| f.age() < core.tuning.max_frame_age) {
                    return Ok(FrameOutcome::Frame(frame.view()));
                }
                return cache
                    .last_attempt
                    .clone()
                    .unwrap_or(Ok(FrameOutcome::Absent { state: cache.last_known_state, reason: "rate_limited" }));
            }
        };
        match result {
            Err(DesktopError::Superseded) => {
                Ok(FrameOutcome::Absent { state: core.lock().last_known_state, reason: "superseded" })
            }
            other => other,
        }
    }

    fn begin_control(core: &Arc<Core>) -> Result<(OwnedSemaphorePermit, ControlGuard), DesktopError> {
        let permit = core.control_slots.clone().try_acquire_owned().map_err(|_| DesktopError::Busy)?;
        let mut cache = core.lock();
        cache.control_inflight += 1;
        cache.invalidate();
        drop(cache);
        Ok((permit, ControlGuard(core.clone())))
    }

    /// Stop the desktop. Runs on the control transport in its own task (a
    /// client hang-up cannot cancel it) and never waits on status or frames.
    pub async fn stop(&self) -> Result<StopOutcome, DesktopError> {
        let core = self.core()?;
        let (permit, guard) = Self::begin_control(core)?;
        let worker = core.clone();
        let task = tokio::spawn(async move {
            let _held = (permit, guard);
            worker.do_stop().await
        });
        task.await.unwrap_or_else(|_| Err(DesktopError::Unavailable("the stop call was lost".into())))
    }

    /// Reset to free with the epoch/gen the owner observed. Never retried.
    pub async fn resume(&self, epoch: String, gen: u64) -> Result<ResumeOutcome, DesktopError> {
        let core = self.core()?;
        if !core.tuning.resume_available {
            return Err(DesktopError::ResumeUnavailable);
        }
        let (permit, guard) = Self::begin_control(core)?;
        let worker = core.clone();
        let task = tokio::spawn(async move {
            let _held = (permit, guard);
            worker.do_resume(epoch, gen).await
        });
        task.await.unwrap_or_else(|_| Err(DesktopError::Unavailable("the resume call was lost".into())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::wire::Frame;

    fn reply(epoch: &str, gen: u64, captured_at_ms: i64, display: &str) -> FrameReply {
        FrameReply {
            frame: Some(Frame { jpeg: vec![0xFF, 0xD8, gen as u8], width: 10, height: 10 }),
            state: DeskState::Agent,
            holder: None,
            epoch: epoch.into(),
            gen,
            display: Some(Display { instance_id: display.into(), name: ":99".into() }),
            captured_at_ms: Some(captured_at_ms),
            age_ms: Some(0),
        }
    }

    /// Apply a frame from a read that starts now, under Stop/Resume sequence `seq`.
    fn apply(cache: &mut Cache, seq: u64, reply: FrameReply) -> Result<FrameOutcome, DesktopError> {
        let ticket = Ticket { seq, read: cache.ticket().read };
        Core::apply_frame(cache, ticket, reply, Instant::now())
    }

    fn held(cache: &Cache) -> Option<(String, u64, String)> {
        cache
            .frame
            .as_ref()
            .map(|f| (f.epoch.clone(), f.gen, f.display.clone().map(|d| d.instance_id).unwrap_or_default()))
    }

    #[test]
    fn answers_never_go_backwards_in_epoch_gen_or_capture_time() {
        let mut cache = Cache::default();
        // A daemon restart: the unseen epoch is newer and retires the first one.
        assert!(apply(&mut cache, 0, reply("e0", 9, 1_000, "d1")).is_ok());
        assert!(apply(&mut cache, 0, reply("e1", 6, 2_000, "d1")).is_ok());
        // An older generation that finishes late is rejected and changes nothing.
        assert_eq!(apply(&mut cache, 0, reply("e1", 5, 3_000, "d1")).err(), Some(DesktopError::Superseded));
        assert_eq!(held(&cache), Some(("e1".into(), 6, "d1".into())));
        // Same for a retired epoch, even with a higher gen and a later capture time.
        assert_eq!(apply(&mut cache, 0, reply("e0", 99, 9_000, "d1")).err(), Some(DesktopError::Superseded));
        // Within one generation, an older capture is a late completion.
        assert!(apply(&mut cache, 0, reply("e1", 6, 2_500, "d1")).is_ok());
        assert_eq!(apply(&mut cache, 0, reply("e1", 6, 2_100, "d1")).err(), Some(DesktopError::Superseded));
        assert_eq!(cache.frame.as_ref().map(|f| f.captured_at_ms), Some(2_500));
        // A newer generation replaces the frame, and its (older-looking) clock restarts the capture fence.
        assert!(apply(&mut cache, 0, reply("e1", 7, 100, "d1")).is_ok());
        assert_eq!(held(&cache), Some(("e1".into(), 7, "d1".into())));
    }

    #[test]
    fn a_display_identity_change_replaces_the_frame_and_the_old_identity_cannot_return() {
        let mut cache = Cache::default();
        assert!(apply(&mut cache, 0, reply("e1", 6, 1_000, "old")).is_ok());
        assert!(apply(&mut cache, 0, reply("e1", 6, 2_000, "new")).is_ok());
        assert_eq!(held(&cache), Some(("e1".into(), 6, "new".into())));
        // A capture of the old display that completes late is older, so it is dropped.
        assert_eq!(apply(&mut cache, 0, reply("e1", 6, 1_500, "old")).err(), Some(DesktopError::Superseded));
        assert_eq!(held(&cache), Some(("e1".into(), 6, "new".into())));
    }

    #[test]
    fn a_stop_or_resume_invalidates_and_discards_reads_that_began_before_it() {
        let mut cache = Cache::default();
        let before = cache.seq;
        assert!(apply(&mut cache, before, reply("e1", 6, 1_000, "d")).is_ok());
        cache.invalidate();
        assert!(cache.frame.is_none() && cache.status.is_none());
        assert_eq!(apply(&mut cache, before, reply("e1", 6, 5_000, "d")).err(), Some(DesktopError::Superseded));
        assert!(cache.frame.is_none());
        // While a Stop/Resume is running nothing is accepted either.
        cache.control_inflight = 1;
        let now = cache.seq;
        assert_eq!(apply(&mut cache, now, reply("e1", 6, 5_000, "d")).err(), Some(DesktopError::Superseded));
    }

    #[test]
    fn a_frame_with_no_display_clears_the_held_image() {
        let mut cache = Cache::default();
        assert!(apply(&mut cache, 0, reply("e1", 6, 1_000, "d")).is_ok());
        let mut none = reply("e1", 6, 2_000, "d");
        none.frame = None;
        none.display = None;
        none.state = DeskState::Stopped;
        assert!(matches!(apply(&mut cache, 0, none), Ok(FrameOutcome::Absent { state: Some(DeskState::Stopped), .. })));
        assert!(cache.frame.is_none());
    }

    #[test]
    fn a_late_reply_from_an_old_daemon_never_displaces_a_newer_one() {
        // The old daemon (never seen before) answers late: a read that began
        // before the new epoch was adopted cannot adopt its own epoch.
        let mut cache = Cache::default();
        let old_read = Ticket { seq: 0, read: cache.ticket().read };
        assert!(apply(&mut cache, 0, reply("new", 1, 5_000, "d2")).is_ok());
        assert_eq!(
            Core::apply_frame(&mut cache, old_read, reply("old", 5, 4_000, "d1"), Instant::now()).err(),
            Some(DesktopError::Superseded)
        );
        assert_eq!(held(&cache), Some(("new".into(), 1, "d2".into())));
        assert!(!cache.is_stale("new", 1, cache.reads + 1), "the current daemon is still accepted");
        // Start order is not observation order: the adopting read started
        // first, the old one second, and both started before the adoption.
        let mut cache = Cache::default();
        let adopting = Ticket { seq: 0, read: cache.ticket().read };
        let old_read = Ticket { seq: 0, read: cache.ticket().read };
        assert!(Core::apply_frame(&mut cache, adopting, reply("new", 1, 5_000, "d2"), Instant::now()).is_ok());
        assert_eq!(
            Core::apply_frame(&mut cache, old_read, reply("old", 5, 4_000, "d1"), Instant::now()).err(),
            Some(DesktopError::Superseded)
        );
        assert_eq!(held(&cache), Some(("new".into(), 1, "d2".into())));
        // The other order: the old answer lands first. A restart's answer from a
        // read that was already running is not trusted; the next read adopts it.
        let mut cache = Cache::default();
        let old_read = Ticket { seq: 0, read: cache.ticket().read };
        let new_read = Ticket { seq: 0, read: cache.ticket().read };
        assert!(Core::apply_frame(&mut cache, old_read, reply("old", 5, 4_000, "d1"), Instant::now()).is_ok());
        assert_eq!(
            Core::apply_frame(&mut cache, new_read, reply("new", 1, 5_000, "d2"), Instant::now()).err(),
            Some(DesktopError::Superseded)
        );
        assert!(apply(&mut cache, 0, reply("new", 1, 5_000, "d2")).is_ok());
        assert_eq!(held(&cache), Some(("new".into(), 1, "d2".into())));
        // ... and the old epoch is retired for good, even from a later read.
        assert!(cache.is_stale("old", 99, cache.reads + 1));
    }

    #[test]
    fn the_rate_limit_fallback_never_holds_an_image() {
        let mut cache = Cache::default();
        assert!(apply(&mut cache, 0, reply("e1", 5, 1_000, "d")).is_ok());
        assert!(cache.frame.is_some() && cache.last_attempt.is_none());
        // A newer generation seen anywhere drops the image.
        let later = cache.ticket().read;
        Core::note_fence(&mut cache, "e1", 6, later);
        assert!(cache.frame.is_none() && cache.last_attempt.is_none());
    }

    #[test]
    fn a_shared_older_capture_reports_the_daemon_age_on_top_of_the_round_trip() {
        let mut cache = Cache::default();
        let mut shared = reply("e1", 5, 1_000, "d");
        shared.age_ms = Some(200);
        let Ok(FrameOutcome::Frame(view)) = apply(&mut cache, 0, shared) else { panic!("frame") };
        assert!(view.age_ms >= 200, "{}", view.age_ms);
    }
}
