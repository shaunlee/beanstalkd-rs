//! The engine actor: the sole owner and caller of the `Engine` (and, with
//! `-b`, of the write-ahead log). Connection tasks reach it through
//! `EngineHandle`, an unbounded channel of `EngineMsg` (sending never blocks);
//! replies return over each connection's tokio unbounded channel.
//!
//! Placement (docs/DESIGN.md §3): with `-b`, a dedicated OS thread fed by a std
//! channel and woken by `recv_timeout` at the earliest of the engine's next
//! deadline and the next interval fsync, so file I/O never runs on a tokio
//! worker. Without `-b` it does no I/O and runs as a tokio task, because the
//! thread's two cross-thread wake-ups per command cost 9-17% throughput on the
//! P0 benchmarks. Both loops run the same step (`Actor::on_message` /
//! `Actor::on_timer`).
//!
//! Time (docs/PLAN.md §4.2.1, docs/DESIGN.md §4.1): `now` for every engine
//! call is the wall clock captured at startup plus the monotonic time elapsed
//! since, read right before the call, and every call is followed by
//! `tick(now)` (this resolves DEADLINE_SOON after a handle, docs/COMPAT.md
//! engine item 5). Messages are processed one at a time, each with its own
//! tick; replies are released per batch of already-queued messages.
//!
//! Write before reply (docs/PLAN.md §4.2.4): the journal entries of a batch
//! are committed to the WAL (one fsync with `-f0`: group commit) before any of
//! the batch's replies is released. A WAL error is fatal: pending replies are
//! dropped and the process exits (fail-stop, docs/COMPAT.md D5).
//!
//! Pipelining: a connection hands over the commands it has already received
//! as one `Pipeline`. They run one by one, each only after the previous one
//! was answered, so a blocked reserve holds back the ones behind it
//! (docs/DESIGN.md §6).

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::{mpsc as tokio_mpsc, oneshot};

use bstk_engine::{BinlogStats, ConnId, Engine, JournalEntry, Nanos, Outbox, Snapshot};
use bstk_proto::{Command, MAX_TUBE_NAME_LEN, PutRejection, Response};
use bstk_store::{SyncPolicy, Wal, WalError};

/// Exit status after a WAL write, fsync or compaction error (fail-stop).
pub const EXIT_WAL_FAILURE: i32 = 20;

/// Upper bound on one wait, so a far-away deadline (e.g. a `u32::MAX`
/// second delay) never has to be represented as an `Instant`. Waking up
/// early is harmless: `tick` returns at once when nothing is due.
const MAX_WAIT: Duration = Duration::from_secs(3600);

/// A batch of the actor task ends at this many messages or replies, which
/// bounds how long its first reply waits for the last.
const TASK_BATCH_LIMIT: usize = 64;

/// The same for the actor thread with `-f0`, where the fsync dominates: every
/// waiting connection should share it.
const FSYNC_BATCH_LIMIT: usize = 1024;

/// The actor thread without an fsync per commit releases replies after every
/// message: holding them back idles the tokio workers (0.82x at 10
/// connections with a limit of 64; docs/BENCH.md "Group commit").
const THREAD_BATCH_LIMIT: usize = 1;

/// One input of a [`EngineMsg::Pipeline`], as in the messages of the same
/// names. Every input but `PutStarted` gets exactly one reply.
pub enum Piped {
    Command(Command),
    PutStarted { too_big: bool },
    PutRejected(PutRejection),
}

pub enum EngineMsg {
    /// A new connection was accepted. Must be sent before that connection's
    /// first `Command`, on the same channel, so ordering is preserved.
    Connect {
        conn: ConnId,
        reply_tx: tokio_mpsc::UnboundedSender<Response>,
    },
    Command {
        conn: ConnId,
        cmd: Command,
    },
    PutStarted {
        conn: ConnId,
        too_big: bool,
    },
    PutRejected {
        conn: ConnId,
        why: PutRejection,
    },
    /// Several inputs of one connection, sent only when it is owed no reply.
    /// Not supported in cluster mode (`EngineHandle::pipelines`).
    Pipeline {
        conn: ConnId,
        inputs: VecDeque<Piped>,
    },
    /// The connection's socket reached EOF while a reply was outstanding
    /// (or has already reached EOF and another command was just
    /// dispatched). A no-op unless the connection is currently blocked in
    /// reserve.
    HalfClose {
        conn: ConnId,
    },
    Disconnect {
        conn: ConnId,
    },
    SetDraining(bool),
    /// The HTTP listener wants a monitoring snapshot with at most `max_tubes`
    /// tubes (`Engine::snapshot_limited`: no state change, work bounded by
    /// `max_tubes`).
    Snapshot {
        max_tubes: usize,
        reply: oneshot::Sender<Snapshot>,
    },
    /// SIGINT / SIGTERM: sync the WAL (unless `-F`), acknowledge on `done`
    /// and stop. Messages queued behind it are never processed.
    Shutdown {
        done: oneshot::Sender<()>,
    },
}

/// Handle used by connection tasks and the signal handlers to reach the
/// engine actor. Cheap to clone; sending never blocks (unbounded), so a
/// slow or wedged connection can never stall the engine, and it can be
/// called from async code (including `Drop`).
#[derive(Clone)]
pub enum EngineHandle {
    Thread(mpsc::Sender<EngineMsg>),
    Task(tokio_mpsc::UnboundedSender<EngineMsg>),
    /// The cluster actor, which numbers and replicates inputs one by one.
    Cluster(tokio_mpsc::UnboundedSender<EngineMsg>),
}

