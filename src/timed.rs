//! Timed playback records: `PLAY`, keyframe requests, and presentation holds (media §13 and §15).
//!
//! [`PlayOptions`] decodes the playback fields of `PLAY`, and [`NeedKeyframe`] is the presenter's
//! recovery request. Under `timed-media-sync-v1`, a [`PlaybackHold`] tells the producer that
//! playback is frozen and why; its [`HeldPosition`] is a clock observation, never inferred from
//! media that arrived.
use crate::{
    cbor::Value,
    messages::{MessageError, PayloadMap, StrictMap, invalid_value},
    track::TrackAddress,
};

/// `NEED_KEYFRAME` reason 6: presentation resumed with decoder replacement.
pub const PRESENTATION_RESUMED: u64 = 6;
/// Hold reason bit 0: no eligible node is visible.
pub const HOLD_NOT_VISIBLE: u64 = 1;
/// Hold reason bit 1: the track's channel is detached.
pub const HOLD_DETACHED: u64 = 2;
/// Hold reason bit 2: a downstream hop is replacing its decoders.
pub const HOLD_DOWNSTREAM: u64 = 4;
/// Hold reason bit 3: presenter policy holds playback.
pub const HOLD_POLICY: u64 = 8;

/// A `NEED_KEYFRAME` request from the presenter (media §13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeedKeyframe {
    /// The track and channel generation (keys 0 through 3).
    pub address: TrackAddress,
    /// Lowest epoch the presenter accepts (key 4).
    pub minimum_epoch: u32,
    /// Why a keyframe is needed, such as [`PRESENTATION_RESUMED`] (key 5).
    pub reason: u64,
    /// Signed resume PTS, for reason 6 only (key 7).
    pub presentation_pts_us: Option<i64>,
    /// Nonzero hold serial; required for reason 6 and forbidden otherwise (key 8).
    pub hold_serial: Option<u64>,
}

impl NeedKeyframe {
    /// Decodes a `NEED_KEYFRAME` payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `value` is not a strict `NEED_KEYFRAME` map, a field is
    /// missing, has the wrong type, or does not fit its integer type, an ID is zero, or the reason
    /// disagrees with its correlation fields.
    pub fn decode(value: &Value) -> Result<Self, MessageError> {
        let map = StrictMap::new("NEED_KEYFRAME", value, &[0, 1, 2, 3, 4, 5, 6, 7, 8])?;
        map.optional_u64(6)?;
        let request = Self {
            address: TrackAddress {
                context_id: map.required_u64(0)?,
                surface_id: map.required_u64(1)?,
                track_id: map.required_u64(2)?,
                channel_generation: crate::revision::ChannelGeneration::new(map.required_u64(3)?),
            },
            minimum_epoch: map.required_u32(4)?,
            reason: map.required_u64(5)?,
            presentation_pts_us: map
                .optional(7)
                .map(|v| {
                    v.as_i64()
                        .ok_or_else(|| invalid_value("NEED_KEYFRAME", 7, "is not a signed PTS"))
                })
                .transpose()?,
            hold_serial: map.optional_u64(8)?,
        };
        if request.address.context_id == 0
            || request.address.surface_id == 0
            || request.address.track_id == 0
            || request.address.channel_generation.get() == 0
        {
            return Err(invalid_value(
                "NEED_KEYFRAME",
                0,
                "IDs and the channel generation must be nonzero",
            ));
        }
        if !(1..=PRESENTATION_RESUMED).contains(&request.reason)
            || request.hold_serial == Some(0)
            || (request.reason == PRESENTATION_RESUMED && request.hold_serial.is_none())
            || (request.reason != PRESENTATION_RESUMED
                && (request.hold_serial.is_some() || request.presentation_pts_us.is_some()))
        {
            return Err(invalid_value(
                "NEED_KEYFRAME",
                5,
                "is unknown or disagrees with its correlation fields",
            ));
        }
        Ok(request)
    }
}

/// When timed playback starts after `PLAY` (key 9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
#[repr(u64)]
pub enum StartPolicy {
    /// Once the minimum buffer is ready (`1`).
    #[default]
    AfterMinimumBuffer = 1,
    /// Once every active track of the group is ready, `timed-media-sync-v1` (`2`).
    Synchronized = 2,
    /// Installs the target and remains paused, `timed-media-paused-v1` (`3`).
    Paused = 3,
}

