//! Independent terminal-input wire vectors and owner-scoped lifecycle tests.

// Rust guideline compliant 2026-10-07

use std::num::NonZeroU64;

use vivid_protocol::{
    identity::{PresenterInstanceId, SessionIdentity},
    messages,
    registry::{CORE_CONTROL, TERMINAL_INPUT, TERMINAL_SURFACE},
    revision::{ChannelGeneration, GrantGeneration, InputEpoch, TargetGeneration},
    terminal_input::{
        Accepted, Binding, Delivery, Drain, EndReason, Event, GateError, Grant, HostRoute, Key,
        KeyLocation, KeyPhase, Lane, MAX_BODY, MAX_HELD, MAX_IN_FLIGHT, MAX_PASTE,
        MAX_PASTE_CHUNKS, MAX_TEXT, Operation, ReceiptWindow, Receiver, Record, Sender, TextSource,
        WATCHDOG_US,
    },
    time::Monotonic,
    wire::{ConnectionKind, RECORD_OPTIONAL, RecordHeader},
};

fn grant() -> Grant {
    Grant {
        binding: Binding {
            context_id: 1,
            target_generation: TargetGeneration::new(2),
            epoch: InputEpoch::new(3),
        },
        generation: GrantGeneration::new(4),
    }
}

fn lane(presenter: u8, generation: u64) -> Lane {
    transport(presenter, generation, NonZeroU64::MIN)
}

fn transport(presenter: u8, generation: u64, local_transport: NonZeroU64) -> Lane {
    Lane::new(
        SessionIdentity::new(PresenterInstanceId([presenter; 16]), 1)
            .unwrap()
            .context(1)
            .unwrap(),
        ChannelGeneration::new(generation),
        grant().binding.target_generation,
        local_transport,
    )
    .unwrap()
}

fn profiles() -> Vec<String> {
    [CORE_CONTROL, TERMINAL_INPUT, TERMINAL_SURFACE]
        .map(str::to_owned)
        .to_vec()
}

fn record(operation: Operation) -> Record {
    let mut grant = grant();
    if operation == Operation::Bind {
        grant.generation = GrantGeneration::ZERO;
    }
    Record { grant, operation }
}

fn send(sequence: u64, event: Event) -> Record {
    record(Operation::Input { sequence, event })
}

fn key(usage: u16, phase: KeyPhase) -> Event {
    Event::Key(Key {
        usage,
        logical: "F12".into(),
        location: KeyLocation::Standard,
        modifiers: 5,
        phase,
    })
}

fn text(value: &str) -> Event {
    Event::Text {
        source: TextSource::InputMethod,
        text: value.into(),
    }
}

fn header(kind: u16, length: usize) -> RecordHeader {
    RecordHeader {
        body_length: u32::try_from(length).unwrap(),
        record_type: kind,
        flags: 0,
        object_id: 1,
        sequence: 2,
    }
}

fn active(owner: Lane) -> Receiver {
    let mut receiver = Receiver::new(owner);
    assert_eq!(
        receiver.bind(grant().binding).unwrap(),
        record(Operation::Bind)
    );
    let active = HostRoute::HostOwnedUnix
        .activate(grant(), Drain::Empty)
        .unwrap();
    assert_eq!(
        receiver.receive(owner, active, Monotonic::ZERO),
        Ok(Accepted::Progress)
    );
    receiver
}

