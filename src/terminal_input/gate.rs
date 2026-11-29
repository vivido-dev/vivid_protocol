//! Bounded state for the authenticated terminal-input lane.

// Rust guideline compliant 2026-10-07

use std::{collections::VecDeque, fmt, num::NonZeroU64};

use crate::{
    identity::ContextIdentity,
    revision::{ChannelGeneration, GrantGeneration, InputEpoch, TargetGeneration},
    time::Monotonic,
};

use super::{
    Binding, EndReason, Event, Grant, Key, KeyPhase, MAX_EVENT_RATE, MAX_HELD, MAX_IN_FLIGHT,
    MAX_PASTE_CHUNKS, Operation, Record, TextSource, WATCHDOG_US,
};

/// Whether the host can independently control and observe legacy input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostRoute {
    /// The supported Unix arbiter owns the PTY master and a retained slave.
    HostOwnedUnix,
    /// OpenSSH owns the session's PTY master.
    OpenSshSession,
    /// `ConPTY` exposes no per-pane host-observable input queue.
    WindowsConPty,
    /// The host has no qualified ownership or drain proof.
    Unproven,
}

/// The host's observation after it stops legacy keyboard writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drain {
    /// The host cannot yet establish a safe drain for this claimant.
    Pending,
    /// The eligible non-canonical slave reports no unread input.
    Empty,
}

impl HostRoute {
    /// Builds activation after a local drain observation on an eligible route.
    ///
    /// The arbiter must hold the same authority through this call and enqueueing activation.
    ///
    /// # Errors
    ///
    /// Returns an error for an ineligible route, pending drain, or invalid grant.
    pub fn activate(self, grant: Grant, drain: Drain) -> Result<Record, GateError> {
        if self != Self::HostOwnedUnix || drain != Drain::Empty {
            return Err(GateError::Cutover);
        }
        let record = Record {
            grant,
            operation: Operation::Active,
        };
        record.validate().map_err(|_| GateError::InvalidRecord)?;
        Ok(record)
    }
}

/// Local identity of the authenticated lane and current terminal target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lane {
    context: ContextIdentity,
    generation: ChannelGeneration,
    target: TargetGeneration,
    transport: NonZeroU64,
}

impl Lane {
    /// Pins a negotiated lane to its authenticated root context and current target.
    ///
    /// The local transport nonce must be unique while work from an older transport can still run.
    /// It is never sent on the wire.
    ///
    /// # Errors
    ///
    /// Rejects a zero lane or target generation.
    pub fn new(
        context: ContextIdentity,
        generation: ChannelGeneration,
        target: TargetGeneration,
        transport: NonZeroU64,
    ) -> Result<Self, GateError> {
        generation.require_nonzero().map_err(|_| GateError::Scope)?;
        target.require_nonzero().map_err(|_| GateError::Scope)?;
        Ok(Self {
            context,
            generation,
            target,
            transport,
        })
    }

    fn matches(self, binding: Binding) -> bool {
        self.context.context_id() == binding.context_id && self.target == binding.target_generation
    }
}

/// A rejected terminal-input state transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GateError {
    /// The route cannot prove cutover.
    Cutover,
    /// The record has invalid fields.
    InvalidRecord,
    /// The owner, lane, target, epoch, or generation is stale or wrong.
    Scope,
    /// The record is out of order for this grant.
    Order,
    /// The watchdog elapsed or its deadline cannot be represented.
    Watchdog,
    /// Input exceeded a bounded grant resource.
    Limit,
}

impl fmt::Display for GateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Cutover => "terminal input drain is unavailable",
            Self::InvalidRecord => "invalid terminal input record",
            Self::Scope => "stale or foreign terminal input scope",
            Self::Order => "terminal input is out of order",
            Self::Watchdog => "terminal input watchdog expired",
            Self::Limit => "terminal input grant limit exceeded",
        })
    }
}

impl std::error::Error for GateError {}

