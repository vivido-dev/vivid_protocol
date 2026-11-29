//! Typed terminal input records and bounded grant admission for Vivid 1.5.
//!
//! Terminal input is scoped to the current terminal target on an authenticated interactive
//! lane. The caller supplies authenticated lane identity and owns OS focus and PTY observation.

// Rust guideline compliant 2026-10-07

mod gate;

use std::fmt;

use zeroize::Zeroizing;

use crate::{
    cbor::Value,
    hid::{KEYBOARD_PAGE_MAX, KEYBOARD_PAGE_MIN},
    messages::{self, Envelope, MessageError, PayloadMap, StrictMap, invalid_value},
    registry,
    revision::{GrantGeneration, InputEpoch, TargetGeneration},
    wire::{ConnectionKind, RecordHeader},
};

#[doc(inline)]
pub use gate::{
    Accepted, Delivery, Drain, GateError, HostRoute, Lane, ReceiptWindow, Receiver, Released,
};

/// Maximum encoded terminal-input body, including the common envelope.
pub const MAX_BODY: u32 = 1152;
/// Maximum UTF-8 bytes in one text commit or paste chunk.
pub const MAX_TEXT: usize = 1024;
/// Maximum UTF-8 bytes staged for a complete paste.
pub const MAX_PASTE: usize = 4096;
/// Maximum number of chunks staged for one paste.
pub const MAX_PASTE_CHUNKS: usize = 16;
/// Maximum count of known physical keys held at once.
pub const MAX_HELD: usize = 16;
/// Maximum count of unacknowledged input records.
pub const MAX_IN_FLIGHT: u64 = 32;
/// Maximum sustained number of offered event records per second.
pub const MAX_EVENT_RATE: u64 = 240;
/// Grant lifetime in microseconds since activation or last renewal.
pub const WATCHDOG_US: u64 = 1_000_000;

/// One authenticated terminal target and binding epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    /// Terminal owner context, equal to WELCOME's root context.
    pub context_id: u64,
    /// Current presentation target generation.
    pub target_generation: TargetGeneration,
    /// Producer-selected epoch, increasing for each attempt.
    pub epoch: InputEpoch,
}

/// The identity carried with each grant record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grant {
    /// The approved binding.
    pub binding: Binding,
    /// Presenter-selected generation. Zero denotes a pending binding only.
    pub generation: GrantGeneration,
}

/// The direction of a typed record on the authenticated lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sender {
    /// The consumer of terminal input.
    Producer,
    /// The host of the terminal target.
    Presenter,
}

/// The phase of a native key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyPhase {
    /// Initial press.
    Press = 0,
    /// Native repeat of a held key.
    Repeat = 1,
    /// Release of a held key.
    Release = 2,
}

/// The location of a native key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyLocation {
    /// Standard or unknown location.
    Standard = 0,
    /// Left-side modifier.
    Left = 1,
    /// Right-side modifier.
    Right = 2,
    /// Numeric keypad.
    Numpad = 3,
}

/// Native source of committed text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextSource {
    /// Text from the active keyboard layout.
    Layout = 0,
    /// Committed input-method text.
    InputMethod = 1,
}

/// Why the current terminal input attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// The consumer opted out or the host ended the grant normally.
    Disabled = 0,
    /// Focus, target, owner, or eligibility changed.
    Ownership = 1,
    /// The host could not observe an eligible drain or exhausted its transition queue.
    Cutover = 2,
    /// The watchdog or lane was lost.
    LaneLost = 3,
    /// Peer input was invalid or exceeded a grant limit.
    InvalidInput = 4,
}

/// A normalized key transition, separate from committed text.
#[derive(Clone, PartialEq, Eq)]
pub struct Key {
    /// Keyboard-page HID usage. Zero denotes an unidentified physical key.
    pub usage: u16,
    /// Empty for unidentified, a Unicode scalar, or a defined named key.
    pub logical: String,
    /// Native key location.
    pub location: KeyLocation,
    /// Snapshot of shift, control, alt, meta, caps lock, num lock, and `AltGraph`.
    pub modifiers: u8,
    /// Initial press, native repeat, or release.
    pub phase: KeyPhase,
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Key([redacted])")
    }
}