#[test]
fn independent_vectors_pin_record_ids_and_canonical_bytes() {
    // Header fields are BE length, type, flags, object (root context), connection sequence.
    let cases: &[(u16, Record, &[u8], Sender)] = &[
        (0x703a, record(Operation::Bind), b"\xa2\x00\x00\x03\xa4\x00\x01\x01\x02\x02\x03\x03\x00", Sender::Producer),
        (0x703b, record(Operation::Active), b"\xa2\x00\x00\x03\xa4\x00\x01\x01\x02\x02\x03\x03\x04", Sender::Presenter),
        (0x703c, record(Operation::Renew), b"\xa2\x00\x00\x03\xa4\x00\x01\x01\x02\x02\x03\x03\x04", Sender::Presenter),
        (0x703d, record(Operation::End(EndReason::Ownership)), b"\xa2\x00\x00\x03\xa5\x00\x01\x01\x02\x02\x03\x03\x04\x04\x01", Sender::Presenter),
        (0x703e, send(1, key(0x45, KeyPhase::Press)), b"\xa2\x00\x00\x03\xaa\x00\x01\x01\x02\x02\x03\x03\x04\x04\x01\x05\x18\x45\x06\x63F12\x07\x00\x08\x05\x09\x00", Sender::Presenter),
        (0x703f, send(1, text("é")), b"\xa2\x00\x00\x03\xa7\x00\x01\x01\x02\x02\x03\x03\x04\x04\x01\x05\x01\x06\x62\xc3\xa9", Sender::Presenter),
        (0x7040, send(1, Event::PasteBegin(2)), b"\xa2\x00\x00\x03\xa6\x00\x01\x01\x02\x02\x03\x03\x04\x04\x01\x05\x02", Sender::Presenter),
        (0x7041, send(2, Event::PasteChunk("é".into())), b"\xa2\x00\x00\x03\xa6\x00\x01\x01\x02\x02\x03\x03\x04\x04\x02\x05\x62\xc3\xa9", Sender::Presenter),
        (0x7042, send(3, Event::PasteEnd), b"\xa2\x00\x00\x03\xa5\x00\x01\x01\x02\x02\x03\x03\x04\x04\x03", Sender::Presenter),
        (0x7043, record(Operation::Ack(3)), b"\xa2\x00\x00\x03\xa5\x00\x01\x01\x02\x02\x03\x03\x04\x04\x03", Sender::Producer),
    ];
    for (kind, expected, bytes, sender) in cases {
        assert_eq!(expected.record_type(), *kind);
        assert_eq!(expected.encode().unwrap(), *bytes);
        assert_eq!(
            Record::decode(
                &header(*kind, bytes.len()),
                bytes,
                ConnectionKind::Lane,
                &profiles(),
                *sender
            )
            .unwrap(),
            *expected
        );
    }
}

#[test]
fn rejects_wrong_lane_profile_sender_flags_and_payload_before_admission() {
    let key = send(1, key(0, KeyPhase::Press));
    let body = key.encode().unwrap();
    let mut header = header(messages::TERMINAL_INPUT_KEY, body.len());
    let decode = |h: &RecordHeader, b: &[u8], kind, profiles: &[String], sender| {
        Record::decode(h, b, kind, profiles, sender)
    };
    decode(
        &header,
        &body,
        ConnectionKind::Control,
        &profiles(),
        Sender::Presenter,
    )
    .unwrap_err();
    decode(&header, &body, ConnectionKind::Lane, &[], Sender::Presenter).unwrap_err();
    decode(
        &header,
        &body,
        ConnectionKind::Lane,
        &profiles(),
        Sender::Producer,
    )
    .unwrap_err();
    header.flags = RECORD_OPTIONAL;
    decode(
        &header,
        &body,
        ConnectionKind::Lane,
        &profiles(),
        Sender::Presenter,
    )
    .unwrap_err();
    header.flags = 0;
    header.object_id = 2;
    decode(
        &header,
        &body,
        ConnectionKind::Lane,
        &profiles(),
        Sender::Presenter,
    )
    .unwrap_err();
    header.object_id = 1;
    let invalid = [b"\xa3\x00\x00\x01\x00".as_slice(), &body[3..]].concat();
    header.body_length = u32::try_from(invalid.len()).unwrap();
    decode(
        &header,
        &invalid,
        ConnectionKind::Lane,
        &profiles(),
        Sender::Presenter,
    )
    .unwrap_err();
    let mut invalid = body;
    invalid[4] = 0xab;
    invalid.extend_from_slice(&[10, 0]);
    header.body_length = u32::try_from(invalid.len()).unwrap();
    decode(
        &header,
        &invalid,
        ConnectionKind::Lane,
        &profiles(),
        Sender::Presenter,
    )
    .unwrap_err();
    header.body_length = MAX_BODY + 1;
    Record::check_header(
        &header,
        ConnectionKind::Lane,
        &profiles(),
        Sender::Presenter,
    )
    .unwrap_err();
}

