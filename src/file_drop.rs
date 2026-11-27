//! Consent-gated copy of regular files from presenter to producer (`file-drop-v1`).
//!
//! A producer makes a surface a drop target with [`FileDropBinding`], and the presenter's
//! [`FileDropGate`] answers with a [`FileDropGrant`]. When the user drops a file, the presenter
//! offers it ([`FileDropOffer`]), the producer accepts ([`AcceptFileDrop`]), and the bytes travel
//! on an authenticated file-transfer connection that [`FileTransferOpen`] opens.
//! [`FileTransferFlow`] accounts for credit, [`FileFinish`] carries the hash, and [`FileResult`]
//! reports the commit.

use std::fmt;

use zeroize::Zeroize;

use crate::{
    CodecError, HARD_MAX_RECORD_BODY,
    auth::{self, ChannelKey},
    cbor::{self, Value},
    messages::{
        MessageError, PayloadMap, StrictMap, invalid_value, require_nonzero, validate_header_object,
    },
    revision::{FileDropEpoch, FileDropGrantGeneration, FileTransferGeneration, SurfaceGeneration},
};

/// Bytes before the data in a `FILE_DATA` body: offset, length, and four reserved bytes (§5).
pub const FILE_DATA_PREFIX_SIZE: usize = 16;
/// Length of the client nonce in `FILE_TRANSFER_OPEN` (§4, key 10).
pub const FILE_TRANSFER_NONCE_BYTES: usize = 16;
/// Length of the `FILE_TRANSFER_OPEN` authentication tag: a truncated HMAC-SHA-256 (§4, key 11).
pub const FILE_TRANSFER_TAG_BYTES: usize = 16;
/// Length of the SHA-256 digest a `FILE_RESULT` reports (§5).
pub const FILE_HASH_BYTES: usize = 32;
/// Longest suggested basename an offer may carry, in UTF-8 bytes (§3, key 6).
///
/// It matches the common 255-byte filename limit, so a receiver can always create the file
/// under the suggested name.
pub const MAX_FILE_DROP_NAME_BYTES: usize = 255;
/// Longest committed destination path `file-drop-path-v1` reports, in bytes (§8, key 5).
pub const MAX_COMMITTED_PATH_BYTES: usize = 4096;
/// Most pending offers one binding may allow (§1, §2 key 6).
pub const MAX_PENDING_FILE_DROPS: u64 = 16;
/// Most concurrent transfers one binding may allow (§1, §2 key 7).
pub const MAX_ACTIVE_FILE_TRANSFERS: u64 = 4;
/// Pending-offer limit the specification recommends for a binding (§1).
pub const DEFAULT_PENDING_FILE_DROPS: u64 = 4;
/// Active-transfer limit the specification recommends for a binding (§1).
pub const DEFAULT_ACTIVE_FILE_TRANSFERS: u64 = 1;
/// Shortest acceptance or idle timeout a binding may request: one second (§2).
pub const MIN_FILE_DROP_DEADLINE_US: u64 = 1_000_000;
/// Longest acceptance or idle timeout a binding may request: 300 seconds (§2).
pub const MAX_FILE_DROP_DEADLINE_US: u64 = 300_000_000;
/// Acceptance timeout this crate suggests for a new binding: 30 seconds.
///
/// The specification only bounds it (1 through 300 seconds). Thirty seconds lets a person answer
/// a consent prompt without leaving an abandoned offer holding a pending slot for minutes.
pub const DEFAULT_FILE_DROP_ACCEPTANCE_US: u64 = 30_000_000;
/// Transfer idle timeout this crate suggests for a new binding: 60 seconds.
///
/// The specification only bounds it (1 through 300 seconds). A minute rides out a stalled
/// connection or a busy producer, while a dead transfer still frees its active slot promptly.
pub const DEFAULT_FILE_TRANSFER_IDLE_US: u64 = 60_000_000;
/// How long a terminal transfer outcome stays available for an exact retry.
///
/// This is the specification's 60-second ceiling (§6).
pub const FILE_DROP_RESULT_RETENTION_US: u64 = 60_000_000;

/// Where an enabled binding commits dropped files (`SET_FILE_DROP_BINDING` key 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
#[non_exhaustive]
pub enum FileDropDestination {
    /// The producer shell's current working directory.
    ShellCwd = 1,
    /// The user's desktop folder.
    DesktopFolder = 2,
}

impl TryFrom<u64> for FileDropDestination {
    type Error = MessageError;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::ShellCwd),
            2 => Ok(Self::DesktopFolder),
            _ => Err(invalid_value(
                "file-drop destination",
                4,
                "is not a known destination",
            )),
        }
    }
}

/// A binding's state as `FILE_DROP_BOUND` key 5 reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
#[non_exhaustive]
pub enum FileDropBindingState {
    /// The binding is removed.
    Disabled = 0,
    /// The binding receives drops.
    Enabled = 1,
    /// The presenter refused the binding.
    Denied = 2,
    /// A target-wide binding superseded by a newer one; it can become enabled again.
    Standby = 3,
}

impl TryFrom<u64> for FileDropBindingState {
    type Error = MessageError;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Disabled),
            1 => Ok(Self::Enabled),
            2 => Ok(Self::Denied),
            3 => Ok(Self::Standby),
            _ => Err(invalid_value(
                "FILE_DROP_BOUND",
                5,
                "has an unknown binding state",
            )),
        }
    }
}

/// Identifies the control operation applied to a file-drop binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileDropBindingOperation {
    /// Enable or revoke the binding, including its accepted transfers on disable.
    Set,
    /// Remove the binding from hit testing while retaining accepted transfers.
    Withdraw,
}

impl FileDropBindingOperation {
    /// Validates the binding payload and its record-specific constraints.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid binding or an enabled payload on withdrawal.
    pub fn validate(self, binding: &FileDropBinding, object_id: u64) -> Result<(), MessageError> {
        binding.validate(object_id)?;
        if self == Self::Withdraw && !binding.disabled() {
            return Err(invalid_value(
                "WITHDRAW_FILE_DROP_BINDING",
                4,
                "must be disabled",
            ));
        }
        Ok(())
    }
}

/// The binding update payload (file drop §2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDropBinding {
    /// Nonzero epoch that increases for this binding identity (key 0).
    pub producer_epoch: FileDropEpoch,
    /// Owning context (key 1).
    pub context_id: u64,
    /// Owned surface, or zero for a target-wide binding (key 2).
    pub surface_id: u64,
    /// Surface generation, or zero for a target-wide binding (key 3).
    pub surface_generation: SurfaceGeneration,
    /// Destination, or `None` to disable the binding (key 4).
    pub destination: Option<FileDropDestination>,
    /// Largest file accepted; nonzero while enabled (key 5).
    pub maximum_file_bytes: u64,
    /// Offers that may wait for acceptance at once, `1..=16` (key 6).
    pub maximum_pending_offers: u64,
    /// Transfers that may run at once, `1..=4` and at most key 6 (key 7).
    pub maximum_active_transfers: u64,
    /// Largest record body the producer receives (key 8).
    pub maximum_record_body: u32,
    /// How long an offer waits for acceptance, in microseconds (key 9).
    pub acceptance_timeout_us: u64,
    /// How long a transfer may sit idle, in microseconds (key 10).
    pub idle_timeout_us: u64,
}

impl FileDropBinding {
    /// Returns whether this request disables the binding.
    pub fn disabled(&self) -> bool {
        self.destination.is_none()
    }

    /// Checks the binding's epoch, scope, and limits; `header_object_id` must name its surface.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when the producer epoch or context ID is zero, the surface ID and
    /// generation disagree, a disabled binding carries limits, an enabled binding lacks a
    /// destination or file limit, a limit or timeout is out of range, or the surface ID differs
    /// from `header_object_id`.
    pub fn validate(&self, header_object_id: u64) -> Result<(), MessageError> {
        self.producer_epoch
            .require_nonzero()
            .map_err(|_| invalid_value("SET_FILE_DROP_BINDING", 0, "must be nonzero"))?;
        validate_header_object(header_object_id, self.surface_id)?;
        if self.disabled() {
            require_nonzero("SET_FILE_DROP_BINDING", 1, self.context_id)?;
            if (self.surface_id == 0 && self.surface_generation != SurfaceGeneration::ZERO)
                || (self.surface_id != 0 && self.surface_generation.require_nonzero().is_err())
            {
                return Err(invalid_value(
                    "SET_FILE_DROP_BINDING",
                    3,
                    "does not match the scoped surface identity",
                ));
            }
            if self.maximum_file_bytes != 0
                || self.maximum_pending_offers != 0
                || self.maximum_active_transfers != 0
                || self.maximum_record_body != 0
                || self.acceptance_timeout_us != 0
                || self.idle_timeout_us != 0
            {
                return Err(invalid_value(
                    "SET_FILE_DROP_BINDING",
                    5,
                    "has nonzero limits while disabled",
                ));
            }
            return Ok(());
        }
        require_nonzero("SET_FILE_DROP_BINDING", 1, self.context_id)?;
        if self.surface_id == 0 {
            if self.surface_generation != SurfaceGeneration::ZERO {
                return Err(invalid_value(
                    "SET_FILE_DROP_BINDING",
                    3,
                    "must be zero for a target-wide binding",
                ));
            }
        } else {
            self.surface_generation.require_nonzero().map_err(|_| {
                invalid_value("SET_FILE_DROP_BINDING", 3, "must be nonzero for a surface")
            })?;
        }
        if self.destination.is_none() || self.maximum_file_bytes == 0 {
            return Err(invalid_value(
                "SET_FILE_DROP_BINDING",
                4,
                "requires a destination and nonzero file limit",
            ));
        }
        validate_binding_limits(
            self.maximum_pending_offers,
            self.maximum_active_transfers,
            self.maximum_record_body,
            self.acceptance_timeout_us,
            self.idle_timeout_us,
            "SET_FILE_DROP_BINDING",
        )
    }

    /// Encodes the `SET_FILE_DROP_BINDING` payload.
    ///
    /// # Errors
    ///
    /// Returns any error from [`FileDropBinding::validate`].
    pub fn payload(&self) -> Result<PayloadMap, MessageError> {
        self.validate(self.surface_id)?;
        Ok(vec![
            (0, Value::Unsigned(self.producer_epoch.get())),
            (1, Value::Unsigned(self.context_id)),
            (2, Value::Unsigned(self.surface_id)),
            (3, Value::Unsigned(self.surface_generation.get())),
            (
                4,
                Value::Unsigned(self.destination.map_or(0, |value| value as u64)),
            ),
            (5, Value::Unsigned(self.maximum_file_bytes)),
            (6, Value::Unsigned(self.maximum_pending_offers)),
            (7, Value::Unsigned(self.maximum_active_transfers)),
            (8, Value::Unsigned(u64::from(self.maximum_record_body))),
            (9, Value::Unsigned(self.acceptance_timeout_us)),
            (10, Value::Unsigned(self.idle_timeout_us)),
        ])
    }

    /// Decodes a `SET_FILE_DROP_BINDING` payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `payload` is not a strict `SET_FILE_DROP_BINDING` map, a field
    /// is missing or has the wrong type, the destination is unknown, or the binding fails
    /// [`FileDropBinding::validate`], or the payload's object ID differs from `header_object_id`.
    pub fn decode(header_object_id: u64, payload: &Value) -> Result<Self, MessageError> {
        let map = StrictMap::new(
            "SET_FILE_DROP_BINDING",
            payload,
            &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
        )?;
        let destination = match map.required_u64(4)? {
            0 => None,
            value => Some(value.try_into()?),
        };
        let binding = Self {
            producer_epoch: FileDropEpoch::new(map.required_u64(0)?),
            context_id: map.required_u64(1)?,
            surface_id: map.required_u64(2)?,
            surface_generation: SurfaceGeneration::new(map.required_u64(3)?),
            destination,
            maximum_file_bytes: map.required_u64(5)?,
            maximum_pending_offers: map.required_u64(6)?,
            maximum_active_transfers: map.required_u64(7)?,
            maximum_record_body: map.required_u32(8)?,
            acceptance_timeout_us: map.required_u64(9)?,
            idle_timeout_us: map.required_u64(10)?,
        };
        binding.validate(header_object_id)?;
        Ok(binding)
    }
}