/// The playback fields of a `PLAY` request (media §15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayOptions {
    /// Exact start PTS (key 3).
    pub start_pts_us: i64,
    /// Minimum buffer in microseconds (key 4).
    pub minimum_buffer_us: u64,
    /// Maximum latency in microseconds (key 5).
    pub maximum_latency_us: u64,
    /// Start policy (key 9).
    pub start_policy: StartPolicy,
    /// Correlates a resume with the current surface hold; absent for ordinary starts/seeks.
    pub hold_serial: Option<u64>,
}

impl PlayOptions {
    /// Decodes a `PLAY` payload, returning the track it addresses and the playback options.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `value` is not a strict `PLAY` map, a field is missing or has
    /// the wrong type, the rate, late policy, or loop count is not the single supported value, the
    /// start policy is unknown, or the options fail [`PlayOptions::payload`].
    pub fn decode(value: &Value) -> Result<(TrackAddress, Self), MessageError> {
        let map = StrictMap::new("PLAY", value, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11])?;
        let address = TrackAddress {
            context_id: map.required_u64(0)?,
            surface_id: map.required_u64(1)?,
            track_id: map.required_u64(2)?,
            channel_generation: crate::revision::ChannelGeneration::new(map.required_u64(10)?),
        };
        if map.required_u64(6)? != 1 << 32 || map.required_u64(7)? != 1 || map.required_u64(8)? != 0
        {
            return Err(invalid_value(
                "PLAY",
                6,
                "rate, late policy, or loop count is not the supported value",
            ));
        }
        let options = Self {
            start_pts_us: map
                .required(3)?
                .as_i64()
                .ok_or_else(|| invalid_value("PLAY", 3, "is not a signed PTS"))?,
            minimum_buffer_us: map.required_u64(4)?,
            maximum_latency_us: map.required_u64(5)?,
            start_policy: match map.required_u64(9)? {
                1 => StartPolicy::AfterMinimumBuffer,
                2 => StartPolicy::Synchronized,
                3 => StartPolicy::Paused,
                _ => return Err(invalid_value("PLAY", 9, "is not a known start policy")),
            },
            hold_serial: map.optional_u64(11)?,
        };
        options.payload(address)?;
        Ok((address, options))
    }

    /// Encodes the `PLAY` payload for the track at `address`.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when an ID or the channel generation in `address` is zero, the
    /// minimum buffer exceeds the maximum latency, or a hold serial is zero or comes without the
    /// synchronized start policy.
    pub fn payload(self, address: TrackAddress) -> Result<PayloadMap, MessageError> {
        if address.context_id == 0
            || address.surface_id == 0
            || address.track_id == 0
            || address.channel_generation.get() == 0
        {
            return Err(invalid_value(
                "PLAY",
                0,
                "IDs and the channel generation must be nonzero",
            ));
        }
        if self.minimum_buffer_us > self.maximum_latency_us {
            return Err(invalid_value("PLAY", 4, "exceeds the maximum latency"));
        }
        if self.start_policy == StartPolicy::Paused {
            if self.minimum_buffer_us != 0 {
                return Err(invalid_value(
                    "PLAY",
                    4,
                    "must be zero when positioning paused",
                ));
            }
            if self.start_pts_us == i64::MIN {
                return Err(invalid_value(
                    "PLAY",
                    3,
                    "paused positioning requires a known PTS",
                ));
            }
        }
        if self.hold_serial == Some(0)
            || (self.hold_serial.is_some() && self.start_policy != StartPolicy::Synchronized)
        {
            return Err(invalid_value(
                "PLAY",
                11,
                "must be nonzero and needs the synchronized start policy",
            ));
        }
        let mut fields = vec![
            (0, Value::Unsigned(address.context_id)),
            (1, Value::Unsigned(address.surface_id)),
            (2, Value::Unsigned(address.track_id)),
        ];
        fields.extend([
            (3, signed(self.start_pts_us)),
            (4, Value::Unsigned(self.minimum_buffer_us)),
            (5, Value::Unsigned(self.maximum_latency_us)),
            (6, Value::Unsigned(1 << 32)),
            (7, Value::Unsigned(1)),
            (8, Value::Unsigned(0)),
            (9, Value::Unsigned(self.start_policy as u64)),
            (10, Value::Unsigned(address.channel_generation.get())),
        ]);
        if let Some(serial) = self.hold_serial {
            fields.push((11, Value::Unsigned(serial)));
        }
        Ok(fields)
    }
}