impl Key {
    fn validate(&self) -> Result<(), MessageError> {
        if self.usage != 0 && !(KEYBOARD_PAGE_MIN..=KEYBOARD_PAGE_MAX).contains(&self.usage) {
            return Err(invalid_value(SCHEMA, 5, "outside keyboard HID page"));
        }
        if !valid_logical_key(&self.logical) {
            return Err(invalid_value(SCHEMA, 6, "invalid logical key"));
        }
        if self.modifiers & !0x7f != 0 {
            return Err(invalid_value(SCHEMA, 8, "unknown modifier bit"));
        }
        Ok(())
    }
}

fn valid_logical_key(key: &str) -> bool {
    if key.is_empty() || (key.len() <= 4 && key.chars().count() == 1) {
        return true;
    }
    if matches!(
        key,
        "Escape"
            | "Enter"
            | "Tab"
            | "Backspace"
            | "Delete"
            | "Insert"
            | "Home"
            | "End"
            | "PageUp"
            | "PageDown"
            | "ArrowLeft"
            | "ArrowRight"
            | "ArrowUp"
            | "ArrowDown"
            | "Shift"
            | "Control"
            | "Alt"
            | "Meta"
            | "AltGraph"
            | "CapsLock"
            | "NumLock"
            | "ScrollLock"
            | "PrintScreen"
            | "Pause"
            | "ContextMenu"
            | "Dead"
    ) {
        return true;
    }
    key.strip_prefix('F').is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.len() <= 2
            && suffix.bytes().all(|byte| byte.is_ascii_digit())
            && !suffix.starts_with('0')
            && suffix
                .parse::<u8>()
                .is_ok_and(|number| (1..=35).contains(&number))
    })
}

/// A sequenced item from the presenter.
#[derive(Clone, PartialEq, Eq)]
pub enum Event {
    /// A native key transition.
    Key(Key),
    /// An independent UTF-8 text commit.
    Text {
        /// Native source of the commit.
        source: TextSource,
        /// Committed text.
        text: String,
    },
    /// Reserve one paste gesture of the declared UTF-8 byte length.
    PasteBegin(u64),
    /// A nonempty UTF-8 segment of the staged paste.
    PasteChunk(String),
    /// Finish the staged gesture.
    PasteEnd,
}

impl fmt::Debug for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Key(_) => "Key",
            Self::Text { .. } => "Text",
            Self::PasteBegin(_) => "PasteBegin",
            Self::PasteChunk(_) => "PasteChunk",
            Self::PasteEnd => "PasteEnd",
        };
        f.write_str(name)
    }
}

/// The operation carried by a terminal-input record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    /// Request a binding on the current target.
    Bind,
    /// Confirm a host-observed drain and activate the grant.
    Active,
    /// Explicitly renew the current grant.
    Renew,
    /// Cancel a pending binding or end the active grant.
    End(EndReason),
    /// Offer sequenced input to the active consumer.
    Input {
        /// Contiguous event sequence, starting at one.
        sequence: u64,
        /// The offered item.
        event: Event,
    },
    /// A cumulative receipt for input accepted by the consumer.
    Ack(u64),
}

/// One terminal-input record, scoped to its authenticated lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// The binding or grant that owns this record.
    pub grant: Grant,
    /// The typed operation.
    pub operation: Operation,
}

const SCHEMA: &str = "terminal input";