/// The presenter's `FILE_DROP_BOUND` reply: the binding's effective state and limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileDropGrant {
    /// The request's producer epoch (key 0).
    pub producer_epoch: FileDropEpoch,
    /// Presenter grant generation; zero only when disabled (key 1).
    pub grant_generation: FileDropGrantGeneration,
    /// Owning context (key 2).
    pub context_id: u64,
    /// Owned surface, or zero for a target-wide binding (key 3).
    pub surface_id: u64,
    /// Surface generation, or zero for a target-wide binding (key 4).
    pub surface_generation: SurfaceGeneration,
    /// Effective binding state (key 5).
    pub state: FileDropBindingState,
    /// Effective destination, or `None` when disabled (key 6).
    pub destination: Option<FileDropDestination>,
    /// Effective largest file, at most the requested value (key 7).
    pub maximum_file_bytes: u64,
    /// Effective pending-offer limit (key 8).
    pub maximum_pending_offers: u64,
    /// Effective active-transfer limit (key 9).
    pub maximum_active_transfers: u64,
    /// Effective receive record-body limit (key 10).
    pub maximum_record_body: u32,
    /// Effective acceptance timeout in microseconds (key 11).
    pub acceptance_timeout_us: u64,
    /// Effective idle timeout in microseconds (key 12).
    pub idle_timeout_us: u64,
    /// Bounded reason for the state (key 13).
    pub reason: u64,
}

impl FileDropGrant {
    /// Encodes the `FILE_DROP_BOUND` payload.
    pub fn payload(self) -> PayloadMap {
        vec![
            (0, Value::Unsigned(self.producer_epoch.get())),
            (1, Value::Unsigned(self.grant_generation.get())),
            (2, Value::Unsigned(self.context_id)),
            (3, Value::Unsigned(self.surface_id)),
            (4, Value::Unsigned(self.surface_generation.get())),
            (5, Value::Unsigned(self.state as u64)),
            (
                6,
                Value::Unsigned(self.destination.map_or(0, |value| value as u64)),
            ),
            (7, Value::Unsigned(self.maximum_file_bytes)),
            (8, Value::Unsigned(self.maximum_pending_offers)),
            (9, Value::Unsigned(self.maximum_active_transfers)),
            (10, Value::Unsigned(u64::from(self.maximum_record_body))),
            (11, Value::Unsigned(self.acceptance_timeout_us)),
            (12, Value::Unsigned(self.idle_timeout_us)),
            (13, Value::Unsigned(self.reason)),
        ]
    }

    /// Decodes a `FILE_DROP_BOUND` grant.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `payload` is not a strict `FILE_DROP_BOUND` map, a field is
    /// missing or has the wrong type, the destination or state is unknown, the producer epoch is
    /// zero, or the surface ID and generation disagree, or the payload's object ID differs from
    /// `header_object_id`.
    pub fn decode(header_object_id: u64, payload: &Value) -> Result<Self, MessageError> {
        let map = StrictMap::new(
            "FILE_DROP_BOUND",
            payload,
            &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13],
        )?;
        let destination = match map.required_u64(6)? {
            0 => None,
            value => Some(value.try_into()?),
        };
        let grant = Self {
            producer_epoch: FileDropEpoch::new(map.required_u64(0)?),
            grant_generation: FileDropGrantGeneration::new(map.required_u64(1)?),
            context_id: map.required_u64(2)?,
            surface_id: map.required_u64(3)?,
            surface_generation: SurfaceGeneration::new(map.required_u64(4)?),
            state: map.required_u64(5)?.try_into()?,
            destination,
            maximum_file_bytes: map.required_u64(7)?,
            maximum_pending_offers: map.required_u64(8)?,
            maximum_active_transfers: map.required_u64(9)?,
            maximum_record_body: map.required_u32(10)?,
            acceptance_timeout_us: map.required_u64(11)?,
            idle_timeout_us: map.required_u64(12)?,
            reason: map.required_u64(13)?,
        };
        validate_header_object(header_object_id, grant.surface_id)?;
        grant
            .producer_epoch
            .require_nonzero()
            .map_err(|_| invalid_value("FILE_DROP_BOUND", 0, "must be nonzero"))?;
        if (grant.surface_id == 0 && grant.surface_generation != SurfaceGeneration::ZERO)
            || (grant.surface_id != 0 && grant.surface_generation.require_nonzero().is_err())
        {
            return Err(invalid_value(
                "FILE_DROP_BOUND",
                4,
                "does not match the scoped surface identity",
            ));
        }
        if grant.state != FileDropBindingState::Disabled {
            grant
                .grant_generation
                .require_nonzero()
                .map_err(|_| invalid_value("FILE_DROP_BOUND", 1, "must be nonzero"))?;
            require_nonzero("FILE_DROP_BOUND", 2, grant.context_id)?;
            if grant.destination.is_none() || grant.maximum_file_bytes == 0 {
                return Err(invalid_value(
                    "FILE_DROP_BOUND",
                    6,
                    "enabled grant has no effective destination or file limit",
                ));
            }
            validate_binding_limits(
                grant.maximum_pending_offers,
                grant.maximum_active_transfers,
                grant.maximum_record_body,
                grant.acceptance_timeout_us,
                grant.idle_timeout_us,
                "FILE_DROP_BOUND",
            )?;
        } else if grant.state == FileDropBindingState::Disabled {
            require_nonzero("FILE_DROP_BOUND", 2, grant.context_id)?;
            if grant.grant_generation != FileDropGrantGeneration::ZERO
                || grant.destination.is_some()
                || grant.maximum_file_bytes != 0
                || grant.maximum_pending_offers != 0
                || grant.maximum_active_transfers != 0
                || grant.maximum_record_body != 0
                || grant.acceptance_timeout_us != 0
                || grant.idle_timeout_us != 0
            {
                return Err(invalid_value(
                    "FILE_DROP_BOUND",
                    1,
                    "disabled binding retains a live grant or limits",
                ));
            }
        }
        Ok(grant)
    }
}

/// The identity that offer keys 0 through 5 carry for one drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileDropTuple {
    /// The binding's producer epoch.
    pub producer_epoch: FileDropEpoch,
    /// The grant generation the offer was made under.
    pub grant_generation: FileDropGrantGeneration,
    /// Owning context.
    pub context_id: u64,
    /// Target surface, or zero for a target-wide binding.
    pub surface_id: u64,
    /// Surface generation, or zero for a target-wide binding.
    pub surface_generation: SurfaceGeneration,
    /// Nonzero drop ID; also the offer's record object ID.
    pub drop_id: u64,
}

impl FileDropTuple {
    fn payload(self) -> PayloadMap {
        vec![
            (0, Value::Unsigned(self.producer_epoch.get())),
            (1, Value::Unsigned(self.grant_generation.get())),
            (2, Value::Unsigned(self.context_id)),
            (3, Value::Unsigned(self.surface_id)),
            (4, Value::Unsigned(self.surface_generation.get())),
            (5, Value::Unsigned(self.drop_id)),
        ]
    }

    fn decode(schema: &'static str, map: &StrictMap<'_>) -> Result<Self, MessageError> {
        let tuple = Self {
            producer_epoch: FileDropEpoch::new(map.required_u64(0)?),
            grant_generation: FileDropGrantGeneration::new(map.required_u64(1)?),
            context_id: require_nonzero(schema, 2, map.required_u64(2)?)?,
            surface_id: map.required_u64(3)?,
            surface_generation: SurfaceGeneration::new(map.required_u64(4)?),
            drop_id: require_nonzero(schema, 5, map.required_u64(5)?)?,
        };
        tuple
            .producer_epoch
            .require_nonzero()
            .map_err(|_| invalid_value(schema, 0, "must be nonzero"))?;
        tuple
            .grant_generation
            .require_nonzero()
            .map_err(|_| invalid_value(schema, 1, "must be nonzero"))?;
        if tuple.surface_id == 0 {
            if tuple.surface_generation != SurfaceGeneration::ZERO {
                return Err(invalid_value(
                    schema,
                    4,
                    "must be zero for a target-wide drop",
                ));
            }
        } else {
            tuple
                .surface_generation
                .require_nonzero()
                .map_err(|_| invalid_value(schema, 4, "must be nonzero for a surface drop"))?;
        }
        Ok(tuple)
    }
}

/// The presenter's `FILE_DROP_OFFER` event for one dropped file (file drop §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDropOffer {
    /// The drop's identity (keys 0 through 5).
    pub binding: FileDropTuple,
    /// Inert UTF-8 basename of at most 255 bytes (key 6).
    pub suggested_name: String,
    /// Exact file length, possibly zero (key 7).
    pub declared_length: u64,
}

impl FileDropOffer {
    /// Encodes the `FILE_DROP_OFFER` payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::InvalidValue`] when the suggested name fails
    /// [`validate_suggested_name`].
    pub fn payload(&self) -> Result<PayloadMap, MessageError> {
        validate_suggested_name(&self.suggested_name)?;
        let mut payload = self.binding.payload();
        payload.push((6, Value::Text(self.suggested_name.clone())));
        payload.push((7, Value::Unsigned(self.declared_length)));
        Ok(payload)
    }

    /// Decodes a `FILE_DROP_OFFER` payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `payload` is not a strict `FILE_DROP_OFFER` map, a field is
    /// missing or has the wrong type or the suggested name fails [`validate_suggested_name`], or
    /// the payload's object ID differs from `header_object_id`.
    pub fn decode(header_object_id: u64, payload: &Value) -> Result<Self, MessageError> {
        let map = StrictMap::new("FILE_DROP_OFFER", payload, &[0, 1, 2, 3, 4, 5, 6, 7])?;
        let offer = Self {
            binding: FileDropTuple::decode("FILE_DROP_OFFER", &map)?,
            suggested_name: map.required_text(6)?.to_owned(),
            declared_length: map.required_u64(7)?,
        };
        validate_header_object(header_object_id, offer.binding.drop_id)?;
        validate_suggested_name(&offer.suggested_name)?;
        Ok(offer)
    }
}

/// The producer's `ACCEPT_FILE_DROP` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcceptFileDrop {
    /// The offer's identity (keys 0 through 5).
    pub binding: FileDropTuple,
    /// Nonzero transfer ID (key 6).
    pub transfer_id: u64,
    /// Initial transfer generation, exactly one (key 7).
    pub transfer_generation: FileTransferGeneration,
    /// Largest record body the producer receives (key 8).
    pub maximum_record_body: u32,
    /// Initial cumulative `FILE_DATA` body-byte allowance (key 9).
    pub initial_maximum_body_bytes: u64,
    /// Initial cumulative `FILE_DATA` record allowance (key 10).
    pub initial_maximum_records: u64,
}

impl AcceptFileDrop {
    /// Encodes the `ACCEPT_FILE_DROP` payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when the transfer ID is zero, the initial generation is not one, or
    /// the initial credit is invalid.
    pub fn payload(self) -> Result<PayloadMap, MessageError> {
        self.validate(self.binding.drop_id)?;
        let mut payload = self.binding.payload();
        payload.extend([
            (6, Value::Unsigned(self.transfer_id)),
            (7, Value::Unsigned(self.transfer_generation.get())),
            (8, Value::Unsigned(u64::from(self.maximum_record_body))),
            (9, Value::Unsigned(self.initial_maximum_body_bytes)),
            (10, Value::Unsigned(self.initial_maximum_records)),
        ]);
        Ok(payload)
    }