#[derive(Debug)]
pub struct EngineGone;

impl EngineHandle {
    pub fn send(&self, msg: EngineMsg) -> Result<(), EngineGone> {
        match self {
            EngineHandle::Thread(tx) => tx.send(msg).map_err(|_| EngineGone),
            EngineHandle::Task(tx) | EngineHandle::Cluster(tx) => {
                tx.send(msg).map_err(|_| EngineGone)
            }
        }
    }

    pub fn pipelines(&self) -> bool {
        !matches!(self, EngineHandle::Cluster(_))
    }
}

/// The server's time source: wall-clock nanoseconds since the Unix epoch,
/// captured once at startup, plus monotonic time elapsed since then. Time
/// never goes backwards while the process runs, and job times written to
/// the binlog stay meaningful across restarts.
#[derive(Debug, Clone, Copy)]
pub struct Clock {
    anchor: Nanos,
    start: Instant,
}

impl Clock {
    pub fn start() -> Clock {
        // A clock set before 1970 gives 0 (the engine only needs a start
        // point); nanoseconds fit in u64 until the year 2554.
        let anchor = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        Clock {
            anchor,
            start: Instant::now(),
        }
    }

    pub fn now(&self) -> Nanos {
        let elapsed = u64::try_from(self.start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.anchor.saturating_add(elapsed)
    }

    /// The `Instant` at which `now()` reaches `at`, capped at `MAX_WAIT` from now
    /// so a far deadline never overflows an `Instant`.
    pub(crate) fn instant_at(&self, at: Nanos) -> Instant {
        let now = Instant::now();
        let cap = now + MAX_WAIT;
        self.start
            .checked_add(Duration::from_nanos(at.saturating_sub(self.anchor)))
            .map_or(cap, |t| t.min(cap))
    }
}

/// What the actor needs from the write-ahead log; implemented by
/// `bstk_store::Wal` (see its docs for the contract) and by a fake in the
/// unit tests below.
pub trait Log: Send + 'static {
    fn reserve_put(&mut self, tube_len: usize, body_len: usize) -> bool;
    fn stage(&mut self, entries: &[JournalEntry]) -> Result<(), WalError>;
    fn commit(&mut self) -> Result<(), WalError>;
    fn sync_if_due(&mut self, now: Instant) -> Result<(), WalError>;
    fn maintain(&mut self) -> Result<(), WalError>;
    fn stats(&self) -> BinlogStats;
}

impl Log for Wal {
    fn reserve_put(&mut self, tube_len: usize, body_len: usize) -> bool {
        Wal::reserve_put(self, tube_len, body_len)
    }
    fn stage(&mut self, entries: &[JournalEntry]) -> Result<(), WalError> {
        Wal::stage(self, entries)
    }
    fn commit(&mut self) -> Result<(), WalError> {
        Wal::commit(self)
    }
    fn sync_if_due(&mut self, now: Instant) -> Result<(), WalError> {
        Wal::sync_if_due(self, now)
    }
    fn maintain(&mut self) -> Result<(), WalError> {
        Wal::maintain(self)
    }
    fn stats(&self) -> BinlogStats {
        Wal::stats(self)
    }
}

struct Binlog<L> {
    log: L,
    policy: SyncPolicy,
    /// A put reservation was made since the last `stage`; the next
    /// `stage` must run (even with no entries) to consume or release it.
    reserved: bool,
    /// Something was staged since the last `commit`.
    uncommitted: bool,
    /// `records_written` as of the last write, to detect new writes
    /// (compaction moves included).
    records_written: u64,
    /// With `SyncPolicy::Interval`: when to call `sync_if_due` if no
    /// further write does it first (last write + interval).
    sync_at: Option<Instant>,
}

struct Conn {
    reply_tx: tokio_mpsc::UnboundedSender<Response>,
    /// Inputs of its `Pipeline` that have not run yet: the one before them is
    /// still waiting for its reply.
    queue: VecDeque<Piped>,
    /// Sticky, for reserves still in `queue` when the EOF was seen.
    half_closed: bool,
}

pub struct Actor<L> {
    clock: Clock,
    engine: Engine,
    binlog: Option<Binlog<L>>,
    conns: HashMap<ConnId, Conn>,
    /// Connections with a non-empty `queue`.
    queued_conns: usize,
    outbox: Outbox,
    journal: Vec<JournalEntry>,
    /// Mirrors the engine's drain mode (a draining put makes no
    /// reservation, as in prot.c where `drain_mode` is checked before
    /// `walresvput`).
    draining: bool,
}

impl<L: Log> Actor<L> {
    /// `engine` must have been created with `EngineConfig::journal` equal
    /// to `log.is_some()`. Pushes the log's stats into the engine.
    pub fn new(clock: Clock, mut engine: Engine, log: Option<(L, SyncPolicy)>) -> Self {
        let binlog = log.map(|(log, policy)| {
            let stats = log.stats();
            engine.set_binlog_stats(stats);
            Binlog {
                log,
                policy,
                reserved: false,
                uncommitted: false,
                records_written: stats.records_written,
                sync_at: None,
            }
        });
        Actor {
            clock,
            engine,
            binlog,
            conns: HashMap::new(),
            queued_conns: 0,
            outbox: Vec::new(),
            journal: Vec::new(),
            draining: false,
        }
    }