impl Record {
    /// Returns the registered record type for this operation.
    pub const fn record_type(&self) -> u16 {
        match &self.operation {
            Operation::Bind => messages::TERMINAL_INPUT_BIND,
            Operation::Active => messages::TERMINAL_INPUT_ACTIVE,
            Operation::Renew => messages::TERMINAL_INPUT_RENEW,
            Operation::End(_) => messages::TERMINAL_INPUT_END,
            Operation::Ack(_) => messages::TERMINAL_INPUT_ACK,
            Operation::Input { event, .. } => match event {
                Event::Key(_) => messages::TERMINAL_INPUT_KEY,
                Event::Text { .. } => messages::TERMINAL_INPUT_TEXT,
                Event::PasteBegin(_) => messages::TERMINAL_INPUT_PASTE_BEGIN,
                Event::PasteChunk(_) => messages::TERMINAL_INPUT_PASTE_CHUNK,
                Event::PasteEnd => messages::TERMINAL_INPUT_PASTE_END,
            },
        }
    }

    /// Checks the wire fields before encoding or application admission.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid identity, counters, enums, or payload size.
    pub fn validate(&self) -> Result<(), MessageError> {
        let Grant {
            binding,
            generation,
        } = self.grant;
        for (field, value) in [
            (0, binding.context_id),
            (1, binding.target_generation.get()),
            (2, binding.epoch.get()),
        ] {
            nonzero(field, value)?;
        }
        match &self.operation {
            Operation::Bind if generation != GrantGeneration::ZERO => {
                return Err(invalid_value(SCHEMA, 3, "binding generation must be zero"));
            }
            Operation::Bind | Operation::End(_) => (),
            _ => {
                nonzero(3, generation.get())?;
            }
        }
        match &self.operation {
            Operation::Input { sequence, event } => {
                nonzero(4, *sequence)?;
                match event {
                    Event::Key(key) => key.validate()?,
                    Event::Text { text, .. } => validate_text(6, text)?,
                    Event::PasteChunk(text) => validate_text(5, text)?,
                    Event::PasteBegin(length) if !(1..=MAX_PASTE as u64).contains(length) => {
                        return Err(invalid_value(SCHEMA, 5, "invalid paste size"));
                    }
                    Event::PasteBegin(_) | Event::PasteEnd => (),
                }
            }
            Operation::Ack(sequence) => {
                nonzero(4, *sequence)?;
            }
            _ => (),
        }
        Ok(())
    }

    /// Encodes the required terminal-input envelope.
    ///
    /// # Errors
    ///
    /// Returns an error when record validation or canonical encoding fails.
    pub fn encode(&self) -> Result<Vec<u8>, MessageError> {
        self.validate()?;
        let mut payload = vec![
            (0, Value::Unsigned(self.grant.binding.context_id)),
            (
                1,
                Value::Unsigned(self.grant.binding.target_generation.get()),
            ),
            (2, Value::Unsigned(self.grant.binding.epoch.get())),
            (3, Value::Unsigned(self.grant.generation.get())),
        ];
        match &self.operation {
            Operation::End(reason) => payload.push((4, Value::Unsigned(*reason as u64))),
            Operation::Ack(sequence) => payload.push((4, Value::Unsigned(*sequence))),
            Operation::Input { sequence, event } => {
                payload.push((4, Value::Unsigned(*sequence)));
                encode_event(event, &mut payload);
            }
            _ => (),
        }
        Zeroizing::new(Envelope::new(0, payload)).encode()
    }

    /// Admits the header for the negotiated authenticated lane before parsing the body.
    ///
    /// # Errors
    ///
    /// Rejects invalid length, flags, connection kind, profile, or direction.
    pub fn check_header(
        header: &RecordHeader,
        connection: ConnectionKind,
        accepted_profiles: &[String],
        from: Sender,
    ) -> Result<(), MessageError> {
        check_frame(header)?;
        if connection != ConnectionKind::Lane
            || !accepted_profiles
                .iter()
                .any(|p| p == registry::TERMINAL_INPUT)
        {
            return Err(invalid_value(
                SCHEMA,
                0,
                "terminal input requires its authenticated lane profile",
            ));
        }
        let valid_direction = match header.record_type {
            messages::TERMINAL_INPUT_BIND | messages::TERMINAL_INPUT_ACK => {
                from == Sender::Producer
            }
            messages::TERMINAL_INPUT_END => true,
            _ => from == Sender::Presenter,
        };
        if !valid_direction {
            return Err(invalid_value(
                SCHEMA,
                0,
                "wrong sender for terminal input record",
            ));
        }
        Ok(())
    }