    /// Decodes an `ACCEPT_FILE_DROP` payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `payload` is not a strict `ACCEPT_FILE_DROP` map, a field is
    /// missing or has the wrong type, the transfer ID is zero, the initial generation is not one,
    /// or the initial credit is invalid, or the payload's object ID differs from
    /// `header_object_id`.
    pub fn decode(header_object_id: u64, payload: &Value) -> Result<Self, MessageError> {
        let map = StrictMap::new(
            "ACCEPT_FILE_DROP",
            payload,
            &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
        )?;
        let accepted = Self {
            binding: FileDropTuple::decode("ACCEPT_FILE_DROP", &map)?,
            transfer_id: map.required_u64(6)?,
            transfer_generation: FileTransferGeneration::new(map.required_u64(7)?),
            maximum_record_body: map.required_u32(8)?,
            initial_maximum_body_bytes: map.required_u64(9)?,
            initial_maximum_records: map.required_u64(10)?,
        };
        accepted.validate(header_object_id)?;
        Ok(accepted)
    }

    fn validate(self, header_object_id: u64) -> Result<(), MessageError> {
        validate_header_object(header_object_id, self.binding.drop_id)?;
        require_nonzero("ACCEPT_FILE_DROP", 6, self.transfer_id)?;
        if self.transfer_generation != FileTransferGeneration::ONE {
            return Err(invalid_value(
                "ACCEPT_FILE_DROP",
                7,
                "initial generation must be one",
            ));
        }
        validate_credit(
            self.maximum_record_body,
            self.initial_maximum_body_bytes,
            self.initial_maximum_records,
            "ACCEPT_FILE_DROP",
        )
    }
}

/// The presenter's `FILE_DROP_ACCEPTED` reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileDropAccepted {
    /// The accepted drop.
    pub drop_id: u64,
    /// The transfer the producer opens.
    pub transfer_id: u64,
    /// The generation the producer opens.
    pub transfer_generation: FileTransferGeneration,
    /// How long the presenter waits for `FILE_TRANSFER_OPEN`, in microseconds.
    pub open_timeout_us: u64,
}

/// A `CANCEL_FILE_DROP` request, or the matching `FILE_DROP_CANCELLED` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CancelFileDrop {
    /// The drop's identity (keys 0 through 5).
    pub binding: FileDropTuple,
    /// Registered cancellation reason (key 6).
    pub reason: u64,
}

impl CancelFileDrop {
    /// Encodes the cancellation payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::InvalidValue`] for an unregistered cancellation reason.
    pub fn payload(self) -> Result<PayloadMap, MessageError> {
        if self.reason > 7 {
            return Err(invalid_value(
                "CANCEL_FILE_DROP",
                6,
                "has an unknown cancellation reason",
            ));
        }
        let mut payload = self.binding.payload();
        payload.push((6, Value::Unsigned(self.reason)));
        Ok(payload)
    }

    /// Decodes a cancellation payload for the record named by `schema`.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `payload` is not a strict map for `schema`, a field is missing
    /// or has the wrong type, the cancellation reason is unregistered, or the payload's object ID
    /// differs from `header_object_id`.
    pub fn decode(
        schema: &'static str,
        header_object_id: u64,
        payload: &Value,
    ) -> Result<Self, MessageError> {
        let map = StrictMap::new(schema, payload, &[0, 1, 2, 3, 4, 5, 6])?;
        let cancelled = Self {
            binding: FileDropTuple::decode(schema, &map)?,
            reason: map.required_u64(6)?,
        };
        validate_header_object(header_object_id, cancelled.binding.drop_id)?;
        if cancelled.reason > 7 {
            return Err(invalid_value(
                schema,
                6,
                "has an unknown cancellation reason",
            ));
        }
        Ok(cancelled)
    }
}

/// The producer's `ADVANCE_FILE_TRANSFER` request to resume on a new generation (file drop §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdvanceFileTransfer {
    /// Owning context.
    pub context_id: u64,
    /// Target surface, or zero for a target-wide binding.
    pub surface_id: u64,
    /// The drop being transferred.
    pub drop_id: u64,
    /// The transfer; also the record object ID.
    pub transfer_id: u64,
    /// The generation the producer believes is current.
    pub expected_generation: FileTransferGeneration,
    /// The exactly-next generation.
    pub new_generation: FileTransferGeneration,
    /// Bytes the producer has durably received.
    pub committed_offset: u64,
    /// Initial body-byte allowance for the new generation.
    pub maximum_body_bytes: u64,
    /// Initial record allowance for the new generation.
    pub maximum_records: u64,
}

impl AdvanceFileTransfer {
    /// Encodes the `ADVANCE_FILE_TRANSFER` payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when an ID or generation is zero, the new generation does not
    /// follow the expected one, or the credit is invalid.
    pub fn payload(self) -> Result<PayloadMap, MessageError> {
        self.validate(self.transfer_id)?;
        Ok(vec![
            (0, Value::Unsigned(self.context_id)),
            (1, Value::Unsigned(self.surface_id)),
            (2, Value::Unsigned(self.drop_id)),
            (3, Value::Unsigned(self.transfer_id)),
            (4, Value::Unsigned(self.expected_generation.get())),
            (5, Value::Unsigned(self.new_generation.get())),
            (6, Value::Unsigned(self.committed_offset)),
            (7, Value::Unsigned(self.maximum_body_bytes)),
            (8, Value::Unsigned(self.maximum_records)),
        ])
    }

    /// Decodes an `ADVANCE_FILE_TRANSFER` payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `payload` is not a strict `ADVANCE_FILE_TRANSFER` map, a field
    /// is missing or has the wrong type, an ID or generation is zero, the generations are not
    /// consecutive, or the credit is invalid, or the payload's object ID differs from
    /// `header_object_id`.
    pub fn decode(header_object_id: u64, payload: &Value) -> Result<Self, MessageError> {
        let map = StrictMap::new(
            "ADVANCE_FILE_TRANSFER",
            payload,
            &[0, 1, 2, 3, 4, 5, 6, 7, 8],
        )?;
        let advance = Self {
            context_id: map.required_u64(0)?,
            surface_id: map.required_u64(1)?,
            drop_id: map.required_u64(2)?,
            transfer_id: map.required_u64(3)?,
            expected_generation: FileTransferGeneration::new(map.required_u64(4)?),
            new_generation: FileTransferGeneration::new(map.required_u64(5)?),
            committed_offset: map.required_u64(6)?,
            maximum_body_bytes: map.required_u64(7)?,
            maximum_records: map.required_u64(8)?,
        };
        advance.validate(header_object_id)?;
        Ok(advance)
    }

    fn validate(self, header_object_id: u64) -> Result<(), MessageError> {
        validate_header_object(header_object_id, self.transfer_id)?;
        for (key, value) in [
            (0, self.context_id),
            (2, self.drop_id),
            (3, self.transfer_id),
        ] {
            require_nonzero("ADVANCE_FILE_TRANSFER", key, value)?;
        }
        self.expected_generation
            .require_nonzero()
            .map_err(|_| invalid_value("ADVANCE_FILE_TRANSFER", 4, "must be nonzero"))?;
        let expected = self
            .expected_generation
            .advance()
            .map_err(|_| invalid_value("ADVANCE_FILE_TRANSFER", 5, "generation exhausted"))?;
        if self.new_generation != expected {
            return Err(invalid_value(
                "ADVANCE_FILE_TRANSFER",
                5,
                "is not exactly the next generation",
            ));
        }
        if (self.maximum_body_bytes == 0) != (self.maximum_records == 0) {
            return Err(invalid_value(
                "ADVANCE_FILE_TRANSFER",
                7,
                "has inconsistent zero initial credit",
            ));
        }
        Ok(())
    }
}

/// The presenter's `FILE_TRANSFER_ADVANCED` reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileTransferAdvanced {
    /// The advanced transfer.
    pub transfer_id: u64,
    /// The new current generation.
    pub generation: FileTransferGeneration,
    /// The offset the new generation resumes from.
    pub committed_offset: u64,
    /// How long the presenter waits for `FILE_TRANSFER_OPEN`, in microseconds.
    pub open_timeout_us: u64,
}

impl FileTransferAdvanced {
    /// Encodes the `FILE_TRANSFER_ADVANCED` payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::InvalidValue`] when the transfer ID or generation is zero or the
    /// open timeout is out of range.
    pub fn payload(self) -> Result<PayloadMap, MessageError> {
        require_nonzero("FILE_TRANSFER_ADVANCED", 0, self.transfer_id)?;
        self.generation
            .require_nonzero()
            .map_err(|_| invalid_value("FILE_TRANSFER_ADVANCED", 1, "must be nonzero"))?;
        validate_deadline("FILE_TRANSFER_ADVANCED", 3, self.open_timeout_us)?;
        Ok(vec![
            (0, Value::Unsigned(self.transfer_id)),
            (1, Value::Unsigned(self.generation.get())),
            (2, Value::Unsigned(self.committed_offset)),
            (3, Value::Unsigned(self.open_timeout_us)),
        ])
    }

    /// Decodes a `FILE_TRANSFER_ADVANCED` payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `payload` is not a strict `FILE_TRANSFER_ADVANCED` map, a
    /// field is missing or has the wrong type, the transfer ID or generation is zero, or the open
    /// timeout is out of range, or the payload's object ID differs from `header_object_id`.
    pub fn decode(header_object_id: u64, payload: &Value) -> Result<Self, MessageError> {
        let map = StrictMap::new("FILE_TRANSFER_ADVANCED", payload, &[0, 1, 2, 3])?;
        let advanced = Self {
            transfer_id: map.required_u64(0)?,
            generation: FileTransferGeneration::new(map.required_u64(1)?),
            committed_offset: map.required_u64(2)?,
            open_timeout_us: map.required_u64(3)?,
        };
        advanced.payload()?;
        validate_header_object(header_object_id, advanced.transfer_id)?;
        Ok(advanced)
    }
}

/// The producer's `QUERY_FILE_DROP` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryFileDrop {
    /// The drop to report.
    pub drop_id: u64,
}

impl QueryFileDrop {
    /// Encodes the `QUERY_FILE_DROP` payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::InvalidValue`] when the drop ID is zero.
    pub fn payload(self) -> Result<PayloadMap, MessageError> {
        require_nonzero("QUERY_FILE_DROP", 0, self.drop_id)?;
        Ok(vec![(0, Value::Unsigned(self.drop_id))])
    }

    /// Decodes a `QUERY_FILE_DROP` payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `payload` is not a strict `QUERY_FILE_DROP` map, a field is
    /// missing or has the wrong type or the drop ID is zero, or the payload's object ID differs
    /// from `header_object_id`.
    pub fn decode(header_object_id: u64, payload: &Value) -> Result<Self, MessageError> {
        let map = StrictMap::new("QUERY_FILE_DROP", payload, &[0])?;
        let query = Self {
            drop_id: require_nonzero("QUERY_FILE_DROP", 0, map.required_u64(0)?)?,
        };
        validate_header_object(header_object_id, query.drop_id)?;
        Ok(query)
    }
}

/// A drop's state as `FILE_DROP_STATUS` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum FileDropState {
    /// Offered and waiting for acceptance.
    Offered = 1,
    /// Accepted; no file transfer is open yet.
    Accepted = 2,
    /// File bytes are being transferred.
    Transferring = 3,
    /// The producer committed the file.
    Committed = 4,
    /// Either side cancelled the drop.
    Cancelled = 5,
    /// The transfer ended without a commit.
    Failed = 6,
}

impl TryFrom<u64> for FileDropState {
    type Error = MessageError;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Offered),
            2 => Ok(Self::Accepted),
            3 => Ok(Self::Transferring),
            4 => Ok(Self::Committed),
            5 => Ok(Self::Cancelled),
            6 => Ok(Self::Failed),
            _ => Err(invalid_value("FILE_DROP_STATUS", 1, "has an unknown state")),
        }
    }
}

/// The presenter's `FILE_DROP_STATUS` reply; it never carries a directory or path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDropStatus {
    /// The reported drop.
    pub drop_id: u64,
    /// The drop's state.
    pub state: FileDropState,
    /// The drop's transfer, or zero before acceptance.
    pub transfer_id: u64,
    /// The transfer's current generation.
    pub generation: FileTransferGeneration,
    /// Bytes committed so far.
    pub committed_offset: u64,
    /// The terminal result, once there is one.
    pub result: Option<FileResultCode>,
    /// The committed basename, or empty.
    pub final_name: String,
}