    pub fn spawn(self, runtime: &tokio::runtime::Handle) -> std::io::Result<EngineHandle> {
        if self.binlog.is_some() {
            let (tx, rx) = mpsc::channel();
            std::thread::Builder::new()
                .name("engine".to_owned())
                .spawn(move || self.run(rx))?;
            Ok(EngineHandle::Thread(tx))
        } else {
            let (tx, rx) = tokio_mpsc::unbounded_channel();
            runtime.spawn(self.run_task(rx));
            Ok(EngineHandle::Task(tx))
        }
    }

    /// The task loop (no WAL). The timer is re-armed only when the
    /// engine's next deadline changes (most messages leave it unchanged).
    ///
    /// Drains the queued messages up to `TASK_BATCH_LIMIT` per wake-up
    /// (DESIGN.md §3: still ticking after each).
    async fn run_task(mut self, mut rx: tokio_mpsc::UnboundedReceiver<EngineMsg>) {
        debug_assert!(self.binlog.is_none());
        let sleep = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(sleep);
        let mut armed: Option<Nanos> = None;
        loop {
            let deadline = self.engine.next_deadline();
            if deadline != armed {
                if let Some(at) = deadline {
                    sleep
                        .as_mut()
                        .reset(tokio::time::Instant::from_std(self.clock.instant_at(at)));
                }
                armed = deadline;
            }
            let first = tokio::select! {
                msg = rx.recv() => match msg {
                    Some(msg) => msg,
                    None => return,
                },
                () = &mut sleep, if armed.is_some() => {
                    // Re-arm on the next iteration even if the deadline
                    // is unchanged (it may have been capped).
                    armed = None;
                    if let Err(e) = self.on_timer() {
                        fail_stop(&e);
                    }
                    continue;
                }
            };
            match self.batch(first, TASK_BATCH_LIMIT, || rx.try_recv().ok()) {
                Ok(None) => {}
                Ok(Some(done)) => {
                    let _ = done.send(());
                    return;
                }
                Err(e) => fail_stop(&e),
            }
        }
    }

    fn run(mut self, rx: mpsc::Receiver<EngineMsg>) {
        let limit = match self.binlog.as_ref().map(|b| b.policy) {
            Some(SyncPolicy::Always) => FSYNC_BATCH_LIMIT,
            _ => THREAD_BATCH_LIMIT,
        };
        loop {
            let res = match self.recv(&rx) {
                Ok(msg) => self.batch(msg, limit, || rx.try_recv().ok()),
                Err(RecvTimeoutError::Timeout) => self.on_timer().map(|()| None),
                Err(RecvTimeoutError::Disconnected) => return,
            };
            match res {
                Ok(None) => {}
                Ok(Some(done)) => {
                    let _ = done.send(());
                    return;
                }
                Err(e) => fail_stop(&e),
            }
        }
    }

    /// Runs `first` and the messages `next` returns, then commits and
    /// delivers. On `Shutdown` (everything before it is committed and
    /// delivered, nothing behind it runs) returns its `done`. On error no
    /// reply of the batch is delivered.
    fn batch(
        &mut self,
        first: EngineMsg,
        limit: usize,
        mut next: impl FnMut() -> Option<EngineMsg>,
    ) -> Result<Option<oneshot::Sender<()>>, WalError> {
        self.outbox.clear();
        let mut msg = Some(first);
        let mut n = 0;
        while let Some(m) = msg {
            if let EngineMsg::Shutdown { done } = m {
                self.commit_and_deliver()?;
                self.shutdown()?;
                return Ok(Some(done));
            }
            self.step(m)?;
            n += 1;
            msg = if n < limit && self.outbox.len() < limit {
                next()
            } else {
                None
            };
        }
        self.commit_and_deliver()?;
        Ok(None)
    }

    fn recv(&self, rx: &mpsc::Receiver<EngineMsg>) -> Result<EngineMsg, RecvTimeoutError> {
        match self.next_wait() {
            Some(wait) => rx.recv_timeout(wait),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        }
    }