/// One item ready for application admission.
#[derive(PartialEq, Eq)]
#[non_exhaustive]
pub enum Delivery {
    /// A key transition.
    Key(Key),
    /// A native text commit.
    Text {
        /// Source of the commit.
        source: TextSource,
        /// Committed text.
        text: String,
    },
    /// One complete paste, with line endings normalized.
    Paste(String),
}

impl fmt::Debug for Delivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Key(_) => "Key",
            Self::Text { .. } => "Text",
            Self::Paste(_) => "Paste",
        })
    }
}

/// Known physical keys to release once on termination.
#[derive(Default, PartialEq, Eq)]
pub struct Released(Vec<u16>);

impl Released {
    /// Returns the held keyboard-page usages.
    pub fn usages(&self) -> &[u16] {
        &self.0
    }
}

impl fmt::Debug for Released {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Released")
            .field("count", &self.0.len())
            .finish()
    }
}

/// Result of accepting a presenter record.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Accepted {
    /// No application delivery or receipt is due.
    Progress,
    /// An item can reach the application.
    Deliver {
        /// Receipt to send only after accepting the item at the application boundary.
        receipt: Record,
        /// The complete input item.
        item: Delivery,
    },
    /// The grant or pending binding ended.
    Ended {
        /// Physical-key state to release before confirming a live END.
        held: Released,
        /// Confirms an active END after local input state is cleared.
        confirmation: Option<Record>,
    },
}

#[derive(Debug)]
struct Active {
    grant: Grant,
    deadline: Monotonic,
    sequence: u64,
    held: Released,
    paste: Option<Paste>,
    failed: bool,
}

struct Paste {
    progress: PasteProgress,
    text: String,
}

#[derive(Debug, Clone, Copy)]
struct PasteProgress {
    remaining: usize,
    chunks: usize,
}

impl PasteProgress {
    fn advance(current: Option<Self>, event: &Event) -> Result<Option<Self>, GateError> {
        match (current, event) {
            (Some(progress), Event::PasteChunk(text)) if progress.chunks < MAX_PASTE_CHUNKS => {
                let remaining = progress
                    .remaining
                    .checked_sub(text.len())
                    .ok_or(GateError::Limit)?;
                Ok(Some(Self {
                    remaining,
                    chunks: progress.chunks + 1,
                }))
            }
            (Some(_), Event::PasteChunk(_)) => Err(GateError::Limit),
            (Some(progress), Event::PasteEnd) if progress.remaining == 0 => Ok(None),
            (None, Event::PasteBegin(length)) => Ok(Some(Self {
                remaining: usize::try_from(*length).map_err(|_| GateError::Limit)?,
                chunks: 0,
            })),
            (None, Event::Key(_) | Event::Text { .. }) => Ok(None),
            _ => Err(GateError::Order),
        }
    }
}

impl fmt::Debug for Paste {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Paste")
            .field("progress", &self.progress)
            .finish_non_exhaustive()
    }
}

/// Producer-side admission state for one authenticated lane and terminal target.
///
/// The caller serializes admission, application delivery and receipt emission. Retire this
/// state on focus, target, lease, control, or lane loss. A fresh lane creates new state.
#[derive(Debug)]
pub struct Receiver {
    lane: Lane,
    last_epoch: InputEpoch,
    last_generation: GrantGeneration,
    pending: Option<Binding>,
    active: Option<Active>,
}

impl Receiver {
    /// Pins the receiver to its authenticated lane.
    pub const fn new(lane: Lane) -> Self {
        Self {
            lane,
            last_epoch: InputEpoch::ZERO,
            last_generation: GrantGeneration::ZERO,
            pending: None,
            active: None,
        }
    }

    /// Starts a fresh local binding and returns the request to send.
    ///
    /// # Errors
    ///
    /// Rejects a stale epoch, different target, or overlapping pending or active binding.
    pub fn bind(&mut self, binding: Binding) -> Result<Record, GateError> {
        if !self.lane.matches(binding) || binding.epoch <= self.last_epoch {
            return Err(GateError::Scope);
        }
        if self.pending.is_some() || self.active.is_some() {
            return Err(GateError::Order);
        }
        self.last_epoch = binding.epoch;
        self.pending = Some(binding);
        Ok(Record {
            grant: Grant {
                binding,
                generation: GrantGeneration::ZERO,
            },
            operation: Operation::Bind,
        })
    }