impl FileDropStatus {
    /// Encodes the `FILE_DROP_STATUS` payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::InvalidValue`] when the drop ID is zero, an accepted or later state
    /// lacks a transfer ID or generation, the result does not match the state, or the final name is
    /// unsafe.
    pub fn payload(&self) -> Result<PayloadMap, MessageError> {
        require_nonzero("FILE_DROP_STATUS", 0, self.drop_id)?;
        if matches!(
            self.state,
            FileDropState::Accepted | FileDropState::Transferring | FileDropState::Committed
        ) {
            require_nonzero("FILE_DROP_STATUS", 2, self.transfer_id)?;
            self.generation
                .require_nonzero()
                .map_err(|_| invalid_value("FILE_DROP_STATUS", 3, "must be nonzero"))?;
        }
        if self.state == FileDropState::Committed {
            if !matches!(
                self.result,
                Some(FileResultCode::Committed | FileResultCode::AlreadyCommitted)
            ) {
                return Err(invalid_value(
                    "FILE_DROP_STATUS",
                    5,
                    "committed state requires a successful result",
                ));
            }
            validate_suggested_name(&self.final_name)?;
        } else if self.state == FileDropState::Cancelled {
            if self.result != Some(FileResultCode::Cancelled) {
                return Err(invalid_value(
                    "FILE_DROP_STATUS",
                    5,
                    "cancelled state requires a cancelled result",
                ));
            }
        } else if self.state == FileDropState::Failed {
            if !matches!(
                self.result,
                Some(
                    FileResultCode::Rejected
                        | FileResultCode::HashMismatch
                        | FileResultCode::IoError
                )
            ) {
                return Err(invalid_value(
                    "FILE_DROP_STATUS",
                    5,
                    "failed state requires a failure result",
                ));
            }
        } else if self.result.is_some() {
            return Err(invalid_value(
                "FILE_DROP_STATUS",
                5,
                "nonterminal state carries a result",
            ));
        }
        if self.state != FileDropState::Committed && !self.final_name.is_empty() {
            return Err(invalid_value(
                "FILE_DROP_STATUS",
                6,
                "has a final name before commit",
            ));
        }
        Ok(vec![
            (0, Value::Unsigned(self.drop_id)),
            (1, Value::Unsigned(self.state as u64)),
            (2, Value::Unsigned(self.transfer_id)),
            (3, Value::Unsigned(self.generation.get())),
            (4, Value::Unsigned(self.committed_offset)),
            (
                5,
                Value::Unsigned(self.result.map_or(u64::MAX, |result| result as u64)),
            ),
            (6, Value::Text(self.final_name.clone())),
        ])
    }

    /// Decodes a `FILE_DROP_STATUS` payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `payload` is not a strict `FILE_DROP_STATUS` map, a field is
    /// missing or has the wrong type, the state or result is unknown, or the status fails the rules
    /// of [`FileDropStatus::payload`], or the payload's object ID differs from `header_object_id`.
    pub fn decode(header_object_id: u64, payload: &Value) -> Result<Self, MessageError> {
        let map = StrictMap::new("FILE_DROP_STATUS", payload, &[0, 1, 2, 3, 4, 5, 6])?;
        let result = match map.required_u64(5)? {
            u64::MAX => None,
            value => Some(value.try_into()?),
        };
        let status = Self {
            drop_id: map.required_u64(0)?,
            state: map.required_u64(1)?.try_into()?,
            transfer_id: map.required_u64(2)?,
            generation: FileTransferGeneration::new(map.required_u64(3)?),
            committed_offset: map.required_u64(4)?,
            result,
            final_name: map.required_text(6)?.to_owned(),
        };
        status.payload()?;
        validate_header_object(header_object_id, status.drop_id)?;
        Ok(status)
    }
}

impl FileDropAccepted {
    /// Encodes the `FILE_DROP_ACCEPTED` payload.
    pub fn payload(self) -> PayloadMap {
        vec![
            (0, Value::Unsigned(self.drop_id)),
            (1, Value::Unsigned(self.transfer_id)),
            (2, Value::Unsigned(self.transfer_generation.get())),
            (3, Value::Unsigned(self.open_timeout_us)),
        ]
    }

    /// Decodes a `FILE_DROP_ACCEPTED` reply.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `payload` is not a strict `FILE_DROP_ACCEPTED` map, a field is
    /// missing or has the wrong type, the drop ID, transfer ID, or generation is zero, or the open
    /// timeout is out of range, or the payload's object ID differs from `header_object_id`.
    pub fn decode(header_object_id: u64, payload: &Value) -> Result<Self, MessageError> {
        let map = StrictMap::new("FILE_DROP_ACCEPTED", payload, &[0, 1, 2, 3])?;
        let value = Self {
            drop_id: require_nonzero("FILE_DROP_ACCEPTED", 0, map.required_u64(0)?)?,
            transfer_id: require_nonzero("FILE_DROP_ACCEPTED", 1, map.required_u64(1)?)?,
            transfer_generation: FileTransferGeneration::new(map.required_u64(2)?),
            open_timeout_us: map.required_u64(3)?,
        };
        validate_header_object(header_object_id, value.drop_id)?;
        value
            .transfer_generation
            .require_nonzero()
            .map_err(|_| invalid_value("FILE_DROP_ACCEPTED", 2, "must be nonzero"))?;
        validate_deadline("FILE_DROP_ACCEPTED", 3, value.open_timeout_us)?;
        Ok(value)
    }
}

/// The first record of a file-transfer connection, authenticated with the session channel key.
///
/// `Debug` redacts the authentication tag, and dropping the value zeroizes it.
#[derive(Clone, PartialEq, Eq)]
pub struct FileTransferOpen {
    /// Session that owns the channel key (key 0).
    pub session_id: u64,
    /// Owning context (key 1).
    pub context_id: u64,
    /// Target surface, possibly zero (key 2).
    pub surface_id: u64,
    /// The binding's producer epoch (key 12).
    pub producer_epoch: FileDropEpoch,
    /// The presenter grant generation (key 13).
    pub grant_generation: FileDropGrantGeneration,
    /// Surface generation, or zero for a target-wide binding (key 14).
    pub surface_generation: SurfaceGeneration,
    /// The drop being transferred (key 3).
    pub drop_id: u64,
    /// The accepted transfer (key 4).
    pub transfer_id: u64,
    /// The generation this connection carries (key 5).
    pub transfer_generation: FileTransferGeneration,
    /// The receiver's committed resume offset (key 6).
    pub resume_offset: u64,
    /// Largest record body the receiver accepts (key 7).
    pub maximum_record_body: u32,
    /// Initial cumulative body-byte allowance (key 8).
    pub maximum_body_bytes: u64,
    /// Initial cumulative record allowance (key 9).
    pub maximum_records: u64,
    /// Fresh client nonce (key 10).
    pub client_nonce: [u8; FILE_TRANSFER_NONCE_BYTES],
    /// Truncated HMAC over the other fields (key 11).
    pub authentication_tag: [u8; FILE_TRANSFER_TAG_BYTES],
}

impl fmt::Debug for FileTransferOpen {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FileTransferOpen")
            .field("session_id", &self.session_id)
            .field("context_id", &self.context_id)
            .field("surface_id", &self.surface_id)
            .field("producer_epoch", &self.producer_epoch)
            .field("grant_generation", &self.grant_generation)
            .field("surface_generation", &self.surface_generation)
            .field("drop_id", &self.drop_id)
            .field("transfer_id", &self.transfer_id)
            .field("transfer_generation", &self.transfer_generation)
            .field("resume_offset", &self.resume_offset)
            .field("maximum_record_body", &self.maximum_record_body)
            .field("maximum_body_bytes", &self.maximum_body_bytes)
            .field("maximum_records", &self.maximum_records)
            .field("client_nonce", &self.client_nonce)
            .field("authentication_tag", &"[REDACTED]")
            .finish()
    }
}

impl Drop for FileTransferOpen {
    fn drop(&mut self) {
        self.authentication_tag.zeroize();
    }
}

impl FileTransferOpen {
    /// Sets `authentication_tag` from `session_channel_key` and every other field.
    ///
    /// Sign after the binding fields are final; any later field change invalidates the tag.
    pub fn sign(&mut self, session_channel_key: &ChannelKey) {
        self.authentication_tag = auth::file_transfer_tag(session_channel_key, self);
    }

    /// Checks `authentication_tag` against `session_channel_key` in constant time.
    pub fn verify(&self, session_channel_key: &ChannelKey) -> bool {
        auth::verify_tag(
            &auth::file_transfer_tag(session_channel_key, self),
            &self.authentication_tag,
        )
    }

    /// Encodes the `FILE_TRANSFER_OPEN` body.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::InvalidValue`] when a required ID, generation, or epoch is zero, the
    /// surface ID and generation disagree, or the credit is invalid.
    pub fn encode(&self) -> Result<Vec<u8>, MessageError> {
        self.validate()?;
        encode_raw(vec![
            (0, Value::Unsigned(self.session_id)),
            (1, Value::Unsigned(self.context_id)),
            (2, Value::Unsigned(self.surface_id)),
            (3, Value::Unsigned(self.drop_id)),
            (4, Value::Unsigned(self.transfer_id)),
            (5, Value::Unsigned(self.transfer_generation.get())),
            (6, Value::Unsigned(self.resume_offset)),
            (7, Value::Unsigned(u64::from(self.maximum_record_body))),
            (8, Value::Unsigned(self.maximum_body_bytes)),
            (9, Value::Unsigned(self.maximum_records)),
            (10, Value::Bytes(self.client_nonce.to_vec())),
            (11, Value::Bytes(self.authentication_tag.to_vec())),
            (12, Value::Unsigned(self.producer_epoch.get())),
            (13, Value::Unsigned(self.grant_generation.get())),
            (14, Value::Unsigned(self.surface_generation.get())),
        ])
    }

    /// Decodes a `FILE_TRANSFER_OPEN` body.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `body` is not canonical CBOR, is not a strict
    /// `FILE_TRANSFER_OPEN` map, a field is missing or has the wrong type, or the open fails the
    /// rules of [`FileTransferOpen::encode`].
    pub fn decode(body: &[u8]) -> Result<Self, MessageError> {
        let value = zeroize::Zeroizing::new(cbor::decode(body)?);
        let map = StrictMap::new(
            "FILE_TRANSFER_OPEN",
            &value,
            &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14],
        )?;
        let open = Self {
            session_id: map.required_u64(0)?,
            context_id: map.required_u64(1)?,
            surface_id: map.required_u64(2)?,
            producer_epoch: FileDropEpoch::new(map.required_u64(12)?),
            grant_generation: FileDropGrantGeneration::new(map.required_u64(13)?),
            surface_generation: SurfaceGeneration::new(map.required_u64(14)?),
            drop_id: map.required_u64(3)?,
            transfer_id: map.required_u64(4)?,
            transfer_generation: FileTransferGeneration::new(map.required_u64(5)?),
            resume_offset: map.required_u64(6)?,
            maximum_record_body: map.required_u32(7)?,
            maximum_body_bytes: map.required_u64(8)?,
            maximum_records: map.required_u64(9)?,
            client_nonce: map.required_fixed_bytes(10)?,
            authentication_tag: map.required_fixed_bytes(11)?,
        };
        open.validate()?;
        Ok(open)
    }

    fn validate(&self) -> Result<(), MessageError> {
        for (key, value) in [
            (0, self.session_id),
            (1, self.context_id),
            (3, self.drop_id),
            (4, self.transfer_id),
        ] {
            require_nonzero("FILE_TRANSFER_OPEN", key, value)?;
        }
        self.transfer_generation
            .require_nonzero()
            .map_err(|_| invalid_value("FILE_TRANSFER_OPEN", 5, "must be nonzero"))?;
        self.producer_epoch
            .require_nonzero()
            .map_err(|_| invalid_value("FILE_TRANSFER_OPEN", 12, "must be nonzero"))?;
        self.grant_generation
            .require_nonzero()
            .map_err(|_| invalid_value("FILE_TRANSFER_OPEN", 13, "must be nonzero"))?;
        if (self.surface_id == 0 && self.surface_generation != SurfaceGeneration::ZERO)
            || (self.surface_id != 0 && self.surface_generation.require_nonzero().is_err())
        {
            return Err(invalid_value(
                "FILE_TRANSFER_OPEN",
                14,
                "does not match the scoped surface identity",
            ));
        }
        validate_credit(
            self.maximum_record_body,
            self.maximum_body_bytes,
            self.maximum_records,
            "FILE_TRANSFER_OPEN",
        )
    }
}