#[test]
fn scope_and_wire_bounds_are_nonzero_and_checked() {
    let max = "é".repeat(MAX_TEXT / 2);
    let mut valid = send(u64::MAX, text(&max));
    valid.grant.binding.epoch = InputEpoch::new(u64::MAX);
    valid.grant.binding.target_generation = TargetGeneration::new(u64::MAX);
    valid.grant.generation = GrantGeneration::new(u64::MAX);
    assert!(valid.encode().unwrap().len() <= MAX_BODY as usize);
    send(1, text(&(max + "x"))).encode().unwrap_err();
    send(1, Event::PasteBegin(MAX_PASTE as u64 + 1))
        .encode()
        .unwrap_err();
    send(0, text("x")).encode().unwrap_err();
    record(Operation::Ack(0)).encode().unwrap_err();
    send(1, key(3, KeyPhase::Press)).encode().unwrap_err();
    let mut invalid = record(Operation::Active);
    invalid.grant.generation = GrantGeneration::ZERO;
    invalid.encode().unwrap_err();
    invalid.grant.binding.epoch = InputEpoch::ZERO;
    invalid.encode().unwrap_err();
}

#[test]
fn only_a_qualified_host_observed_drain_allows_activation() {
    for route in [
        HostRoute::OpenSshSession,
        HostRoute::WindowsConPty,
        HostRoute::Unproven,
    ] {
        assert_eq!(
            route.activate(grant(), Drain::Empty),
            Err(GateError::Cutover)
        );
    }
    assert_eq!(
        HostRoute::HostOwnedUnix.activate(grant(), Drain::Pending),
        Err(GateError::Cutover)
    );
}

#[test]
fn revoked_owner_cannot_leak_state_to_a_peer_reusing_every_number() {
    let one = lane(1, 1);
    let two = lane(2, 1);
    let mut left = active(one);
    let mut right = active(two);
    let offered = send(1, key(0x45, KeyPhase::Press));
    assert_eq!(
        left.receive(two, offered.clone(), Monotonic::ZERO),
        Err(GateError::Scope)
    );
    assert!(matches!(
        left.receive(one, offered.clone(), Monotonic::ZERO),
        Ok(Accepted::Deliver { .. })
    ));
    assert!(matches!(
        right.receive(two, offered, Monotonic::ZERO),
        Ok(Accepted::Deliver { .. })
    ));

    assert_eq!(left.retire().usages(), &[0x45]);
    assert!(left.retire().usages().is_empty());
    assert_eq!(left.bind(grant().binding), Err(GateError::Scope));
    let repeat = send(2, key(0x45, KeyPhase::Repeat));
    assert!(matches!(
        right.receive(two, repeat, Monotonic::ZERO),
        Ok(Accepted::Deliver { .. })
    ));
    assert_eq!(
        right.receive(
            lane(2, 2),
            record(Operation::End(EndReason::Ownership)),
            Monotonic::ZERO
        ),
        Err(GateError::Scope)
    );
    assert_eq!(right.retire().usages(), &[0x45]);
}

#[test]
fn gap_and_expiry_end_admission_and_release_held_state_once() {
    let owner = lane(1, 1);
    let mut receiver = active(owner);
    let _ = receiver
        .receive(owner, send(1, key(0x45, KeyPhase::Press)), Monotonic::ZERO)
        .unwrap();
    assert_eq!(
        receiver.receive(owner, send(3, text("gap")), Monotonic::ZERO),
        Err(GateError::Order)
    );
    assert_eq!(
        receiver.receive(owner, send(2, text("late")), Monotonic::ZERO),
        Err(GateError::Order)
    );
    assert_eq!(receiver.retire().usages(), &[0x45]);

    let mut receiver = active(owner);
    let almost = Monotonic::from_micros(WATCHDOG_US - 1);
    assert_eq!(
        receiver.receive(owner, record(Operation::Renew), almost),
        Ok(Accepted::Progress)
    );
    assert!(
        receiver
            .expire(Monotonic::from_micros(WATCHDOG_US))
            .is_none()
    );
    let exact_deadline = Monotonic::from_micros(WATCHDOG_US * 2 - 1);
    assert_eq!(
        receiver.receive(owner, record(Operation::Renew), exact_deadline),
        Err(GateError::Watchdog)
    );
    assert!(receiver.expire(exact_deadline).is_some());
    assert!(receiver.expire(exact_deadline).is_none());
}