/// The clock identity qualifies the PTS across independent audio and video epochs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldPosition {
    /// Nonzero clock track ID (key 0).
    pub track_id: u64,
    /// Nonzero channel generation (key 1).
    pub channel_generation: u64,
    /// Media epoch (key 2).
    pub epoch: u32,
    /// Signed frozen PTS in microseconds (key 3).
    pub pts_us: i64,
    /// Whether the position is the last validated observation rather than a fresh one (key 4).
    pub estimated: bool,
}

/// A `PLAYBACK_HOLD` event (media §15.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackHold {
    /// Owning context (key 0).
    pub context_id: u64,
    /// The surface; also the record object ID (key 1).
    pub surface_id: u64,
    /// Nonzero transition serial that increases for the surface (key 2).
    pub serial: u64,
    /// Whether playback is held (key 3).
    pub held: bool,
    /// Hold reason bits, such as [`HOLD_NOT_VISIBLE`] (key 4).
    pub reasons: u64,
    /// The producer's play intent, independent of the hold (key 5).
    pub playing_intent: bool,
    /// Whether resuming needs decoder recovery (key 6).
    pub recovery_required: bool,
    /// Frozen position, absent while unknown (key 7).
    pub position: Option<HeldPosition>,
}

impl PlaybackHold {
    /// Encodes the `PLAYBACK_HOLD` payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when the context, surface, or serial is zero, the reason mask has
    /// unknown bits, the held state and reasons disagree, or the held position names a zero track
    /// or channel generation.
    pub fn payload(&self) -> Result<PayloadMap, MessageError> {
        if self.context_id == 0 || self.surface_id == 0 || self.serial == 0 {
            return Err(invalid_value(
                "PLAYBACK_HOLD",
                0,
                "context, surface, and serial must be nonzero",
            ));
        }
        if self.reasons & !15 != 0 || self.held == (self.reasons == 0) {
            return Err(invalid_value(
                "PLAYBACK_HOLD",
                4,
                "has unknown bits or disagrees with the held state",
            ));
        }
        if self
            .position
            .is_some_and(|p| p.track_id == 0 || p.channel_generation == 0)
        {
            return Err(invalid_value(
                "PLAYBACK_HOLD",
                7,
                "names a zero track or channel generation",
            ));
        }
        let mut fields = vec![
            (0, Value::Unsigned(self.context_id)),
            (1, Value::Unsigned(self.surface_id)),
            (2, Value::Unsigned(self.serial)),
            (3, Value::Bool(self.held)),
            (4, Value::Unsigned(self.reasons)),
            (5, Value::Bool(self.playing_intent)),
            (6, Value::Bool(self.recovery_required)),
        ];
        if let Some(p) = self.position {
            fields.push((
                7,
                Value::Map(vec![
                    (0, Value::Unsigned(p.track_id)),
                    (1, Value::Unsigned(p.channel_generation)),
                    (2, Value::Unsigned(u64::from(p.epoch))),
                    (3, signed(p.pts_us)),
                    (4, Value::Bool(p.estimated)),
                ]),
            ));
        }
        Ok(fields)
    }

    /// Decodes a `PLAYBACK_HOLD` payload.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when `value` or its held position is not a strict map, a field is
    /// missing or has the wrong type, or the hold fails the rules of [`PlaybackHold::payload`].
    pub fn decode(value: &Value) -> Result<Self, MessageError> {
        let map = StrictMap::new("PLAYBACK_HOLD", value, &[0, 1, 2, 3, 4, 5, 6, 7])?;
        let position =
            map.optional(7)
                .map(|value| -> Result<_, MessageError> {
                    let p = StrictMap::new("held position", value, &[0, 1, 2, 3, 4])?;
                    Ok(HeldPosition {
                        track_id: p.required_u64(0)?,
                        channel_generation: p.required_u64(1)?,
                        epoch: p.required_u32(2)?,
                        pts_us: p.required(3)?.as_i64().ok_or_else(|| {
                            invalid_value("held position", 3, "is not a signed PTS")
                        })?,
                        estimated: p.required_bool(4)?,
                    })
                })
                .transpose()?;
        let hold = Self {
            context_id: map.required_u64(0)?,
            surface_id: map.required_u64(1)?,
            serial: map.required_u64(2)?,
            held: map.required_bool(3)?,
            reasons: map.required_u64(4)?,
            playing_intent: map.required_bool(5)?,
            recovery_required: map.required_bool(6)?,
            position,
        };
        hold.payload()?;
        Ok(hold)
    }
}