/// The presenter's `FILE_TRANSFER_ACCEPTED` reply, sent before any file data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileTransferAccepted {
    /// The accepted transfer.
    pub transfer_id: u64,
    /// The accepted generation.
    pub transfer_generation: FileTransferGeneration,
    /// The offset the first `FILE_DATA` starts at.
    pub resume_offset: u64,
}

impl FileTransferAccepted {
    /// Encodes the `FILE_TRANSFER_ACCEPTED` body.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::InvalidValue`] when the transfer ID or generation is zero.
    pub fn encode(self) -> Result<Vec<u8>, MessageError> {
        require_nonzero("FILE_TRANSFER_ACCEPTED", 0, self.transfer_id)?;
        self.transfer_generation
            .require_nonzero()
            .map_err(|_| invalid_value("FILE_TRANSFER_ACCEPTED", 1, "must be nonzero"))?;
        encode_raw(vec![
            (0, Value::Unsigned(self.transfer_id)),
            (1, Value::Unsigned(self.transfer_generation.get())),
            (2, Value::Unsigned(self.resume_offset)),
        ])
    }

    /// Decodes a `FILE_TRANSFER_ACCEPTED` body.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `body` is not canonical CBOR, is not a strict
    /// `FILE_TRANSFER_ACCEPTED` map, a field is missing or has the wrong type, or the transfer ID
    /// or generation is zero.
    pub fn decode(body: &[u8]) -> Result<Self, MessageError> {
        let value = cbor::decode(body)?;
        let map = StrictMap::new("FILE_TRANSFER_ACCEPTED", &value, &[0, 1, 2])?;
        let accepted = Self {
            transfer_id: require_nonzero("FILE_TRANSFER_ACCEPTED", 0, map.required_u64(0)?)?,
            transfer_generation: FileTransferGeneration::new(map.required_u64(1)?),
            resume_offset: map.required_u64(2)?,
        };
        accepted
            .transfer_generation
            .require_nonzero()
            .map_err(|_| invalid_value("FILE_TRANSFER_ACCEPTED", 1, "must be nonzero"))?;
        Ok(accepted)
    }
}

/// The producer's `MAX_FILE_DATA` credit update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaximumFileData {
    /// The credited transfer.
    pub transfer_id: u64,
    /// The credited generation.
    pub transfer_generation: FileTransferGeneration,
    /// New cumulative body-byte allowance.
    pub maximum_body_bytes: u64,
    /// New cumulative record allowance.
    pub maximum_records: u64,
}

impl MaximumFileData {
    /// Encodes the `MAX_FILE_DATA` body.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::InvalidValue`] when the transfer ID or generation is zero or either
    /// credit field is zero.
    pub fn encode(self) -> Result<Vec<u8>, MessageError> {
        require_nonzero("MAX_FILE_DATA", 0, self.transfer_id)?;
        self.transfer_generation
            .require_nonzero()
            .map_err(|_| invalid_value("MAX_FILE_DATA", 1, "must be nonzero"))?;
        if self.maximum_body_bytes == 0 || self.maximum_records == 0 {
            return Err(invalid_value("MAX_FILE_DATA", 2, "has zero credit"));
        }
        encode_raw(vec![
            (0, Value::Unsigned(self.transfer_id)),
            (1, Value::Unsigned(self.transfer_generation.get())),
            (2, Value::Unsigned(self.maximum_body_bytes)),
            (3, Value::Unsigned(self.maximum_records)),
        ])
    }

    /// Decodes a `MAX_FILE_DATA` body.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `body` is not canonical CBOR, is not a strict `MAX_FILE_DATA`
    /// map, a field is missing or has the wrong type, or it fails the rules of
    /// [`MaximumFileData::encode`].
    pub fn decode(body: &[u8]) -> Result<Self, MessageError> {
        let value = cbor::decode(body)?;
        let map = StrictMap::new("MAX_FILE_DATA", &value, &[0, 1, 2, 3])?;
        let maximum = Self {
            transfer_id: require_nonzero("MAX_FILE_DATA", 0, map.required_u64(0)?)?,
            transfer_generation: FileTransferGeneration::new(map.required_u64(1)?),
            maximum_body_bytes: map.required_u64(2)?,
            maximum_records: map.required_u64(3)?,
        };
        maximum.encode()?;
        Ok(maximum)
    }
}

/// The presenter's `FILE_FINISH`, sent after exactly the offered length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileFinish {
    /// The finished transfer.
    pub transfer_id: u64,
    /// The generation that finished.
    pub transfer_generation: FileTransferGeneration,
    /// Total bytes sent.
    pub final_length: u64,
    /// SHA-256 of the bytes read from the retained source handle.
    pub sha256: [u8; FILE_HASH_BYTES],
}

impl FileFinish {
    /// Encodes the `FILE_FINISH` body.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::InvalidValue`] when the transfer ID or generation is zero.
    pub fn encode(self) -> Result<Vec<u8>, MessageError> {
        require_nonzero("FILE_FINISH", 0, self.transfer_id)?;
        self.transfer_generation
            .require_nonzero()
            .map_err(|_| invalid_value("FILE_FINISH", 1, "must be nonzero"))?;
        encode_raw(vec![
            (0, Value::Unsigned(self.transfer_id)),
            (1, Value::Unsigned(self.transfer_generation.get())),
            (2, Value::Unsigned(self.final_length)),
            (3, Value::Bytes(self.sha256.to_vec())),
        ])
    }

    /// Decodes a `FILE_FINISH` body.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `body` is not canonical CBOR, is not a strict `FILE_FINISH`
    /// map, a field is missing or has the wrong type, the digest is not 32 bytes, or the transfer
    /// ID or generation is zero.
    pub fn decode(body: &[u8]) -> Result<Self, MessageError> {
        let value = cbor::decode(body)?;
        let map = StrictMap::new("FILE_FINISH", &value, &[0, 1, 2, 3])?;
        let finish = Self {
            transfer_id: require_nonzero("FILE_FINISH", 0, map.required_u64(0)?)?,
            transfer_generation: FileTransferGeneration::new(map.required_u64(1)?),
            final_length: map.required_u64(2)?,
            sha256: map.required_fixed_bytes(3)?,
        };
        finish
            .transfer_generation
            .require_nonzero()
            .map_err(|_| invalid_value("FILE_FINISH", 1, "must be nonzero"))?;
        Ok(finish)
    }
}

/// The outcome a `FILE_RESULT` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
#[non_exhaustive]
pub enum FileResultCode {
    /// The file was committed.
    Committed = 0,
    /// The producer refused the file.
    Rejected = 1,
    /// The transfer was cancelled.
    Cancelled = 2,
    /// The received bytes did not match `FILE_FINISH`.
    HashMismatch = 3,
    /// Writing or committing the file failed.
    IoError = 4,
    /// A resumed transfer whose file was already committed.
    AlreadyCommitted = 5,
}

impl TryFrom<u64> for FileResultCode {
    type Error = MessageError;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Committed),
            1 => Ok(Self::Rejected),
            2 => Ok(Self::Cancelled),
            3 => Ok(Self::HashMismatch),
            4 => Ok(Self::IoError),
            5 => Ok(Self::AlreadyCommitted),
            _ => Err(invalid_value("FILE_RESULT", 2, "has an unknown result")),
        }
    }
}

/// The producer's `FILE_RESULT` for one transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileResult {
    /// The transfer the result is for.
    pub transfer_id: u64,
    /// The generation the result is for.
    pub transfer_generation: FileTransferGeneration,
    /// The outcome.
    pub result: FileResultCode,
    /// Bytes committed.
    pub committed_length: u64,
    /// The committed basename; empty unless the result is a success.
    pub final_name: String,
    /// The committed absolute path, carried only under `file-drop-path-v1` on a successful result.
    pub committed_path: Option<String>,
}

impl FileResult {
    /// Encodes the `FILE_RESULT` body.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::InvalidValue`] when the transfer ID or generation is zero, a
    /// committed result has an unsafe final name, a failure carries a final name, or a committed
    /// path is present on a result other than committed or fails [`validate_committed_path`].
    pub fn encode(&self) -> Result<Vec<u8>, MessageError> {
        require_nonzero("FILE_RESULT", 0, self.transfer_id)?;
        self.transfer_generation
            .require_nonzero()
            .map_err(|_| invalid_value("FILE_RESULT", 1, "must be nonzero"))?;
        if matches!(
            self.result,
            FileResultCode::Committed | FileResultCode::AlreadyCommitted
        ) {
            validate_suggested_name(&self.final_name)?;
        } else if !self.final_name.is_empty() {
            return Err(invalid_value(
                "FILE_RESULT",
                4,
                "must omit the final name on failure",
            ));
        }
        let mut entries = vec![
            (0, Value::Unsigned(self.transfer_id)),
            (1, Value::Unsigned(self.transfer_generation.get())),
            (2, Value::Unsigned(self.result as u64)),
            (3, Value::Unsigned(self.committed_length)),
            (4, Value::Text(self.final_name.clone())),
        ];
        // Absent by default, so a producer without `file-drop-path-v1` re-encodes byte for byte
        // as it did before the profile existed.
        if let Some(path) = &self.committed_path {
            if !matches!(
                self.result,
                FileResultCode::Committed | FileResultCode::AlreadyCommitted
            ) {
                return Err(invalid_value(
                    "FILE_RESULT",
                    5,
                    "is only carried by a committed result",
                ));
            }
            validate_committed_path(path, &self.final_name)?;
            entries.push((5, Value::Text(path.clone())));
        }
        encode_raw(entries)
    }

    /// Decodes a `FILE_RESULT` body.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `body` is not canonical CBOR, is not a strict `FILE_RESULT`
    /// map, a field is missing or has the wrong type, the result code is unknown, or it fails the
    /// rules of [`FileResult::encode`].
    pub fn decode(body: &[u8]) -> Result<Self, MessageError> {
        let value = cbor::decode(body)?;
        let map = StrictMap::new("FILE_RESULT", &value, &[0, 1, 2, 3, 4, 5])?;
        let result = Self {
            transfer_id: map.required_u64(0)?,
            transfer_generation: FileTransferGeneration::new(map.required_u64(1)?),
            result: map.required_u64(2)?.try_into()?,
            committed_length: map.required_u64(3)?,
            final_name: map.required_text(4)?.to_owned(),
            committed_path: map.optional_text(5)?.map(ToOwned::to_owned),
        };
        result.encode()?;
        Ok(result)
    }
}

/// A `FILE_TRANSFER_ABORT`, which either side may send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileTransferAbort {
    /// The aborted transfer.
    pub transfer_id: u64,
    /// The aborted generation.
    pub transfer_generation: FileTransferGeneration,
    /// Bounded abort reason.
    pub reason: u64,
    /// The offset reached before the abort.
    pub final_offset: u64,
}

impl FileTransferAbort {
    /// Encodes the `FILE_TRANSFER_ABORT` body.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::InvalidValue`] when the transfer ID or generation is zero or the
    /// reason is unregistered.
    pub fn encode(self) -> Result<Vec<u8>, MessageError> {
        require_nonzero("FILE_TRANSFER_ABORT", 0, self.transfer_id)?;
        self.transfer_generation
            .require_nonzero()
            .map_err(|_| invalid_value("FILE_TRANSFER_ABORT", 1, "must be nonzero"))?;
        if self.reason > 7 {
            return Err(invalid_value(
                "FILE_TRANSFER_ABORT",
                2,
                "has an unknown abort reason",
            ));
        }
        encode_raw(vec![
            (0, Value::Unsigned(self.transfer_id)),
            (1, Value::Unsigned(self.transfer_generation.get())),
            (2, Value::Unsigned(self.reason)),
            (3, Value::Unsigned(self.final_offset)),
        ])
    }