#[test]
fn orderly_end_waits_for_original_transport_and_reports_uncertain_input() {
    let owner = lane(1, 1);
    let replacement = transport(1, 1, NonZeroU64::new(2).unwrap());
    let mut receiver = active(owner);
    let mut window = ReceiptWindow::new(owner, grant(), Monotonic::ZERO, 240).unwrap();
    let press = send(1, key(0x45, KeyPhase::Press));
    window.attempt(&press, Monotonic::ZERO).unwrap();
    assert!(matches!(
        receiver.receive(owner, press, Monotonic::ZERO),
        Ok(Accepted::Deliver { .. })
    ));

    let end = window.begin_end(EndReason::Ownership).unwrap();
    assert_eq!(
        window.attempt(&send(2, text("late")), Monotonic::ZERO),
        Err(GateError::Order)
    );
    assert_eq!(
        receiver.receive(replacement, end.clone(), Monotonic::ZERO),
        Err(GateError::Scope)
    );
    let Accepted::Ended {
        held,
        confirmation: Some(confirmation),
    } = receiver
        .receive(owner, end.clone(), Monotonic::ZERO)
        .unwrap()
    else {
        panic!("active grant did not confirm END");
    };
    assert_eq!(held.usages(), &[0x45]);
    assert_eq!(confirmation, end);
    assert_eq!(
        window.confirm_end(replacement, &confirmation),
        Err(GateError::Scope)
    );
    assert_eq!(window.confirm_end(owner, &confirmation), Ok(1));
    assert_eq!(
        window.confirm_end(owner, &confirmation),
        Err(GateError::Order)
    );
    assert!(receiver.retire().usages().is_empty());
}

#[test]
fn target_change_keeps_the_lane_counters_and_retires_old_input() {
    let owner = lane(1, 1);
    let mut receiver = active(owner);
    let press = send(1, key(0x45, KeyPhase::Press));
    assert!(matches!(
        receiver.receive(owner, press.clone(), Monotonic::ZERO),
        Ok(Accepted::Deliver { .. })
    ));
    let new_target = grant().binding.target_generation.advance().unwrap();
    let context = SessionIdentity::new(PresenterInstanceId([1; 16]), 1)
        .unwrap()
        .context(1)
        .unwrap();
    let next = Lane::new(context, ChannelGeneration::ONE, new_target, NonZeroU64::MIN).unwrap();
    assert_eq!(receiver.retarget(next).unwrap().usages(), &[0x45]);
    assert_eq!(
        receiver.receive(owner, press, Monotonic::ZERO),
        Err(GateError::Scope)
    );
    let mut new_grant = grant();
    new_grant.binding.target_generation = new_target;
    assert_eq!(receiver.bind(new_grant.binding), Err(GateError::Scope));
    new_grant.binding.epoch = new_grant.binding.epoch.advance().unwrap();
    receiver.bind(new_grant.binding).unwrap();
    let old_generation = HostRoute::HostOwnedUnix
        .activate(new_grant, Drain::Empty)
        .unwrap();
    assert_eq!(
        receiver.receive(next, old_generation, Monotonic::ZERO),
        Err(GateError::Order)
    );
    new_grant.generation = new_grant.generation.advance().unwrap();
    let activation = HostRoute::HostOwnedUnix
        .activate(new_grant, Drain::Empty)
        .unwrap();
    assert_eq!(
        receiver.receive(next, activation, Monotonic::ZERO),
        Ok(Accepted::Progress)
    );
}

#[test]
fn entire_paste_is_discarded_or_delivered_once_and_receipted_at_end() {
    let owner = lane(1, 1);
    let other = lane(2, 1);
    let events = [
        send(1, Event::PasteBegin(5)),
        send(2, Event::PasteChunk("é\r".into())),
        send(3, Event::PasteChunk("\nx".into())),
        send(4, Event::PasteEnd),
    ];
    for interruption in 0..events.len() {
        let mut receiver = active(owner);
        for event in &events[..interruption] {
            assert_eq!(
                receiver.receive(owner, event.clone(), Monotonic::ZERO),
                Ok(Accepted::Progress)
            );
        }
        receiver.retire();
        assert_eq!(
            receiver.receive(owner, events[interruption].clone(), Monotonic::ZERO),
            Err(GateError::Scope)
        );
    }
    let mut receiver = active(owner);
    let mut window = ReceiptWindow::new(owner, grant(), Monotonic::ZERO, 240).unwrap();
    for event in &events[..3] {
        window.attempt(event, Monotonic::ZERO).unwrap();
        assert_eq!(
            receiver.receive(owner, event.clone(), Monotonic::ZERO),
            Ok(Accepted::Progress)
        );
    }
    assert_eq!(
        window.acknowledge(owner, &record(Operation::Ack(3))),
        Err(GateError::Order)
    );
    window.attempt(&events[3], Monotonic::ZERO).unwrap();
    assert_eq!(window.unacknowledged(), 4);
    let Accepted::Deliver { item, receipt } = receiver
        .receive(owner, events[3].clone(), Monotonic::ZERO)
        .unwrap()
    else {
        panic!("end did not admit a complete paste");
    };
    assert_eq!(item, Delivery::Paste("é\nx".into()));
    assert_eq!(receipt, record(Operation::Ack(4)));
    assert_eq!(window.acknowledge(other, &receipt), Err(GateError::Scope));
    window.acknowledge(owner, &receipt).unwrap();
    assert_eq!(window.unacknowledged(), 0);
    assert_eq!(window.acknowledge(owner, &receipt), Err(GateError::Order));
}