    /// Accepts an authenticated presenter record for this lane.
    ///
    /// # Errors
    ///
    /// Rejects malformed, expired, out-of-order, stale, or cross-owner input. After invalid
    /// input for the active grant, typed admission stops. The caller retires the state to take
    /// the held keys and notify the host.
    pub fn receive(
        &mut self,
        lane: Lane,
        record: Record,
        now: Monotonic,
    ) -> Result<Accepted, GateError> {
        let grant = record.grant;
        if lane != self.lane || !lane.matches(grant.binding) {
            return Err(GateError::Scope);
        }
        let Some(active) = self.active.as_mut() else {
            record.validate().map_err(|_| GateError::InvalidRecord)?;
            return self.receive_pending(grant, &record.operation, now);
        };
        if grant != active.grant {
            return Err(GateError::Scope);
        }
        if let Operation::End(_) = record.operation {
            return Ok(Accepted::Ended {
                held: self.retire(),
                confirmation: Some(record),
            });
        }
        let result = active.receive(record, now);
        if result.is_err() {
            active.failed = true;
            active.paste = None;
        }
        result
    }

    fn receive_pending(
        &mut self,
        grant: Grant,
        operation: &Operation,
        now: Monotonic,
    ) -> Result<Accepted, GateError> {
        if self.pending != Some(grant.binding) {
            return Err(GateError::Scope);
        }
        match operation {
            Operation::Active if grant.generation > self.last_generation => {
                let deadline = deadline(now)?;
                self.last_generation = grant.generation;
                self.pending = None;
                self.active = Some(Active {
                    grant,
                    deadline,
                    sequence: 0,
                    held: Released::default(),
                    paste: None,
                    failed: false,
                });
                Ok(Accepted::Progress)
            }
            Operation::End(_) if grant.generation == GrantGeneration::ZERO => Ok(Accepted::Ended {
                held: self.retire(),
                confirmation: None,
            }),
            _ => Err(GateError::Order),
        }
    }

    /// Discards pending input and takes known held keys for one release.
    pub fn retire(&mut self) -> Released {
        self.pending = None;
        self.active
            .take()
            .map_or_else(Released::default, |active| active.held)
    }

    /// Advances a live lane to a newer target, preserving its epoch history.
    ///
    /// Takes the old target's held keys for one release. The caller supplies the current
    /// generation from authenticated target state before starting another binding.
    ///
    /// # Errors
    ///
    /// Rejects a foreign or replaced lane, or a target generation that did not advance.
    pub fn retarget(&mut self, lane: Lane) -> Result<Released, GateError> {
        if lane.context != self.lane.context
            || lane.generation != self.lane.generation
            || lane.transport != self.lane.transport
            || lane.target <= self.lane.target
        {
            return Err(GateError::Scope);
        }
        self.lane = lane;
        Ok(self.retire())
    }

    /// Retires an expired grant even when the lane has no more input.
    pub fn expire(&mut self, now: Monotonic) -> Option<Released> {
        self.active
            .as_ref()
            .is_some_and(|active| now >= active.deadline)
            .then(|| self.retire())
    }
}

fn deadline(now: Monotonic) -> Result<Monotonic, GateError> {
    now.checked_add_micros(WATCHDOG_US)
        .ok_or(GateError::Watchdog)
}

impl Active {
    fn receive(&mut self, record: Record, now: Monotonic) -> Result<Accepted, GateError> {
        if self.failed {
            return Err(GateError::Order);
        }
        if now >= self.deadline {
            return Err(GateError::Watchdog);
        }
        record.validate().map_err(|_| GateError::InvalidRecord)?;
        let Operation::Input { sequence, event } = record.operation else {
            if record.operation == Operation::Renew {
                self.deadline = deadline(now)?;
                return Ok(Accepted::Progress);
            }
            return Err(GateError::Order);
        };
        if self.sequence.checked_add(1) != Some(sequence) {
            return Err(GateError::Order);
        }
        let delivery = self.input(event)?;
        self.sequence = sequence;
        Ok(
            delivery.map_or(Accepted::Progress, |item| Accepted::Deliver {
                receipt: Record {
                    grant: self.grant,
                    operation: Operation::Ack(sequence),
                },
                item,
            }),
        )
    }