    /// Decodes a `FILE_TRANSFER_ABORT` body.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `body` is not canonical CBOR, is not a strict
    /// `FILE_TRANSFER_ABORT` map, a field is missing or has the wrong type, or it fails the rules
    /// of [`FileTransferAbort::encode`].
    pub fn decode(body: &[u8]) -> Result<Self, MessageError> {
        let value = cbor::decode(body)?;
        let map = StrictMap::new("FILE_TRANSFER_ABORT", &value, &[0, 1, 2, 3])?;
        let abort = Self {
            transfer_id: map.required_u64(0)?,
            transfer_generation: FileTransferGeneration::new(map.required_u64(1)?),
            reason: map.required_u64(2)?,
            final_offset: map.required_u64(3)?,
        };
        abort.encode()?;
        Ok(abort)
    }
}

/// One `FILE_DATA` body split into its offset and bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedFileData<'a> {
    /// Exact file offset of the first byte.
    pub offset: u64,
    /// The file bytes; never empty.
    pub data: &'a [u8],
}

/// Builds the 16-byte `FILE_DATA` prefix for `data_length` bytes at `offset`.
///
/// # Errors
///
/// Returns an invalid-argument [`CodecError`] when `data_length` is zero or does not fit in `u32`,
/// or the record body would exceed [`crate::HARD_MAX_RECORD_BODY`].
pub fn file_data_prefix(
    offset: u64,
    data_length: usize,
) -> Result<[u8; FILE_DATA_PREFIX_SIZE], CodecError> {
    let data_length = u32::try_from(data_length)
        .ok()
        .filter(|length| *length != 0)
        .ok_or_else(|| CodecError::invalid_argument("file data length is zero or exceeds u32"))?;
    data_length
        .checked_add(const { crate::const_u32(FILE_DATA_PREFIX_SIZE) })
        .filter(|length| *length <= HARD_MAX_RECORD_BODY)
        .ok_or_else(|| {
            CodecError::invalid_argument("file data body exceeds the hard record limit")
        })?;
    let mut prefix = [0_u8; FILE_DATA_PREFIX_SIZE];
    prefix[..8].copy_from_slice(&offset.to_be_bytes());
    prefix[8..12].copy_from_slice(&data_length.to_be_bytes());
    Ok(prefix)
}

/// Borrows the offset and data out of a received `FILE_DATA` body.
///
/// # Errors
///
/// Returns a malformed-input [`CodecError`] when `body` is shorter than the prefix, the reserved
/// bytes are nonzero, or the declared length is zero or differs from the data actually present.
pub fn parse_file_data(body: &[u8]) -> Result<ParsedFileData<'_>, CodecError> {
    if body.len() < FILE_DATA_PREFIX_SIZE {
        return Err(CodecError::malformed(
            "file data is shorter than its prefix",
        ));
    }
    let offset = u64::from_be_bytes(crate::array_at(body, 0));
    let data_length = u32::from_be_bytes(crate::array_at(body, 8)) as usize;
    if body[12..16] != [0; 4]
        || data_length == 0
        || data_length != body.len() - FILE_DATA_PREFIX_SIZE
    {
        return Err(CodecError::malformed(
            "file data has invalid length or reserved fields",
        ));
    }
    Ok(ParsedFileData {
        offset,
        data: &body[FILE_DATA_PREFIX_SIZE..],
    })
}

/// Cumulative credit a receiver grants one transfer generation: bytes and `FILE_DATA` records.
///
/// Both limits are zero to stop the sender, or both nonzero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FileCredit {
    /// Total `FILE_DATA` payload bytes the generation may send.
    pub maximum_body_bytes: u64,
    /// Total `FILE_DATA` records the generation may send.
    pub maximum_records: u64,
}

/// Credit and offset accounting for one transfer generation on the receiving side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileTransferFlow {
    generation: FileTransferGeneration,
    next_offset: u64,
    sent_body_bytes: u64,
    sent_records: u64,
    maximum_body_bytes: u64,
    maximum_records: u64,
}

impl FileTransferFlow {
    /// Starts credit accounting for one transfer generation at `resume_offset`.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::InvalidValue`] when `generation` is zero or exactly one of the two
    /// credit limits is zero.
    pub fn new(
        generation: FileTransferGeneration,
        resume_offset: u64,
        credit: FileCredit,
    ) -> Result<Self, MessageError> {
        let FileCredit {
            maximum_body_bytes,
            maximum_records,
        } = credit;
        generation
            .require_nonzero()
            .map_err(|_| invalid_value("file-transfer flow", 0, "has a zero generation"))?;
        if (maximum_body_bytes == 0) != (maximum_records == 0) {
            return Err(invalid_value(
                "file-transfer flow",
                1,
                "has inconsistent zero credit",
            ));
        }
        Ok(Self {
            generation,
            next_offset: resume_offset,
            sent_body_bytes: 0,
            sent_records: 0,
            maximum_body_bytes,
            maximum_records,
        })
    }

    /// Returns the file offset the next `FILE_DATA` must start at.
    pub const fn next_offset(&self) -> u64 {
        self.next_offset
    }

    /// Admits a `FILE_DATA` record of `payload_length` bytes at `offset` against the credit.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::InvalidValue`] when `offset` is not the next expected offset, the
    /// payload is empty, a counter overflows, or the record exceeds the cumulative credit.
    pub fn admit(&mut self, offset: u64, payload_length: u32) -> Result<(), MessageError> {
        if offset != self.next_offset || payload_length == 0 {
            return Err(invalid_value(
                "FILE_DATA",
                0,
                "has a nonsequential offset or empty payload",
            ));
        }
        let body_length = u64::from(payload_length)
            .checked_add(FILE_DATA_PREFIX_SIZE as u64)
            .ok_or_else(|| invalid_value("FILE_DATA", 1, "body length overflows"))?;
        let body_bytes = self
            .sent_body_bytes
            .checked_add(body_length)
            .ok_or_else(|| invalid_value("FILE_DATA", 1, "byte counter overflows"))?;
        let records = self
            .sent_records
            .checked_add(1)
            .ok_or_else(|| invalid_value("FILE_DATA", 1, "record counter overflows"))?;
        if body_bytes > self.maximum_body_bytes || records > self.maximum_records {
            return Err(invalid_value("FILE_DATA", 1, "exceeds cumulative credit"));
        }
        self.next_offset = self
            .next_offset
            .checked_add(u64::from(payload_length))
            .ok_or_else(|| invalid_value("FILE_DATA", 0, "file offset overflows"))?;
        self.sent_body_bytes = body_bytes;
        self.sent_records = records;
        Ok(())
    }

    /// Raises the credit to `credit` where it is higher; credit never shrinks within a generation.
    pub fn raise_maxima(&mut self, credit: FileCredit) {
        self.maximum_body_bytes = self.maximum_body_bytes.max(credit.maximum_body_bytes);
        self.maximum_records = self.maximum_records.max(credit.maximum_records);
    }

    /// Moves the flow to the next generation with fresh credit, as `ADVANCE_FILE_TRANSFER` does.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::InvalidValue`] when `generation` does not directly follow the
    /// current one, the committed offset is impossible, or the generation is exhausted.
    pub fn advance(
        &mut self,
        generation: FileTransferGeneration,
        committed_offset: u64,
        credit: FileCredit,
    ) -> Result<(), MessageError> {
        if generation
            != self
                .generation
                .advance()
                .map_err(|_| invalid_value("ADVANCE_FILE_TRANSFER", 0, "generation exhausted"))?
            || committed_offset > self.next_offset
        {
            return Err(invalid_value(
                "ADVANCE_FILE_TRANSFER",
                0,
                "has a nonconsecutive generation or impossible offset",
            ));
        }
        *self = Self::new(generation, committed_offset, credit)?;
        Ok(())
    }
}

/// What [`FileDropGate::apply`] did with a binding request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileDropBindingOutcome {
    /// The request disabled the binding.
    Disabled,
    /// The binding is enabled with this grant.
    Enabled(FileDropGrant),
    /// The presenter denied the binding; the grant reports why.
    Denied(FileDropGrant),
    /// The request repeats the latest binding; this is its prior result.
    ExactRetry(FileDropGrant),
}

/// The presenter's file-drop binding state for one binding identity.
#[derive(Debug, Default, Clone)]
pub struct FileDropGate {
    latest: Option<(FileDropBindingOperation, FileDropBinding)>,
    generation: FileDropGrantGeneration,
    current: Option<FileDropGrant>,
    last_result: Option<FileDropGrant>,
}

impl FileDropGate {
    /// Returns the grant in effect, if the binding is enabled.
    pub fn current(&self) -> Option<FileDropGrant> {
        self.current
    }

    /// Applies a `SET_FILE_DROP_BINDING`, recognizing an exact retry of the latest binding.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::InvalidValue`] when the binding fails [`FileDropBinding::validate`],
    /// moves the producer epoch backward, or reuses the current epoch with different contents.
    pub fn apply(
        &mut self,
        binding: FileDropBinding,
        allow: bool,
    ) -> Result<FileDropBindingOutcome, MessageError> {
        self.apply_operation(FileDropBindingOperation::Set, binding, allow)
    }

    /// Applies a negotiated binding update and recognizes its exact retry.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid payload, stale epoch or changed same-epoch operation.
    pub fn apply_operation(
        &mut self,
        operation: FileDropBindingOperation,
        binding: FileDropBinding,
        allow: bool,
    ) -> Result<FileDropBindingOutcome, MessageError> {
        operation.validate(&binding, binding.surface_id)?;
        if let Some((previous_operation, previous)) = &self.latest {
            if binding.producer_epoch < previous.producer_epoch {
                return Err(invalid_value(
                    "SET_FILE_DROP_BINDING",
                    0,
                    "moves the epoch backward",
                ));
            }
            if binding.producer_epoch == previous.producer_epoch {
                return if binding == *previous && operation == *previous_operation {
                    Ok(FileDropBindingOutcome::ExactRetry(
                        self.last_result.ok_or_else(|| {
                            invalid_value(
                                "SET_FILE_DROP_BINDING",
                                0,
                                "repeats a binding with no recorded result",
                            )
                        })?,
                    ))
                } else {
                    Err(invalid_value(
                        "SET_FILE_DROP_BINDING",
                        0,
                        "reuses an epoch with different bytes",
                    ))
                };
            }
        }
        if binding.disabled() {
            let result = FileDropGrant {
                producer_epoch: binding.producer_epoch,
                grant_generation: FileDropGrantGeneration::ZERO,
                context_id: binding.context_id,
                surface_id: binding.surface_id,
                surface_generation: binding.surface_generation,
                state: FileDropBindingState::Disabled,
                destination: None,
                maximum_file_bytes: 0,
                maximum_pending_offers: 0,
                maximum_active_transfers: 0,
                maximum_record_body: 0,
                acceptance_timeout_us: 0,
                idle_timeout_us: 0,
                reason: 0,
            };
            self.latest = Some((operation, binding));
            self.current = None;
            self.last_result = Some(result);
            return Ok(FileDropBindingOutcome::Disabled);
        }
        let generation = self
            .generation
            .advance()
            .map_err(|_| invalid_value("FILE_DROP_BOUND", 1, "grant generation exhausted"))?;
        let state = if allow {
            FileDropBindingState::Enabled
        } else {
            FileDropBindingState::Denied
        };
        let grant = FileDropGrant {
            producer_epoch: binding.producer_epoch,
            grant_generation: generation,
            context_id: binding.context_id,
            surface_id: binding.surface_id,
            surface_generation: binding.surface_generation,
            state,
            destination: binding.destination,
            maximum_file_bytes: binding.maximum_file_bytes,
            maximum_pending_offers: binding.maximum_pending_offers,
            maximum_active_transfers: binding.maximum_active_transfers,
            maximum_record_body: binding.maximum_record_body,
            acceptance_timeout_us: binding.acceptance_timeout_us,
            idle_timeout_us: binding.idle_timeout_us,
            reason: 0,
        };
        self.latest = Some((operation, binding));
        self.generation = generation;
        self.current = allow.then_some(grant);
        self.last_result = Some(grant);
        Ok(if allow {
            FileDropBindingOutcome::Enabled(grant)
        } else {
            FileDropBindingOutcome::Denied(grant)
        })
    }
}