fn signed(value: i64) -> Value {
    match u64::try_from(value) {
        Ok(value) => Value::Unsigned(value),
        Err(_) => Value::Negative(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_correlation_is_distinct_from_decoder_failure() {
        let address = TrackAddress {
            context_id: 1,
            surface_id: 2,
            track_id: 3,
            channel_generation: crate::revision::ChannelGeneration::new(4),
        };
        let mut fields = crate::track::need_keyframe_payload(address, 5, PRESENTATION_RESUMED);
        NeedKeyframe::decode(&Value::Map(fields.clone())).unwrap_err();
        fields.extend([(7, signed(123)), (8, Value::Unsigned(9))]);
        let request = NeedKeyframe::decode(&Value::Map(fields.clone())).unwrap();
        assert_eq!(request.presentation_pts_us, Some(123));
        assert_eq!(request.hold_serial, Some(9));
        fields.iter_mut().find(|(key, _)| *key == 5).unwrap().1 = Value::Unsigned(2);
        NeedKeyframe::decode(&Value::Map(fields)).unwrap_err();
        let mut play = PlayOptions {
            start_pts_us: 123,
            minimum_buffer_us: 1,
            maximum_latency_us: 2,
            start_policy: StartPolicy::Synchronized,
            hold_serial: Some(9),
        };
        let encoded = Value::Map(play.payload(address).unwrap());
        assert_eq!(PlayOptions::decode(&encoded).unwrap(), (address, play));
        let mut invalid_fields = play.payload(address).unwrap();
        invalid_fields
            .iter_mut()
            .find(|(key, _)| *key == 6)
            .unwrap()
            .1 = Value::Unsigned(2 << 32);
        PlayOptions::decode(&Value::Map(invalid_fields)).unwrap_err();
        play.start_policy = StartPolicy::AfterMinimumBuffer;
        play.payload(address).unwrap_err();

        play.start_policy = StartPolicy::Paused;
        play.payload(address).unwrap_err();
        play.hold_serial = None;
        play.payload(address).unwrap_err();
        play.minimum_buffer_us = 0;
        let encoded = Value::Map(play.payload(address).unwrap());
        assert_eq!(PlayOptions::decode(&encoded).unwrap(), (address, play));
        play.start_pts_us = i64::MIN;
        play.payload(address).unwrap_err();
    }

    #[test]
    fn held_position_is_optional_and_qualified() {
        let mut hold = PlaybackHold {
            context_id: 1,
            surface_id: 2,
            serial: 1,
            held: true,
            reasons: HOLD_NOT_VISIBLE,
            playing_intent: true,
            recovery_required: true,
            position: None,
        };
        for position in [
            None,
            Some(HeldPosition {
                track_id: 3,
                channel_generation: 4,
                epoch: 5,
                pts_us: -6,
                estimated: true,
            }),
        ] {
            hold.position = position;
            let payload = hold.payload().unwrap();
            assert_eq!(PlaybackHold::decode(&Value::Map(payload)).unwrap(), hold);
        }
        hold.serial = 0;
        hold.payload().unwrap_err();
    }

    #[test]
    fn hold_rejects_unknown_fields_and_invalid_clock_identity() {
        let hold = PlaybackHold {
            context_id: 1,
            surface_id: 2,
            serial: 1,
            held: true,
            reasons: HOLD_NOT_VISIBLE,
            playing_intent: false,
            recovery_required: true,
            position: None,
        };
        let mut fields = hold.payload().unwrap();
        fields.push((8, Value::Bool(true)));
        PlaybackHold::decode(&Value::Map(fields)).unwrap_err();
        let mut bad = hold;
        bad.position = Some(HeldPosition {
            track_id: 0,
            channel_generation: 1,
            epoch: 0,
            pts_us: 0,
            estimated: false,
        });
        bad.payload().unwrap_err();
    }
}