    fn input(&mut self, event: Event) -> Result<Option<Delivery>, GateError> {
        let next = PasteProgress::advance(self.paste.as_ref().map(|paste| paste.progress), &event)?;
        match (self.paste.as_mut(), event, next) {
            (Some(paste), Event::PasteChunk(text), Some(progress)) => {
                paste.text.push_str(&text);
                paste.progress = progress;
                Ok(None)
            }
            (Some(paste), Event::PasteEnd, None) => {
                let text = std::mem::take(&mut paste.text);
                self.paste = None;
                Ok(Some(Delivery::Paste(normalize_paste(text))))
            }
            (None, Event::PasteBegin(_), Some(progress)) => {
                self.paste = Some(Paste {
                    progress,
                    text: String::with_capacity(progress.remaining),
                });
                Ok(None)
            }
            (None, Event::Key(key), None) => {
                self.key(&key)?;
                Ok(Some(Delivery::Key(key)))
            }
            (None, Event::Text { source, text }, None) => Ok(Some(Delivery::Text { source, text })),
            _ => Err(GateError::Order),
        }
    }

    fn key(&mut self, key: &Key) -> Result<(), GateError> {
        if key.usage == 0 {
            return Ok(());
        }
        let index = self.held.0.iter().position(|usage| *usage == key.usage);
        match (key.phase, index) {
            (KeyPhase::Press, None) if self.held.0.len() < MAX_HELD => self.held.0.push(key.usage),
            (KeyPhase::Press, None) => return Err(GateError::Limit),
            (KeyPhase::Release, Some(index)) => {
                self.held.0.remove(index);
            }
            (KeyPhase::Repeat, Some(_)) => (),
            _ => return Err(GateError::Order),
        }
        Ok(())
    }
}

fn normalize_paste(text: String) -> String {
    if !text.contains('\r') {
        return text;
    }
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            chars.next_if_eq(&'\n');
            result.push('\n');
        } else {
            result.push(ch);
        }
    }
    result
}

/// Presenter-side window of attempted sends awaiting application receipts.
#[derive(Debug)]
pub struct ReceiptWindow {
    lane: Lane,
    grant: Grant,
    acknowledged: u64,
    sent: VecDeque<bool>,
    paste: Option<PasteProgress>,
    rate: u64,
    credits: u64,
    replenished: Monotonic,
    state: SendState,
}

#[derive(Debug, PartialEq, Eq)]
enum SendState {
    Sending,
    Ending,
    Closed,
}

// One event costs a million credits so refill uses an integer microsecond clock.
const EVENT_CREDIT: u64 = 1_000_000;
const MAX_CREDITS: u64 = MAX_IN_FLIGHT * EVENT_CREDIT;

impl ReceiptWindow {
    /// Starts a fresh receipt window for a qualified active grant.
    ///
    /// # Errors
    ///
    /// Rejects a foreign or zero-generation grant, or a zero resource rate allowance.
    pub fn new(
        lane: Lane,
        grant: Grant,
        now: Monotonic,
        rate_limit: u64,
    ) -> Result<Self, GateError> {
        if !lane.matches(grant.binding)
            || grant.binding.epoch == InputEpoch::ZERO
            || grant.generation == GrantGeneration::ZERO
        {
            return Err(GateError::Scope);
        }
        if rate_limit == 0 {
            return Err(GateError::Limit);
        }
        Ok(Self {
            lane,
            grant,
            acknowledged: 0,
            sent: VecDeque::new(),
            paste: None,
            rate: rate_limit.min(MAX_EVENT_RATE),
            credits: MAX_CREDITS,
            replenished: now,
            state: SendState::Sending,
        })
    }