fn validate_binding_limits(
    pending: u64,
    active: u64,
    record_body: u32,
    acceptance_timeout_us: u64,
    idle_timeout_us: u64,
    schema: &'static str,
) -> Result<(), MessageError> {
    if pending == 0
        || pending > MAX_PENDING_FILE_DROPS
        || active == 0
        || active > MAX_ACTIVE_FILE_TRANSFERS
        || active > pending
    {
        return Err(invalid_value(
            schema,
            6,
            "has invalid pending or active limits",
        ));
    }
    if record_body <= const { crate::const_u32(FILE_DATA_PREFIX_SIZE) }
        || record_body > HARD_MAX_RECORD_BODY
    {
        return Err(invalid_value(schema, 8, "has an invalid record-body limit"));
    }
    validate_deadline(schema, 9, acceptance_timeout_us)?;
    validate_deadline(schema, 10, idle_timeout_us)
}

fn validate_credit(
    record_body: u32,
    maximum_body_bytes: u64,
    maximum_records: u64,
    schema: &'static str,
) -> Result<(), MessageError> {
    if record_body <= const { crate::const_u32(FILE_DATA_PREFIX_SIZE) }
        || record_body > HARD_MAX_RECORD_BODY
    {
        return Err(invalid_value(schema, 8, "has an invalid record-body limit"));
    }
    if maximum_body_bytes == 0 && maximum_records == 0 {
        return Ok(());
    }
    if maximum_records == 0 || maximum_body_bytes < u64::from(record_body) {
        return Err(invalid_value(
            schema,
            9,
            "does not grant one maximum legal record",
        ));
    }
    Ok(())
}

fn validate_deadline(schema: &'static str, key: u64, timeout_us: u64) -> Result<(), MessageError> {
    if (MIN_FILE_DROP_DEADLINE_US..=MAX_FILE_DROP_DEADLINE_US).contains(&timeout_us) {
        Ok(())
    } else {
        Err(invalid_value(
            schema,
            key,
            "is outside the finite timeout range",
        ))
    }
}

/// Validate a producer-supplied absolute destination path from `FILE_RESULT` key 5.
///
/// This is the one place `file-drop-v1` discloses a path, and a presenter may type it into a
/// terminal, so the value is rejected outright rather than repaired. `char::is_control` covers
/// `\n`, `\r`, `\x1b`, `\x03`, `\x07`, and NUL, all of which a Linux directory name may
/// legally contain. Pinning the final component to the already-validated `final_name` leaves the
/// directory prefix as the only producer-controlled part, and that is bounded to absolute,
/// control-free, non-`..` components.
///
/// # Errors
///
/// Returns [`MessageError::InvalidValue`] when `path` is empty, too long, relative, contains a
/// control character or a `..` component, or does not end in `final_name`.
pub fn validate_committed_path(path: &str, final_name: &str) -> Result<(), MessageError> {
    if path.is_empty()
        || path.len() > MAX_COMMITTED_PATH_BYTES
        || !path.starts_with('/')
        || path.chars().any(char::is_control)
        || path.split('/').any(|component| component == "..")
        || path.rsplit('/').next() != Some(final_name)
    {
        return Err(invalid_value(
            "FILE_RESULT",
            5,
            "is not a safe absolute committed path",
        ));
    }
    Ok(())
}