#[test]
fn window_rate_held_keys_and_paste_chunk_counts_are_bounded() {
    let owner = lane(1, 1);
    let mut window = ReceiptWindow::new(owner, grant(), Monotonic::ZERO, 100).unwrap();
    for sequence in 1..=MAX_IN_FLIGHT {
        window
            .attempt(&send(sequence, text("x")), Monotonic::ZERO)
            .unwrap();
    }
    let next = send(MAX_IN_FLIGHT + 1, text("x"));
    assert_eq!(
        window.attempt(&next, Monotonic::ZERO),
        Err(GateError::Limit)
    );
    assert_eq!(
        window.acknowledge(owner, &record(Operation::Ack(MAX_IN_FLIGHT + 1))),
        Err(GateError::Order)
    );
    window
        .acknowledge(owner, &record(Operation::Ack(MAX_IN_FLIGHT)))
        .unwrap();
    assert_eq!(
        window.attempt(&next, Monotonic::from_micros(9_999)),
        Err(GateError::Limit)
    );
    window
        .attempt(&next, Monotonic::from_micros(10_000))
        .unwrap();
    assert_eq!(window.unacknowledged(), 1);

    let mut receiver = active(owner);
    for index in 0..=MAX_HELD {
        let usage = 4 + u16::try_from(index).unwrap();
        let result = receiver.receive(
            owner,
            send(index as u64 + 1, key(usage, KeyPhase::Press)),
            Monotonic::ZERO,
        );
        if index == MAX_HELD {
            assert_eq!(result, Err(GateError::Limit));
        } else {
            assert!(matches!(result, Ok(Accepted::Deliver { .. })));
        }
    }
    assert_eq!(receiver.retire().usages().len(), MAX_HELD);

    let mut receiver = active(owner);
    let _ = receiver
        .receive(
            owner,
            send(1, Event::PasteBegin(MAX_PASTE as u64)),
            Monotonic::ZERO,
        )
        .unwrap();
    for index in 0..MAX_PASTE_CHUNKS {
        assert_eq!(
            receiver.receive(
                owner,
                send(index as u64 + 2, Event::PasteChunk("x".into())),
                Monotonic::ZERO
            ),
            Ok(Accepted::Progress)
        );
    }
    assert_eq!(
        receiver.receive(
            owner,
            send(MAX_PASTE_CHUNKS as u64 + 2, Event::PasteChunk("x".into())),
            Monotonic::ZERO
        ),
        Err(GateError::Limit)
    );
}

#[cfg(any(feature = "native", feature = "native-transport"))]
#[test]
fn parses_every_header_and_body_split_and_rejects_oversize_before_reading_body() {
    use std::io::{Cursor, Read, sink};
    use vivid_protocol::wire::Connection;

    let record = send(1, key(0x45, KeyPhase::Press));
    let body = record.encode().unwrap();
    let mut h = header(record.record_type(), body.len());
    h.sequence = 1;
    let frame = [h.encode().as_slice(), &body].concat();
    for split in 0..=frame.len() {
        let a = Cursor::new(frame[..split].to_vec());
        let b = Cursor::new(frame[split..].to_vec());
        let mut connection =
            Connection::from_streams(a.chain(b), sink(), ConnectionKind::Lane).unwrap();
        let decoded = connection.read_record().unwrap();
        assert_eq!(
            Record::decode(
                &h,
                &decoded.body,
                ConnectionKind::Lane,
                &profiles(),
                Sender::Presenter
            )
            .unwrap(),
            record
        );
    }
    h.body_length = MAX_BODY + 1;
    let mut connection =
        Connection::from_streams(Cursor::new(h.encode()), sink(), ConnectionKind::Lane).unwrap();
    assert_eq!(
        connection.read_record().unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
}