    /// Reports currently available send slots, including the grant's rate allowance.
    pub fn available(&self, now: Monotonic) -> u64 {
        if self.state != SendState::Sending {
            return 0;
        }
        let remaining = MAX_IN_FLIGHT - self.sent.len() as u64;
        remaining.min(self.credits_at(now) / EVENT_CREDIT)
    }

    fn credits_at(&self, now: Monotonic) -> u64 {
        let elapsed = now.saturating_elapsed_since(self.replenished);
        self.credits
            .saturating_add(elapsed.saturating_mul(self.rate))
            .min(MAX_CREDITS)
    }

    /// Registers an event before any of its bytes can enter the transport.
    ///
    /// # Errors
    ///
    /// Rejects malformed input, a stale grant, noncontiguous sequences, or a full window.
    pub fn attempt(&mut self, record: &Record, now: Monotonic) -> Result<(), GateError> {
        if record.grant != self.grant {
            return Err(GateError::Scope);
        }
        if self.state != SendState::Sending {
            return Err(GateError::Order);
        }
        record.validate().map_err(|_| GateError::InvalidRecord)?;
        let Operation::Input { sequence, event } = &record.operation else {
            return Err(GateError::Order);
        };
        let length = self.sent.len() as u64;
        if self.available(now) == 0 {
            return Err(GateError::Limit);
        }
        if self.acknowledged.checked_add(length + 1) != Some(*sequence) {
            return Err(GateError::Order);
        }
        let paste = PasteProgress::advance(self.paste, event)?;
        self.credits = self.credits_at(now) - EVENT_CREDIT;
        self.replenished = self.replenished.max(now);
        self.paste = paste;
        self.sent.push_back(paste.is_none());
        Ok(())
    }

    /// Advances the cumulative receipt on the original authenticated lane.
    ///
    /// # Errors
    ///
    /// Rejects a different lane or grant, duplicate or future receipt, or partial paste receipt.
    pub fn acknowledge(&mut self, lane: Lane, receipt: &Record) -> Result<(), GateError> {
        if lane != self.lane || receipt.grant != self.grant {
            return Err(GateError::Scope);
        }
        let Operation::Ack(sequence) = receipt.operation else {
            return Err(GateError::Order);
        };
        let offset = sequence
            .checked_sub(self.acknowledged)
            .and_then(|count| count.checked_sub(1))
            .and_then(|index| usize::try_from(index).ok())
            .ok_or(GateError::Order)?;
        if self.sent.get(offset) != Some(&true) {
            return Err(GateError::Order);
        }
        self.sent.drain(..=offset);
        self.acknowledged = sequence;
        Ok(())
    }

    /// Stops typed sends and returns the orderly END to queue after prior sends.
    ///
    /// # Errors
    ///
    /// Returns an error if the grant has already begun ending or ended.
    pub fn begin_end(&mut self, reason: EndReason) -> Result<Record, GateError> {
        if self.state != SendState::Sending {
            return Err(GateError::Order);
        }
        self.state = SendState::Ending;
        Ok(Record {
            grant: self.grant,
            operation: Operation::End(reason),
        })
    }

    /// Completes revocation after the original consumer confirms retirement.
    ///
    /// Returns the count of attempted input records with uncertain delivery. The host may
    /// now resume legacy admission for the still-eligible target.
    ///
    /// # Errors
    ///
    /// Rejects a foreign confirmation, a different operation, or repeated completion.
    pub fn confirm_end(&mut self, lane: Lane, record: &Record) -> Result<usize, GateError> {
        if lane != self.lane
            || record.grant.binding != self.grant.binding
            || (record.grant.generation != self.grant.generation
                && record.grant.generation != GrantGeneration::ZERO)
        {
            return Err(GateError::Scope);
        }
        if self.state == SendState::Closed || !matches!(record.operation, Operation::End(_)) {
            return Err(GateError::Order);
        }
        self.state = SendState::Closed;
        let uncertain = self.sent.len();
        self.sent.clear();
        self.paste = None;
        Ok(uncertain)
    }

    /// Counts attempted records with uncertain outcomes when the grant ends.
    pub fn unacknowledged(&self) -> usize {
        self.sent.len()
    }
}