/// Checks a producer-suggested file name before it is shown or used to create a file.
///
/// # Errors
///
/// Returns [`MessageError::InvalidValue`] when `name` is empty or too long, is `.` or `..`, ends in
/// a dot or space, contains a path separator, reserved punctuation, or a control character, or is a
/// reserved Windows device name.
pub fn validate_suggested_name(name: &str) -> Result<(), MessageError> {
    if name.is_empty()
        || name.len() > MAX_FILE_DROP_NAME_BYTES
        || name == "."
        || name == ".."
        || name.ends_with('.')
        || name.ends_with(' ')
        || name.chars().any(|character| {
            matches!(
                character,
                '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*'
            )
        })
        || name.chars().any(char::is_control)
        || is_windows_reserved_name(name)
    {
        return Err(invalid_value(
            "file-drop name",
            6,
            "is empty, unsafe, reserved, or too long",
        ));
    }
    Ok(())
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default();
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn encode_raw(payload: PayloadMap) -> Result<Vec<u8>, MessageError> {
    Ok(cbor::encode(&zeroize::Zeroizing::new(Value::Map(payload)))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credit(maximum_body_bytes: u64, maximum_records: u64) -> FileCredit {
        FileCredit {
            maximum_body_bytes,
            maximum_records,
        }
    }

    fn binding(epoch: u64) -> FileDropBinding {
        FileDropBinding {
            producer_epoch: FileDropEpoch::new(epoch),
            context_id: 2,
            surface_id: 0,
            surface_generation: SurfaceGeneration::ZERO,
            destination: Some(FileDropDestination::ShellCwd),
            maximum_file_bytes: 1_000_000,
            maximum_pending_offers: DEFAULT_PENDING_FILE_DROPS,
            maximum_active_transfers: DEFAULT_ACTIVE_FILE_TRANSFERS,
            maximum_record_body: 65_536,
            acceptance_timeout_us: DEFAULT_FILE_DROP_ACCEPTANCE_US,
            idle_timeout_us: DEFAULT_FILE_TRANSFER_IDLE_US,
        }
    }

    #[test]
    fn exhausted_binding_preserves_result_and_other_owner() {
        let mut gate = FileDropGate::default();
        gate.apply(binding(1), true).unwrap();
        // Seed the reachable terminal counter without iterating through u64::MAX grants.
        gate.generation = FileDropGrantGeneration::new(u64::MAX);
        let before = gate.clone();
        let mut other = FileDropGate::default();
        let mut other_binding = binding(1);
        other_binding.context_id = 9;
        other.apply(other_binding, true).unwrap();
        let other_before = other.current();
        for allow in [true, false] {
            for _ in 0..2 {
                gate.apply(binding(2), allow).unwrap_err();
                assert_eq!(gate.latest, before.latest);
                assert_eq!(gate.generation, before.generation);
                assert_eq!(gate.current, before.current);
                assert_eq!(gate.last_result, before.last_result);
                assert_eq!(other.current(), other_before);
            }
        }
        assert_eq!(
            gate.apply(binding(1), true).unwrap(),
            FileDropBindingOutcome::ExactRetry(before.last_result.unwrap())
        );
    }

    #[test]
    fn binding_and_offer_round_trip_strictly() {
        let binding = binding(1);
        let decoded = FileDropBinding::decode(0, &Value::Map(binding.payload().unwrap())).unwrap();
        assert_eq!(decoded, binding);

        let offer = FileDropOffer {
            binding: FileDropTuple {
                producer_epoch: FileDropEpoch::ONE,
                grant_generation: FileDropGrantGeneration::ONE,
                context_id: 2,
                surface_id: 0,
                surface_generation: SurfaceGeneration::ZERO,
                drop_id: 7,
            },
            suggested_name: "report.pdf".into(),
            declared_length: 99,
        };
        assert_eq!(
            FileDropOffer::decode(7, &Value::Map(offer.payload().unwrap())).unwrap(),
            offer
        );
    }

    #[test]
    fn disable_is_scoped_to_the_binding_identity() {
        let mut disabled = binding(2);
        disabled.surface_id = 9;
        disabled.surface_generation = SurfaceGeneration::new(4);
        disabled.destination = None;
        disabled.maximum_file_bytes = 0;
        disabled.maximum_pending_offers = 0;
        disabled.maximum_active_transfers = 0;
        disabled.maximum_record_body = 0;
        disabled.acceptance_timeout_us = 0;
        disabled.idle_timeout_us = 0;
        let decoded = FileDropBinding::decode(
            disabled.surface_id,
            &Value::Map(disabled.payload().unwrap()),
        )
        .unwrap();
        assert_eq!(decoded.context_id, 2);
        assert_eq!(decoded.surface_id, 9);
        assert_eq!(decoded.surface_generation, SurfaceGeneration::new(4));

        let mut gate = FileDropGate::default();
        let mut enabled = disabled.clone();
        enabled.producer_epoch = FileDropEpoch::ONE;
        enabled.destination = Some(FileDropDestination::DesktopFolder);
        enabled.maximum_file_bytes = 1;
        enabled.maximum_pending_offers = 1;
        enabled.maximum_active_transfers = 1;
        enabled.maximum_record_body = 1024;
        enabled.acceptance_timeout_us = MIN_FILE_DROP_DEADLINE_US;
        enabled.idle_timeout_us = MIN_FILE_DROP_DEADLINE_US;
        let withdraw = FileDropBindingOperation::Withdraw;
        gate.apply_operation(withdraw, enabled.clone(), true)
            .unwrap_err();
        gate.apply(enabled, true).unwrap();
        assert_eq!(
            gate.apply_operation(withdraw, disabled.clone(), true)
                .unwrap(),
            FileDropBindingOutcome::Disabled
        );
        assert!(gate.current().is_none());
        gate.apply(disabled.clone(), true).unwrap_err();
        assert!(matches!(
            gate.apply_operation(withdraw, disabled.clone(), true)
                .unwrap(),
            FileDropBindingOutcome::ExactRetry(_)
        ));
        disabled.producer_epoch = FileDropEpoch::new(3);
        assert_eq!(
            gate.apply(disabled.clone(), true).unwrap(),
            FileDropBindingOutcome::Disabled
        );
        let outcome = gate.apply(disabled, true).unwrap();
        let FileDropBindingOutcome::ExactRetry(reply) = outcome else {
            panic!("disable retry did not replay its named reply")
        };
        assert_eq!(reply.grant_generation, FileDropGrantGeneration::ZERO);
        assert_eq!((reply.context_id, reply.surface_id), (2, 9));
    }

    #[test]
    fn transfer_open_and_finish_round_trip() {
        let open = FileTransferOpen {
            session_id: 1,
            context_id: 2,
            surface_id: 0,
            producer_epoch: FileDropEpoch::ONE,
            grant_generation: FileDropGrantGeneration::ONE,
            surface_generation: SurfaceGeneration::ZERO,
            drop_id: 3,
            transfer_id: 4,
            transfer_generation: FileTransferGeneration::ONE,
            resume_offset: 0,
            maximum_record_body: 1024,
            maximum_body_bytes: 1024,
            maximum_records: 1,
            client_nonce: [5; 16],
            authentication_tag: [6; 16],
        };
        assert_eq!(
            FileTransferOpen::decode(&open.encode().unwrap()).unwrap(),
            open
        );

        let finish = FileFinish {
            transfer_id: 4,
            transfer_generation: FileTransferGeneration::ONE,
            final_length: 9,
            sha256: [7; 32],
        };
        assert_eq!(
            FileFinish::decode(&finish.encode().unwrap()).unwrap(),
            finish
        );
    }

    #[test]
    fn every_file_drop_record_round_trips_and_rejects_unknown_keys() {
        let tuple = FileDropTuple {
            producer_epoch: FileDropEpoch::ONE,
            grant_generation: FileDropGrantGeneration::ONE,
            context_id: 2,
            surface_id: 0,
            surface_generation: SurfaceGeneration::ZERO,
            drop_id: 3,
        };
        let acceptance = AcceptFileDrop {
            binding: tuple,
            transfer_id: 4,
            transfer_generation: FileTransferGeneration::ONE,
            maximum_record_body: 1024,
            initial_maximum_body_bytes: 0,
            initial_maximum_records: 0,
        };
        assert_eq!(
            AcceptFileDrop::decode(3, &Value::Map(acceptance.payload().unwrap())).unwrap(),
            acceptance
        );
        let accepted = FileDropAccepted {
            drop_id: 3,
            transfer_id: 4,
            transfer_generation: FileTransferGeneration::ONE,
            open_timeout_us: MIN_FILE_DROP_DEADLINE_US,
        };
        assert_eq!(
            FileDropAccepted::decode(3, &Value::Map(accepted.payload())).unwrap(),
            accepted
        );
        let cancellation = CancelFileDrop {
            binding: tuple,
            reason: 1,
        };
        assert_eq!(
            CancelFileDrop::decode(
                "FILE_DROP_CANCELLED",
                3,
                &Value::Map(cancellation.payload().unwrap()),
            )
            .unwrap(),
            cancellation
        );
        let advance = AdvanceFileTransfer {
            context_id: 2,
            surface_id: 0,
            drop_id: 3,
            transfer_id: 4,
            expected_generation: FileTransferGeneration::ONE,
            new_generation: FileTransferGeneration::new(2),
            committed_offset: 9,
            maximum_body_bytes: 0,
            maximum_records: 0,
        };
        assert_eq!(
            AdvanceFileTransfer::decode(4, &Value::Map(advance.payload().unwrap())).unwrap(),
            advance
        );
        let advanced = FileTransferAdvanced {
            transfer_id: 4,
            generation: FileTransferGeneration::new(2),
            committed_offset: 9,
            open_timeout_us: MIN_FILE_DROP_DEADLINE_US,
        };
        assert_eq!(
            FileTransferAdvanced::decode(4, &Value::Map(advanced.payload().unwrap())).unwrap(),
            advanced
        );
        let query = QueryFileDrop { drop_id: 3 };
        assert_eq!(
            QueryFileDrop::decode(3, &Value::Map(query.payload().unwrap())).unwrap(),
            query
        );
        let status = FileDropStatus {
            drop_id: 3,
            state: FileDropState::Cancelled,
            transfer_id: 4,
            generation: FileTransferGeneration::ONE,
            committed_offset: 9,
            result: Some(FileResultCode::Cancelled),
            final_name: String::new(),
        };
        assert_eq!(
            FileDropStatus::decode(3, &Value::Map(status.payload().unwrap())).unwrap(),
            status
        );

        let transfer_accepted = FileTransferAccepted {
            transfer_id: 4,
            transfer_generation: FileTransferGeneration::ONE,
            resume_offset: 9,
        };
        assert_eq!(
            FileTransferAccepted::decode(&transfer_accepted.encode().unwrap()).unwrap(),
            transfer_accepted
        );
        let maximum = MaximumFileData {
            transfer_id: 4,
            transfer_generation: FileTransferGeneration::ONE,
            maximum_body_bytes: 4096,
            maximum_records: 4,
        };
        assert_eq!(
            MaximumFileData::decode(&maximum.encode().unwrap()).unwrap(),
            maximum
        );
        let finish = FileFinish {
            transfer_id: 4,
            transfer_generation: FileTransferGeneration::ONE,
            final_length: 9,
            sha256: [7; 32],
        };
        assert_eq!(
            FileFinish::decode(&finish.encode().unwrap()).unwrap(),
            finish
        );
        let result = FileResult {
            transfer_id: 4,
            transfer_generation: FileTransferGeneration::ONE,
            result: FileResultCode::Committed,
            committed_length: 9,
            final_name: "file.txt".into(),
            committed_path: None,
        };
        assert_eq!(
            FileResult::decode(&result.encode().unwrap()).unwrap(),
            result
        );
        let abort = FileTransferAbort {
            transfer_id: 4,
            transfer_generation: FileTransferGeneration::ONE,
            reason: 2,
            final_offset: 9,
        };
        assert_eq!(
            FileTransferAbort::decode(&abort.encode().unwrap()).unwrap(),
            abort
        );

        let mut unknown = binding(1).payload().unwrap();
        unknown.push((99, Value::Unsigned(1)));
        FileDropBinding::decode(0, &Value::Map(unknown)).unwrap_err();
        FileTransferAccepted::decode(&[0xa1, 0x18, 0x00, 0x01]).unwrap_err();
    }

    #[test]
    fn data_prefix_and_flow_reject_gaps_and_over_credit() {
        let prefix = file_data_prefix(10, 3).unwrap();
        let mut body = prefix.to_vec();
        body.extend_from_slice(b"abc");
        let parsed = parse_file_data(&body).unwrap();
        assert_eq!(parsed.offset, 10);
        assert_eq!(parsed.data, b"abc");

        let mut flow =
            FileTransferFlow::new(FileTransferGeneration::ONE, 10, credit(19, 1)).unwrap();
        flow.admit(10, 3).unwrap();
        assert_eq!(flow.next_offset(), 13);
        assert!(flow.admit(12, 1).is_err());
        assert!(flow.admit(13, 1).is_err());

        let mut stopped =
            FileTransferFlow::new(FileTransferGeneration::ONE, 0, credit(0, 0)).unwrap();
        assert!(stopped.admit(0, 1).is_err());
        stopped.raise_maxima(credit(17, 1));
        stopped.admit(0, 1).unwrap();
    }

    #[test]
    fn gate_rejects_epoch_reuse_and_keeps_owner_state_separate() {
        let mut first = FileDropGate::default();
        let mut second = FileDropGate::default();
        assert!(matches!(
            first.apply(binding(1), true).unwrap(),
            FileDropBindingOutcome::Enabled(_)
        ));
        assert!(matches!(
            second.apply(binding(1), true).unwrap(),
            FileDropBindingOutcome::Enabled(_)
        ));
        let mut changed = binding(1);
        changed.maximum_file_bytes += 1;
        first.apply(changed, true).unwrap_err();
        assert!(second.current().is_some());
    }

    #[test]
    fn unsafe_names_are_rejected() {
        for name in [
            "",
            ".",
            "..",
            "../secret",
            "a/b",
            "a\\b",
            "NUL",
            "COM¹.txt",
            "stream:name",
            "trailing.",
        ] {
            assert!(validate_suggested_name(name).is_err(), "accepted {name:?}");
        }
        validate_suggested_name("-option").unwrap();
        validate_suggested_name("résumé.txt").unwrap();
    }

    #[test]
    fn bounded_codec_fuzz_smoke_never_panics() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        for length in 0..=255_usize {
            for _ in 0..16 {
                let mut bytes = vec![0_u8; length];
                for byte in &mut bytes {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    *byte = state.to_le_bytes()[0];
                }
                let _ = FileTransferOpen::decode(&bytes);
                let _ = FileTransferAccepted::decode(&bytes);
                let _ = MaximumFileData::decode(&bytes);
                let _ = FileFinish::decode(&bytes);
                let _ = FileResult::decode(&bytes);
                let _ = FileTransferAbort::decode(&bytes);
                let _ = parse_file_data(&bytes);

                if let Ok(value) = cbor::decode(&bytes) {
                    let _ = FileDropBinding::decode(0, &value);
                    let _ = FileDropOffer::decode(1, &value);
                    let _ = AcceptFileDrop::decode(1, &value);
                    let _ = FileDropAccepted::decode(1, &value);
                    let _ = CancelFileDrop::decode("CANCEL_FILE_DROP", 1, &value);
                    let _ = AdvanceFileTransfer::decode(1, &value);
                    let _ = FileTransferAdvanced::decode(1, &value);
                    let _ = QueryFileDrop::decode(1, &value);
                    let _ = FileDropStatus::decode(1, &value);
                }
            }
        }
    }

    fn committed(path: Option<&str>, name: &str, code: FileResultCode) -> FileResult {
        FileResult {
            transfer_id: 4,
            transfer_generation: FileTransferGeneration::ONE,
            result: code,
            committed_length: 9,
            final_name: name.into(),
            committed_path: path.map(ToOwned::to_owned),
        }
    }

    #[test]
    fn a_committed_path_round_trips() {
        for (path, name) in [
            ("/home/u/report.txt", "report.txt"),
            ("/report.txt", "report.txt"),
            ("/home/u/my report.txt", "my report.txt"),
            ("/home/u (1)/report (1).txt", "report (1).txt"),
        ] {
            let result = committed(Some(path), name, FileResultCode::Committed);
            assert_eq!(
                FileResult::decode(&result.encode().unwrap()).unwrap(),
                result
            );
        }
        let replay = committed(
            Some("/home/u/report.txt"),
            "report.txt",
            FileResultCode::AlreadyCommitted,
        );
        assert_eq!(
            FileResult::decode(&replay.encode().unwrap()).unwrap(),
            replay
        );
    }

    #[test]
    fn an_absent_committed_path_encodes_exactly_as_it_did_before_the_profile() {
        // The pre-`file-drop-path-v1` bytes, pinned so a producer that never negotiated the
        // profile can never be told apart from an older one.
        let result = committed(None, "file.txt", FileResultCode::Committed);
        assert_eq!(
            result.encode().unwrap(),
            vec![
                0xa5, 0x00, 0x04, 0x01, 0x01, 0x02, 0x00, 0x03, 0x09, 0x04, 0x68, 0x66, 0x69, 0x6c,
                0x65, 0x2e, 0x74, 0x78, 0x74,
            ]
        );
    }

    #[test]
    fn a_committed_path_is_refused_on_every_failure_result() {
        for code in [
            FileResultCode::Rejected,
            FileResultCode::Cancelled,
            FileResultCode::HashMismatch,
            FileResultCode::IoError,
        ] {
            // A failure result also carries no final name, so both guards must hold.
            committed(Some("/home/u/report.txt"), "", code)
                .encode()
                .unwrap_err();
        }
    }

    #[test]
    fn an_unsafe_committed_path_is_refused_rather_than_repaired() {
        let unsafe_paths = [
            "home/u/report.txt",
            "",
            "/home/u/../etc/report.txt",
            "/home/u/other.txt",
            "/home/u/report.txt/",
            "/home/u/",
        ];
        for path in unsafe_paths {
            assert!(
                committed(Some(path), "report.txt", FileResultCode::Committed)
                    .encode()
                    .is_err(),
                "{path:?} was accepted"
            );
        }
        // A Linux directory name may legally hold any of these, so none may reach a terminal.
        for control in ['\n', '\r', '\u{1b}', '\u{3}', '\u{7}', '\0'] {
            let path = format!("/home/u{control}x/report.txt");
            assert!(
                committed(Some(&path), "report.txt", FileResultCode::Committed)
                    .encode()
                    .is_err(),
                "{control:?} was accepted"
            );
        }
        let long = format!("/{}/report.txt", "d".repeat(MAX_COMMITTED_PATH_BYTES));
        committed(Some(&long), "report.txt", FileResultCode::Committed)
            .encode()
            .unwrap_err();
    }

    #[test]
    fn decoding_enforces_every_committed_path_rule() {
        let good = committed(
            Some("/home/u/report.txt"),
            "report.txt",
            FileResultCode::Committed,
        );
        let body = good.encode().unwrap();
        FileResult::decode(&body).unwrap();

        // Hand-rolled records that `encode` would never produce still have to be rejected.
        let relative = encode_raw(vec![
            (0, Value::Unsigned(4)),
            (1, Value::Unsigned(1)),
            (2, Value::Unsigned(FileResultCode::Committed as u64)),
            (3, Value::Unsigned(9)),
            (4, Value::Text("report.txt".into())),
            (5, Value::Text("home/u/report.txt".into())),
        ])
        .unwrap();
        FileResult::decode(&relative).unwrap_err();

        let wrong_type = encode_raw(vec![
            (0, Value::Unsigned(4)),
            (1, Value::Unsigned(1)),
            (2, Value::Unsigned(FileResultCode::Committed as u64)),
            (3, Value::Unsigned(9)),
            (4, Value::Text("report.txt".into())),
            (5, Value::Bytes(b"/home/u/report.txt".to_vec())),
        ])
        .unwrap();
        FileResult::decode(&wrong_type).unwrap_err();

        let unknown_key = encode_raw(vec![
            (0, Value::Unsigned(4)),
            (1, Value::Unsigned(1)),
            (2, Value::Unsigned(FileResultCode::Committed as u64)),
            (3, Value::Unsigned(9)),
            (4, Value::Text("report.txt".into())),
            (6, Value::Text("/home/u/report.txt".into())),
        ])
        .unwrap();
        FileResult::decode(&unknown_key).unwrap_err();
    }
}