    /// Decodes a required record on the negotiated authenticated interactive lane.
    ///
    /// # Errors
    ///
    /// Rejects inadmissible headers, noncanonical envelopes, unknown fields, and invalid values.
    pub fn decode(
        header: &RecordHeader,
        body: &[u8],
        connection: ConnectionKind,
        accepted_profiles: &[String],
        from: Sender,
    ) -> Result<Self, MessageError> {
        Self::check_header(header, connection, accepted_profiles, from)?;
        if body.len() != header.body_length as usize {
            return Err(invalid_value(SCHEMA, 0, "record body length mismatch"));
        }
        let body = Zeroizing::new(crate::cbor::decode(body)?);
        let envelope = StrictMap::new("terminal input envelope", &body, &[0, 3])?;
        if envelope.required_u64(0)? != 0 {
            return Err(invalid_value(SCHEMA, 0, "request ID must be zero"));
        }
        let last = last_field(header.record_type)
            .ok_or_else(|| invalid_value(SCHEMA, 0, "unknown terminal input record"))?;
        let fields = StrictMap::new(SCHEMA, envelope.required(3)?, &FIELDS[..=last])?;
        let binding = Binding {
            context_id: fields.required_u64(0)?,
            target_generation: TargetGeneration::new(fields.required_u64(1)?),
            epoch: InputEpoch::new(fields.required_u64(2)?),
        };
        if header.object_id != binding.context_id {
            return Err(invalid_value(SCHEMA, 0, "object ID must equal the context"));
        }
        let record = Self {
            grant: Grant {
                binding,
                generation: GrantGeneration::new(fields.required_u64(3)?),
            },
            operation: decode_operation(header.record_type, &fields)?,
        };
        record.validate()?;
        Ok(record)
    }
}

/// Returns whether this is an assigned terminal-input record type.
#[must_use]
pub const fn is_record(record_type: u16) -> bool {
    last_field(record_type).is_some()
}

const FIELDS: [u64; 10] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9];

const fn last_field(record_type: u16) -> Option<usize> {
    match record_type {
        messages::TERMINAL_INPUT_BIND
        | messages::TERMINAL_INPUT_ACTIVE
        | messages::TERMINAL_INPUT_RENEW => Some(3),
        messages::TERMINAL_INPUT_END
        | messages::TERMINAL_INPUT_ACK
        | messages::TERMINAL_INPUT_PASTE_END => Some(4),
        messages::TERMINAL_INPUT_PASTE_BEGIN | messages::TERMINAL_INPUT_PASTE_CHUNK => Some(5),
        messages::TERMINAL_INPUT_TEXT => Some(6),
        messages::TERMINAL_INPUT_KEY => Some(9),
        _ => None,
    }
}

fn check_frame(header: &RecordHeader) -> Result<(), MessageError> {
    if !is_record(header.record_type)
        || header.flags != 0
        || !(1..=MAX_BODY).contains(&header.body_length)
        || header.object_id == 0
        || header.sequence == 0
    {
        return Err(invalid_value(SCHEMA, 0, "invalid terminal input header"));
    }
    Ok(())
}

fn nonzero(field: u64, value: u64) -> Result<(), MessageError> {
    if value == 0 {
        return Err(invalid_value(SCHEMA, field, "must be nonzero"));
    }
    Ok(())
}

fn validate_text(field: u64, text: &str) -> Result<(), MessageError> {
    if text.is_empty() || text.len() > MAX_TEXT {
        return Err(invalid_value(SCHEMA, field, "invalid UTF-8 byte length"));
    }
    Ok(())
}