    /// How long to wait for the next message: until the engine's next
    /// deadline or the next interval fsync, whichever is first; `None`
    /// means no timer.
    fn next_wait(&self) -> Option<Duration> {
        let engine = self
            .engine
            .next_deadline()
            .map(|at| Duration::from_nanos(at.saturating_sub(self.clock.now())).min(MAX_WAIT));
        let sync = self
            .binlog
            .as_ref()
            .and_then(|b| b.sync_at)
            .map(|at| at.saturating_duration_since(Instant::now()).min(MAX_WAIT));
        match (engine, sync) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    #[cfg(test)]
    fn on_message(&mut self, msg: EngineMsg) -> Result<(), WalError> {
        self.batch(msg, 1, || None).map(|_| ())
    }

    /// One message, then whatever queued pipeline inputs its replies
    /// unblocked.
    fn step(&mut self, msg: EngineMsg) -> Result<(), WalError> {
        let seen = self.outbox.len();
        if let EngineMsg::Pipeline { conn, inputs } = msg {
            if let Some(c) = self.conns.get_mut(&conn)
                && !inputs.is_empty()
            {
                debug_assert!(c.queue.is_empty());
                c.queue = inputs;
                self.queued_conns += 1;
                self.run_queued(conn)?;
            }
        } else {
            let now = self.clock.now();
            self.apply_engine_msg(now, msg);
            self.settle(now)?;
        }
        self.resume_pipelines(seen)
    }

    /// Runs the queued inputs unblocked by the replies from `outbox[seen]` on
    /// (their replies can unblock more).
    fn resume_pipelines(&mut self, mut seen: usize) -> Result<(), WalError> {
        while self.queued_conns > 0 && seen < self.outbox.len() {
            let conn = self.outbox[seen].0;
            seen += 1;
            self.run_queued(conn)?;
        }
        Ok(())
    }

    /// Runs `conn`'s queued inputs up to and including the first one that
    /// gets a reply; the reply, now or later, runs the next (`resume_pipelines`).
    fn run_queued(&mut self, conn: ConnId) -> Result<(), WalError> {
        loop {
            let Some(c) = self.conns.get_mut(&conn) else {
                return Ok(());
            };
            let half_closed = c.half_closed;
            let Some(input) = c.queue.pop_front() else {
                return Ok(());
            };
            if c.queue.is_empty() {
                self.queued_conns -= 1;
            }
            let now = self.clock.now();
            let replies = !matches!(input, Piped::PutStarted { .. });
            self.apply_engine_msg(
                now,
                match input {
                    Piped::Command(cmd) => EngineMsg::Command { conn, cmd },
                    Piped::PutStarted { too_big } => EngineMsg::PutStarted { conn, too_big },
                    Piped::PutRejected(why) => EngineMsg::PutRejected { conn, why },
                },
            );
            self.settle(now)?;
            if half_closed {
                self.engine.half_close(now, conn, &mut self.outbox);
                self.settle(now)?;
            }
            if replies {
                return Ok(());
            }
        }
    }

    /// The engine side effects of one message, with no tick, log or delivery.
    fn apply_engine_msg(&mut self, now: Nanos, msg: EngineMsg) {
        match msg {
            EngineMsg::Connect { conn, reply_tx } => {
                self.conns.insert(
                    conn,
                    Conn {
                        reply_tx,
                        queue: VecDeque::new(),
                        half_closed: false,
                    },
                );
                self.engine.connect(now, conn);
            }
            EngineMsg::Command { conn, cmd } => self.command(now, conn, cmd),
            EngineMsg::PutStarted { conn, too_big } => {
                self.engine.put_started(now, conn, too_big);
            }
            EngineMsg::PutRejected { conn, why } => {
                self.engine.put_rejected(now, conn, why, &mut self.outbox);
            }
            EngineMsg::HalfClose { conn } => {
                if let Some(c) = self.conns.get_mut(&conn) {
                    c.half_closed = true;
                }
                self.engine.half_close(now, conn, &mut self.outbox);
            }
            EngineMsg::Disconnect { conn } => {
                self.engine.disconnect(now, conn, &mut self.outbox);
                if self
                    .conns
                    .remove(&conn)
                    .is_some_and(|c| !c.queue.is_empty())
                {
                    self.queued_conns -= 1;
                }
            }
            EngineMsg::SetDraining(on) => {
                self.draining = on;
                self.engine.set_draining(on);
            }
            EngineMsg::Snapshot { max_tubes, reply } => {
                let _ = reply.send(self.engine.snapshot_limited(now, max_tubes));
            }
            EngineMsg::Pipeline { .. } => unreachable!("handled by `step`"),
            EngineMsg::Shutdown { .. } => unreachable!("handled by `batch`"),
        }
    }

    fn command(&mut self, now: Nanos, conn: ConnId, cmd: Command) {
        if let Command::Put { body, .. } = &cmd
            && !self.draining
            && let Some(b) = self.binlog.as_mut()
        {
            // The actor does not know the connection's used tube, so it
            // reserves for the longest name; `stage` releases the excess.
            if !b.log.reserve_put(MAX_TUBE_NAME_LEN, body.len()) {
                self.engine
                    .put_rejected(now, conn, PutRejection::OutOfMemory, &mut self.outbox);
                return;
            }
            b.reserved = true;
        }
        self.engine.handle(now, conn, cmd, &mut self.outbox);
    }

    pub fn on_timer(&mut self) -> Result<(), WalError> {
        let now = self.clock.now();
        self.outbox.clear();
        if let Some(b) = self.binlog.as_mut()
            && let Some(at) = b.sync_at
        {
            let t = Instant::now();
            if at <= t {
                b.sync_at = None;
                b.log.sync_if_due(t)?;
            }
        }
        self.settle(now)?;
        self.resume_pipelines(0)?;
        self.commit_and_deliver()
    }

    /// Ends one engine call: tick, then stage its journal in the log.
    /// Nothing is durable, and no reply may leave, before
    /// `commit_and_deliver`.
    fn settle(&mut self, now: Nanos) -> Result<(), WalError> {
        self.engine.tick(now, &mut self.outbox);
        let Some(b) = self.binlog.as_mut() else {
            return Ok(());
        };
        self.engine.take_journal(&mut self.journal);
        if self.journal.is_empty() && !b.reserved {
            return Ok(());
        }
        b.reserved = false;
        // Also runs with no entries: that releases the put reservation.
        b.log.stage(&self.journal)?;
        b.uncommitted = true;
        self.journal.clear();
        b.log.maintain()?;
        self.engine.set_binlog_stats(b.log.stats());
        Ok(())
    }

    fn commit_and_deliver(&mut self) -> Result<(), WalError> {
        if let Some(b) = self.binlog.as_mut()
            && b.uncommitted
        {
            b.uncommitted = false;
            b.log.commit()?;
            let written = b.log.stats().records_written;
            if written != b.records_written {
                b.records_written = written;
                if let SyncPolicy::Interval(every) = b.policy {
                    let t = Instant::now();
                    b.log.sync_if_due(t)?;
                    b.sync_at = t.checked_add(every);
                }
            }
        }
        deliver(&self.conns, &mut self.outbox);
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), WalError> {
        let Some(b) = self.binlog.as_mut() else {
            return Ok(());
        };
        match b.policy {
            SyncPolicy::Always | SyncPolicy::Never => Ok(()),
            // The store has no unconditional sync; a time one interval
            // ahead always passes its rate limit (it still skips the fsync
            // when nothing is unsynced).
            SyncPolicy::Interval(every) => {
                let now = Instant::now();
                b.log.sync_if_due(now.checked_add(every).unwrap_or(now))
            }
        }
    }
}

fn fail_stop(e: &WalError) -> ! {
    tracing::error!("binlog failure, exiting without sending pending replies: {e}");
    eprintln!("beanstalkd-rs: binlog failure: {e}");
    std::process::exit(EXIT_WAL_FAILURE);
}

/// Delivers (and removes) every reply in `outbox`, in order, to each
/// connection's reply channel. A missing or closed receiver (connection
/// already gone) is silently ignored: the engine must never block on, or
/// fail because of, a single connection.
fn deliver(conns: &HashMap<ConnId, Conn>, outbox: &mut Outbox) {
    for (conn, resp) in outbox.drain(..) {
        if let Some(c) = conns.get(&conn) {
            let _ = c.reply_tx.send(resp);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::sync::{Arc, Mutex};

    use bstk_engine::{EngineConfig, StaticSysInfo};
    use bytes::Bytes;

    #[derive(Debug, Clone, PartialEq)]
    enum Ev {
        Reserve(usize, usize),
        Stage(usize),
        Commit,
        Sync,
        Maintain,
    }

    #[derive(Clone, Default)]
    struct FakeLog {
        events: Arc<Mutex<Vec<Ev>>>,
        full: bool,
        fail_stage: bool,
        fail_commit: bool,
        written: u64,
    }

    impl Log for FakeLog {
        fn reserve_put(&mut self, tube_len: usize, body_len: usize) -> bool {
            self.events
                .lock()
                .unwrap()
                .push(Ev::Reserve(tube_len, body_len));
            !self.full
        }
        fn stage(&mut self, entries: &[JournalEntry]) -> Result<(), WalError> {
            self.events.lock().unwrap().push(Ev::Stage(entries.len()));
            if self.fail_stage {
                return Err(WalError::Io(std::io::Error::other("disk on fire")));
            }
            self.written += entries.len() as u64;
            Ok(())
        }
        fn commit(&mut self) -> Result<(), WalError> {
            self.events.lock().unwrap().push(Ev::Commit);
            if self.fail_commit {
                return Err(WalError::Io(std::io::Error::other("disk on fire")));
            }
            Ok(())
        }
        fn sync_if_due(&mut self, _now: Instant) -> Result<(), WalError> {
            self.events.lock().unwrap().push(Ev::Sync);
            Ok(())
        }
        fn maintain(&mut self) -> Result<(), WalError> {
            self.events.lock().unwrap().push(Ev::Maintain);
            Ok(())
        }
        fn stats(&self) -> BinlogStats {
            BinlogStats {
                records_written: self.written,
                ..BinlogStats::default()
            }
        }
    }

    struct Harness {
        actor: Actor<FakeLog>,
        events: Arc<Mutex<Vec<Ev>>>,
        rx: tokio_mpsc::UnboundedReceiver<Response>,
    }

    fn harness(log: FakeLog, journal: bool, policy: SyncPolicy) -> Harness {
        let clock = Clock::start();
        let cfg = EngineConfig {
            journal,
            ..EngineConfig::default()
        };
        let engine = Engine::new(clock.now(), cfg, Box::new(StaticSysInfo::default()));
        let events = log.events.clone();
        let mut actor = Actor::new(clock, engine, Some((log, policy)));
        let (reply_tx, rx) = tokio_mpsc::unbounded_channel();
        actor
            .on_message(EngineMsg::Connect { conn: 1, reply_tx })
            .unwrap();
        Harness { actor, events, rx }
    }

    fn put(body: &'static [u8]) -> EngineMsg {
        EngineMsg::Command {
            conn: 1,
            cmd: Command::Put {
                pri: 0,
                delay: 0,
                ttr: 60,
                body: Bytes::from_static(body),
            },
        }
    }

    fn events(h: &Harness) -> Vec<Ev> {
        std::mem::take(&mut *h.events.lock().unwrap())
    }

    #[test]
    fn put_reserves_for_the_longest_tube_then_appends_before_replying() {
        let mut h = harness(FakeLog::default(), true, SyncPolicy::Never);
        h.actor.on_message(put(b"hello")).unwrap();
        assert_eq!(
            events(&h),
            vec![
                Ev::Reserve(MAX_TUBE_NAME_LEN, 5),
                Ev::Stage(1),
                Ev::Maintain,
                Ev::Commit
            ]
        );
        assert_eq!(h.rx.try_recv().unwrap(), Response::Inserted(1));
    }

    #[test]
    fn failed_reservation_replies_out_of_memory_without_writing() {
        let log = FakeLog {
            full: true,
            ..FakeLog::default()
        };
        let mut h = harness(log, true, SyncPolicy::Never);
        h.actor.on_message(put(b"hello")).unwrap();
        assert_eq!(events(&h), vec![Ev::Reserve(MAX_TUBE_NAME_LEN, 5)]);
        assert_eq!(h.rx.try_recv().unwrap(), Response::OutOfMemory);
        h.actor
            .on_message(EngineMsg::Command {
                conn: 1,
                cmd: Command::StatsJob(1),
            })
            .unwrap();
        assert_eq!(h.rx.try_recv().unwrap(), Response::NotFound);
    }

    #[test]
    fn reservation_is_released_by_an_empty_stage() {
        // With journaling off the engine writes nothing, but the
        // reservation still has to be consumed by a `stage`.
        let mut h = harness(FakeLog::default(), false, SyncPolicy::Never);
        h.actor.on_message(put(b"x")).unwrap();
        assert_eq!(
            events(&h),
            vec![
                Ev::Reserve(MAX_TUBE_NAME_LEN, 1),
                Ev::Stage(0),
                Ev::Maintain,
                Ev::Commit
            ]
        );
        assert_eq!(h.rx.try_recv().unwrap(), Response::Inserted(1));
    }

    #[test]
    fn draining_put_makes_no_reservation() {
        let mut h = harness(FakeLog::default(), true, SyncPolicy::Never);
        h.actor.on_message(EngineMsg::SetDraining(true)).unwrap();
        h.actor.on_message(put(b"x")).unwrap();
        assert_eq!(events(&h), vec![]);
        assert_eq!(h.rx.try_recv().unwrap(), Response::Draining);
    }

    #[test]
    fn snapshot_is_read_only_and_touches_neither_log_nor_replies() {
        let mut h = harness(FakeLog::default(), true, SyncPolicy::Never);
        h.actor.on_message(put(b"hello")).unwrap();
        let _ = events(&h);
        let _ = h.rx.try_recv();
        let (reply, mut rx) = oneshot::channel();
        h.actor
            .on_message(EngineMsg::Snapshot {
                max_tubes: usize::MAX,
                reply,
            })
            .unwrap();
        let snap = rx.try_recv().unwrap();
        assert_eq!(snap.server.current_jobs_ready, 1);
        assert_eq!(snap.server.cmd_put, 1);
        assert_eq!(snap.server.cmd_stats, 0);
        assert_eq!(snap.server.current_connections, 1);
        assert_eq!(snap.tubes.len(), 1);
        assert_eq!(events(&h), vec![]);
        assert!(h.rx.try_recv().is_err(), "a snapshot sends no reply");
        let (reply, mut rx) = oneshot::channel();
        h.actor
            .on_message(EngineMsg::Snapshot {
                max_tubes: usize::MAX,
                reply,
            })
            .unwrap();
        let again = rx.try_recv().unwrap();
        assert_eq!(again.server.cmd_stats, 0);
        assert_eq!(again.tubes, snap.tubes);
        let (reply, mut rx) = oneshot::channel();
        h.actor
            .on_message(EngineMsg::Snapshot {
                max_tubes: 0,
                reply,
            })
            .unwrap();
        let limited = rx.try_recv().unwrap();
        assert_eq!(limited.server.current_tubes, 1);
        assert_eq!(limited.server.cmd_put, 1);
        assert_eq!(limited.server.cmd_stats, 0);
        assert!(limited.tubes.is_empty());
        let (reply, rx) = oneshot::channel();
        drop(rx);
        h.actor
            .on_message(EngineMsg::Snapshot {
                max_tubes: usize::MAX,
                reply,
            })
            .unwrap();
    }

    #[test]
    fn unjournaled_commands_do_not_touch_the_log() {
        let mut h = harness(FakeLog::default(), true, SyncPolicy::Never);
        h.actor
            .on_message(EngineMsg::Command {
                conn: 1,
                cmd: Command::Stats,
            })
            .unwrap();
        assert_eq!(events(&h), vec![]);
        assert!(h.rx.try_recv().is_ok());
    }

    #[test]
    fn stage_error_is_returned_and_the_reply_is_withheld() {
        let log = FakeLog {
            fail_stage: true,
            ..FakeLog::default()
        };
        let mut h = harness(log, true, SyncPolicy::Never);
        assert!(h.actor.on_message(put(b"x")).is_err());
        assert!(h.rx.try_recv().is_err());
    }

    fn cmd(cmd: Command) -> EngineMsg {
        EngineMsg::Command { conn: 1, cmd }
    }

    fn pipeline(inputs: impl IntoIterator<Item = Command>) -> EngineMsg {
        EngineMsg::Pipeline {
            conn: 1,
            inputs: inputs.into_iter().map(Piped::Command).collect(),
        }
    }

    fn put_cmd(body: &'static [u8]) -> Command {
        match put(body) {
            EngineMsg::Command { cmd, .. } => cmd,
            _ => unreachable!(),
        }
    }

    fn replies(rx: &mut tokio_mpsc::UnboundedReceiver<Response>) -> Vec<Response> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    fn reserved(id: u64, body: &'static [u8]) -> Response {
        Response::Reserved {
            id,
            body: Bytes::from_static(body),
        }
    }

    #[test]
    fn a_batch_commits_once() {
        let mut h = harness(FakeLog::default(), true, SyncPolicy::Always);
        let mut more = vec![put(b"c"), put(b"b")];
        h.actor.batch(put(b"a"), 10, || more.pop()).unwrap();
        let ev = events(&h);
        assert_eq!(ev.iter().filter(|e| **e == Ev::Stage(1)).count(), 3);
        assert_eq!(ev.iter().filter(|e| **e == Ev::Commit).count(), 1);
        assert_eq!(ev.last(), Some(&Ev::Commit));
        assert_eq!(
            replies(&mut h.rx),
            [1, 2, 3].map(Response::Inserted).to_vec()
        );
    }

    #[test]
    fn commit_error_withholds_every_reply_of_the_batch() {
        let log = FakeLog {
            fail_commit: true,
            ..FakeLog::default()
        };
        let mut h = harness(log, true, SyncPolicy::Always);
        let mut more = vec![put(b"b"), cmd(Command::Stats)];
        assert!(h.actor.batch(put(b"a"), 10, || more.pop()).is_err());
        assert_eq!(replies(&mut h.rx), vec![]);
    }

    #[test]
    fn shutdown_in_a_batch_commits_and_delivers_what_came_before_it() {
        let mut h = harness(FakeLog::default(), true, SyncPolicy::Always);
        let (done, _done_rx) = oneshot::channel();
        let mut more = vec![put(b"never"), EngineMsg::Shutdown { done }];
        let stop = h.actor.batch(put(b"a"), 10, || more.pop()).unwrap();
        assert!(stop.is_some());
        assert_eq!(more.len(), 1, "nothing behind the shutdown is taken");
        assert_eq!(events(&h).last(), Some(&Ev::Commit));
        assert_eq!(replies(&mut h.rx), vec![Response::Inserted(1)]);
    }

    #[test]
    fn a_blocked_reserve_holds_back_the_rest_of_its_pipeline() {
        let mut h = harness(FakeLog::default(), true, SyncPolicy::Never);
        let (reply_tx, mut rx2) = tokio_mpsc::unbounded_channel();
        h.actor
            .on_message(EngineMsg::Connect { conn: 2, reply_tx })
            .unwrap();
        h.actor
            .on_message(pipeline([
                put_cmd(b"a"),
                Command::Reserve,
                Command::Delete(1),
                Command::Reserve,
                Command::Delete(2),
                Command::Reserve,
            ]))
            .unwrap();
        assert_eq!(
            replies(&mut h.rx),
            vec![Response::Inserted(1), reserved(1, b"a"), Response::Deleted]
        );
        assert_eq!(h.actor.queued_conns, 1);

        h.actor
            .on_message(EngineMsg::Command {
                conn: 2,
                cmd: put_cmd(b"b"),
            })
            .unwrap();
        assert_eq!(replies(&mut rx2), vec![Response::Inserted(2)]);
        assert_eq!(
            replies(&mut h.rx),
            vec![reserved(2, b"b"), Response::Deleted]
        );
        assert_eq!(h.actor.queued_conns, 0);
    }

    #[test]
    fn half_close_times_out_every_reserve_left_in_a_pipeline() {
        let mut h = harness(FakeLog::default(), true, SyncPolicy::Never);
        h.actor
            .on_message(pipeline([
                Command::Reserve,
                Command::Delete(9),
                Command::Reserve,
                put_cmd(b"a"),
            ]))
            .unwrap();
        assert_eq!(replies(&mut h.rx), vec![]);
        h.actor
            .on_message(EngineMsg::HalfClose { conn: 1 })
            .unwrap();
        assert_eq!(
            replies(&mut h.rx),
            vec![
                Response::TimedOut,
                Response::NotFound,
                Response::TimedOut,
                Response::Inserted(1)
            ]
        );
    }

    #[test]
    fn disconnect_drops_the_rest_of_a_pipeline() {
        let mut h = harness(FakeLog::default(), true, SyncPolicy::Never);
        h.actor
            .on_message(pipeline([Command::Reserve, put_cmd(b"a")]))
            .unwrap();
        h.actor
            .on_message(EngineMsg::Disconnect { conn: 1 })
            .unwrap();
        assert_eq!(h.actor.queued_conns, 0);
        assert_eq!(events(&h), vec![]);
    }

    #[test]
    fn interval_policy_syncs_after_writes_and_arms_the_timer() {
        let every = Duration::from_millis(20);
        let mut h = harness(FakeLog::default(), true, SyncPolicy::Interval(every));
        assert_eq!(h.actor.next_wait(), None);
        h.actor.on_message(put(b"x")).unwrap();
        assert_eq!(
            events(&h),
            vec![
                Ev::Reserve(MAX_TUBE_NAME_LEN, 1),
                Ev::Stage(1),
                Ev::Maintain,
                Ev::Commit,
                Ev::Sync
            ]
        );
        let wait = h.actor.next_wait().unwrap();
        assert!(wait <= every, "{wait:?}");
        std::thread::sleep(every);
        h.actor.on_timer().unwrap();
        assert_eq!(events(&h), vec![Ev::Sync]);
        assert_eq!(h.actor.next_wait(), None);
        h.actor.shutdown().unwrap();
        assert_eq!(events(&h), vec![Ev::Sync]);
    }

    /// Wraps a log and records, for every `commit`, the entries it covers and whether any reply had
    /// already been released (the connection's reply channel non-empty)
    /// when it started and when it returned.
    struct Probe<L> {
        inner: L,
        rx: Arc<Mutex<tokio_mpsc::UnboundedReceiver<Response>>>,
        entries: usize,
        commits: Arc<Mutex<Vec<(usize, bool, bool)>>>,
    }

    impl<L: Log> Log for Probe<L> {
        fn reserve_put(&mut self, tube_len: usize, body_len: usize) -> bool {
            self.inner.reserve_put(tube_len, body_len)
        }
        fn stage(&mut self, entries: &[JournalEntry]) -> Result<(), WalError> {
            self.entries += entries.len();
            self.inner.stage(entries)
        }
        fn commit(&mut self) -> Result<(), WalError> {
            let before = !self.rx.lock().unwrap().is_empty();
            let res = self.inner.commit();
            let after = !self.rx.lock().unwrap().is_empty();
            let entries = std::mem::take(&mut self.entries);
            self.commits.lock().unwrap().push((entries, before, after));
            res
        }
        fn sync_if_due(&mut self, now: Instant) -> Result<(), WalError> {
            self.inner.sync_if_due(now)
        }
        fn maintain(&mut self) -> Result<(), WalError> {
            self.inner.maintain()
        }
        fn stats(&self) -> BinlogStats {
            self.inner.stats()
        }
    }

    /// With the real WAL and `-f0` (`SyncPolicy::Always`, whose `commit`
    /// writes and fsyncs before returning; see bstk-store's
    /// `tests::ordering`), every acknowledged journaled change is committed
    /// before its reply is released: write -> fsync -> reply.
    #[test]
    fn replies_are_released_only_after_commit_returns() {
        let dir = tempfile::tempdir().unwrap();
        let (wal, _) = Wal::open(bstk_store::WalOptions {
            dir: dir.path().to_path_buf(),
            file_size: 8192,
            sync: SyncPolicy::Always,
        })
        .unwrap();
        let clock = Clock::start();
        let cfg = EngineConfig {
            journal: true,
            ..EngineConfig::default()
        };
        let engine = Engine::new(clock.now(), cfg, Box::new(StaticSysInfo::default()));
        let (reply_tx, rx) = tokio_mpsc::unbounded_channel();
        let rx = Arc::new(Mutex::new(rx));
        let commits = Arc::new(Mutex::new(Vec::new()));
        let probe = Probe {
            inner: wal,
            rx: rx.clone(),
            entries: 0,
            commits: commits.clone(),
        };
        let mut actor = Actor::new(clock, engine, Some((probe, SyncPolicy::Always)));
        actor
            .on_message(EngineMsg::Connect { conn: 1, reply_tx })
            .unwrap();

        let cmd = |cmd: Command| EngineMsg::Command { conn: 1, cmd };
        let mut script = Vec::new();
        for n in 0..12u64 {
            let body = Bytes::from(vec![b'j'; [5, 900, 3000][(n % 3) as usize]]);
            script.push(cmd(Command::Put {
                pri: 0,
                delay: 0,
                ttr: 60,
                body,
            }));
        }
        for id in 1..=12u64 {
            script.push(cmd(Command::ReserveJob(id)));
            match id % 4 {
                0 => script.push(cmd(Command::Delete(id))),
                1 => {
                    script.push(cmd(Command::Bury { id, pri: 7 }));
                    script.push(cmd(Command::KickJob(id)));
                }
                2 => {
                    script.push(cmd(Command::Release {
                        id,
                        pri: 3,
                        delay: 100,
                    }));
                    script.push(cmd(Command::KickJob(id)));
                    script.push(cmd(Command::Delete(id)));
                }
                _ => script.push(cmd(Command::Release {
                    id,
                    pri: 3,
                    delay: 0,
                })),
            }
        }

        let journaled_records = |a: &Actor<Probe<Wal>>| {
            let s = a.binlog.as_ref().unwrap().log.stats();
            s.records_written - s.records_migrated
        };
        let mut acked = 0;
        for msg in script {
            let written = journaled_records(&actor);
            commits.lock().unwrap().clear();
            actor.on_message(msg).unwrap();
            let reply = rx.lock().unwrap().try_recv().unwrap();
            let new_records = journaled_records(&actor) - written;
            let seen = std::mem::take(&mut *commits.lock().unwrap());
            if new_records > 0 {
                acked += 1;
                assert!(
                    matches!(
                        reply,
                        Response::Inserted(_)
                            | Response::Buried
                            | Response::KickedJob
                            | Response::Deleted
                            | Response::Released
                    ),
                    "{reply:?}"
                );
                assert_eq!(seen.len(), 1, "{reply:?}: {seen:?}");
                let (entries, before, after) = seen[0];
                assert_eq!(entries as u64, new_records, "{reply:?}");
                assert!(!before && !after, "{reply:?} released during commit");
            } else {
                assert!(
                    !matches!(
                        reply,
                        Response::Inserted(_)
                            | Response::Buried
                            | Response::KickedJob
                            | Response::Deleted
                    ),
                    "{reply:?} acknowledged without a record"
                );
                assert!(seen.iter().all(|&(n, _, _)| n == 0), "{reply:?}: {seen:?}");
            }
        }
        // 12 puts, 3 bury + 3 kick, 3 delayed releases + 3 kicks + 3
        // deletes, 3 deletes.
        assert_eq!(acked, 30);
    }

    #[test]
    fn huge_deadlines_do_not_overflow_the_wait() {
        let mut h = harness(FakeLog::default(), true, SyncPolicy::Never);
        h.actor
            .on_message(EngineMsg::Command {
                conn: 1,
                cmd: Command::Put {
                    pri: 0,
                    delay: u32::MAX,
                    ttr: u32::MAX,
                    body: Bytes::from_static(b"x"),
                },
            })
            .unwrap();
        assert_eq!(h.rx.try_recv().unwrap(), Response::Inserted(1));
        assert_eq!(h.actor.next_wait(), Some(MAX_WAIT));
        h.actor.on_timer().unwrap();
    }

    #[test]
    fn far_deadlines_convert_to_a_capped_instant() {
        let clock = Clock::start();
        let before = Instant::now();
        let far = clock.instant_at(u64::MAX);
        assert!(far > before && far <= Instant::now() + MAX_WAIT);
        let past = clock.instant_at(0);
        assert!(past <= Instant::now());
        let soon = clock.instant_at(clock.now() + 1_000_000);
        assert!(soon <= Instant::now() + Duration::from_millis(1));
    }

    #[test]
    fn clock_is_wall_anchored_and_monotonic() {
        let clock = Clock::start();
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        let a = clock.now();
        let b = clock.now();
        assert!(a <= b);
        assert!(a.abs_diff(wall) < 5 * 1_000_000_000);
    }
}