fn encode_event(event: &Event, payload: &mut PayloadMap) {
    match event {
        Event::Key(key) => payload.extend([
            (5, Value::Unsigned(u64::from(key.usage))),
            (6, Value::Text(key.logical.clone())),
            (7, Value::Unsigned(key.location as u64)),
            (8, Value::Unsigned(u64::from(key.modifiers))),
            (9, Value::Unsigned(key.phase as u64)),
        ]),
        Event::Text { source, text } => payload.extend([
            (5, Value::Unsigned(*source as u64)),
            (6, Value::Text(text.clone())),
        ]),
        Event::PasteBegin(length) => payload.push((5, Value::Unsigned(*length))),
        Event::PasteChunk(text) => payload.push((5, Value::Text(text.clone()))),
        Event::PasteEnd => (),
    }
}

fn decode_operation(kind: u16, fields: &StrictMap<'_>) -> Result<Operation, MessageError> {
    Ok(match kind {
        messages::TERMINAL_INPUT_BIND => Operation::Bind,
        messages::TERMINAL_INPUT_ACTIVE => Operation::Active,
        messages::TERMINAL_INPUT_RENEW => Operation::Renew,
        messages::TERMINAL_INPUT_ACK => Operation::Ack(fields.required_u64(4)?),
        messages::TERMINAL_INPUT_END => Operation::End(match fields.required_u64(4)? {
            0 => EndReason::Disabled,
            1 => EndReason::Ownership,
            2 => EndReason::Cutover,
            3 => EndReason::LaneLost,
            4 => EndReason::InvalidInput,
            _ => return Err(invalid_value(SCHEMA, 4, "unknown end reason")),
        }),
        _ => Operation::Input {
            sequence: fields.required_u64(4)?,
            event: decode_event(kind, fields)?,
        },
    })
}

fn decode_event(kind: u16, fields: &StrictMap<'_>) -> Result<Event, MessageError> {
    Ok(match kind {
        messages::TERMINAL_INPUT_KEY => {
            let logical = fields.required_text(6)?;
            if !valid_logical_key(logical) {
                return Err(invalid_value(SCHEMA, 6, "invalid logical key"));
            }
            Event::Key(Key {
                usage: u16::try_from(fields.required_u64(5)?)
                    .map_err(|_| invalid_value(SCHEMA, 5, "outside keyboard HID page"))?,
                logical: logical.to_owned(),
                location: match fields.required_u64(7)? {
                    0 => KeyLocation::Standard,
                    1 => KeyLocation::Left,
                    2 => KeyLocation::Right,
                    3 => KeyLocation::Numpad,
                    _ => return Err(invalid_value(SCHEMA, 7, "unknown key location")),
                },
                modifiers: u8::try_from(fields.required_u64(8)?)
                    .map_err(|_| invalid_value(SCHEMA, 8, "unknown modifier bit"))?,
                phase: match fields.required_u64(9)? {
                    0 => KeyPhase::Press,
                    1 => KeyPhase::Repeat,
                    2 => KeyPhase::Release,
                    _ => return Err(invalid_value(SCHEMA, 9, "unknown key phase")),
                },
            })
        }
        messages::TERMINAL_INPUT_TEXT => {
            let source = match fields.required_u64(5)? {
                0 => TextSource::Layout,
                1 => TextSource::InputMethod,
                _ => return Err(invalid_value(SCHEMA, 5, "unknown text source")),
            };
            let text = fields.required_text(6)?;
            validate_text(6, text)?;
            Event::Text {
                source,
                text: text.to_owned(),
            }
        }
        messages::TERMINAL_INPUT_PASTE_BEGIN => Event::PasteBegin(fields.required_u64(5)?),
        messages::TERMINAL_INPUT_PASTE_CHUNK => {
            let text = fields.required_text(5)?;
            validate_text(5, text)?;
            Event::PasteChunk(text.to_owned())
        }
        messages::TERMINAL_INPUT_PASTE_END => Event::PasteEnd,
        _ => return Err(invalid_value(SCHEMA, 0, "unknown terminal input event")),
    })
}
