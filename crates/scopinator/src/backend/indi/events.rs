//! What INDI devices do, as events on the bus.
//!
//! An INDI server sends every property as it changes, so nothing is
//! polled: each update is compared with what the property was before, and
//! the changes that mean something are reported.

use std::collections::HashMap;
use std::sync::Arc;

use scopinator_indi::protocol::message::{IndiMessage, MemberValue, PropertyUpdate, VectorKind};
use scopinator_indi::protocol::property::PropertyState;
use scopinator_indi::standard::{ccd, filter_wheel, focuser, telescope};
use scopinator_indi::{IndiClient, Property};
use scopinator_types::{Coordinates, DecDegrees, DeviceId, Epoch, RaDegrees};
use tokio::sync::broadcast::error::RecvError;

use crate::event::{EventPayload, EventType, UnifiedEvent, UnifiedEventBus};

/// The devices whose properties are reported, each with the INDI device it
/// is and the id of its neutral device.
#[derive(Debug, Clone)]
pub(crate) struct Watched {
    pub backend_id: DeviceId,
    pub mount: Option<(String, DeviceId)>,
    pub cameras: Vec<(String, DeviceId)>,
    pub focuser: Option<(String, DeviceId)>,
    pub filter_wheel: Option<(String, DeviceId)>,
}

/// What a device is used as. One INDI device can be several: a camera with
/// a filter wheel built in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Mount,
    Camera,
    Focuser,
    FilterWheel,
}

impl Watched {
    /// What the INDI device `device` is used as, with the neutral id of
    /// each.
    fn roles(&self, device: &str) -> Vec<(Kind, &DeviceId)> {
        fn one<'a>(
            kind: Kind,
            watched: &'a Option<(String, DeviceId)>,
            device: &str,
        ) -> Option<(Kind, &'a DeviceId)> {
            watched
                .as_ref()
                .filter(|(name, _)| name == device)
                .map(|(_, id)| (kind, id))
        }
        let mut roles: Vec<(Kind, &DeviceId)> = Vec::new();
        roles.extend(one(Kind::Mount, &self.mount, device));
        roles.extend(
            self.cameras
                .iter()
                .filter(|(name, _)| name == device)
                .map(|(_, id)| (Kind::Camera, id)),
        );
        roles.extend(one(Kind::Focuser, &self.focuser, device));
        roles.extend(one(Kind::FilterWheel, &self.filter_wheel, device));
        roles
    }

    fn devices(&self) -> Vec<&str> {
        let mut devices: Vec<&str> = self
            .mount
            .iter()
            .chain(&self.cameras)
            .chain(&self.focuser)
            .chain(&self.filter_wheel)
            .map(|(name, _)| name.as_str())
            .collect();
        devices.sort_unstable();
        devices.dedup();
        devices
    }
}

/// What else is known of a device when one of its properties changes.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Context {
    /// The focuser's absolute position, on one that has it.
    pub focuser_position: Option<i32>,
    /// The wheel's filter names, in slot order.
    pub filter_names: Vec<String>,
}

fn busy(property: &Property) -> bool {
    property.state == PropertyState::Busy
}

/// Finished and well: `Ok`, or `Idle` as some drivers leave it.
fn at_rest(property: &Property) -> bool {
    matches!(property.state, PropertyState::Ok | PropertyState::Idle)
}

fn failure(property: &Property, kind: &str) -> EventPayload {
    EventPayload::Error {
        code: 0,
        message: property
            .message
            .clone()
            .unwrap_or_else(|| "no reason given".to_string()),
        kind: Some(kind.to_string()),
    }
}

fn coordinates(property: &Property) -> EventPayload {
    let position = property
        .number(telescope::RA)
        .zip(property.number(telescope::DEC))
        .and_then(|(ra_hours, dec)| {
            Some(Coordinates::with_epoch(
                RaDegrees::from_hours(ra_hours.rem_euclid(24.0)).ok()?,
                DecDegrees::new(dec).ok()?,
                // `EQUATORIAL_EOD_COORD` is in the equinox of date.
                Epoch::JNow,
            ))
        });
    position.map_or(EventPayload::None, EventPayload::Coordinates)
}

/// A step count as the driver gives it.
#[allow(clippy::cast_possible_truncation)]
fn steps(value: f64) -> i32 {
    value.round() as i32
}

/// The events a property's change from `before` to `after` amounts to, for
/// a device used as `kind`. Both are the same property; an update that
/// changes nothing that matters gives none.
pub(crate) fn changes(
    kind: Kind,
    before: &Property,
    after: &Property,
    context: &Context,
) -> Vec<(EventType, EventPayload)> {
    let mut events = Vec::new();
    let started = !busy(before) && busy(after);
    let finished = busy(before) && at_rest(after);
    let failed = busy(before) && after.state == PropertyState::Alert;
    match (kind, after.name.as_str()) {
        (Kind::Mount, telescope::EQUATORIAL_EOD_COORD) => {
            if started {
                events.push((EventType::SlewStarted, EventPayload::None));
            } else if finished {
                events.push((EventType::SlewCompleted, coordinates(after)));
            } else if failed {
                events.push((EventType::SlewFailed, failure(after, "slew")));
            }
        }
        (Kind::Mount, telescope::TELESCOPE_PARK) => {
            // Parked is there, not on the way there.
            let parked = |property: &Property| property.is_on(telescope::PARK) && !busy(property);
            match (parked(before), parked(after)) {
                (false, true) => events.push((EventType::Parked, EventPayload::None)),
                (true, false) => events.push((EventType::Unparked, EventPayload::None)),
                _ => {}
            }
        }
        (Kind::Mount, telescope::TELESCOPE_TRACK_STATE) => {
            let tracking = after.is_on(telescope::TRACK_ON);
            if before.is_on(telescope::TRACK_ON) != tracking {
                events.push((EventType::TrackingChanged, EventPayload::Tracking(tracking)));
            }
        }
        (Kind::Camera, ccd::CCD_EXPOSURE) => {
            if started {
                events.push((EventType::ExposureStarted, EventPayload::None));
            } else if busy(before) && after.state == PropertyState::Ok {
                events.push((EventType::ExposureCompleted, EventPayload::None));
            } else if failed {
                events.push((EventType::Error, failure(after, "exposure")));
            }
        }
        (Kind::Focuser, focuser::ABS_FOCUS_POSITION | focuser::REL_FOCUS_POSITION) => {
            let at = |property: &Property| property.number(focuser::FOCUS_ABSOLUTE_POSITION);
            // A focuser that moves shows it; one that is too quick to show
            // it (the simulator's) just has another position.
            let moved = !busy(before) && at_rest(after) && at(before) != at(after);
            if finished || moved {
                let position = after
                    .number(focuser::FOCUS_ABSOLUTE_POSITION)
                    .map(steps)
                    .or(context.focuser_position);
                events.push((
                    EventType::FocuserMoveCompleted,
                    position.map_or(EventPayload::None, EventPayload::FocuserPosition),
                ));
            }
        }
        (Kind::FilterWheel, filter_wheel::FILTER_SLOT) => {
            let slot = |property: &Property| property.number(filter_wheel::FILTER_SLOT_VALUE);
            // A wheel that turns shows it; one that is too quick to show it
            // just has another slot.
            let moved = !busy(before) && at_rest(after) && slot(before) != slot(after);
            if (finished || moved)
                && let Some(slot) = slot(after).filter(|slot| *slot >= 1.0)
            {
                // INDI counts slots from one, the neutral position from zero.
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let position = slot.round() as u32 - 1;
                events.push((
                    EventType::FilterChanged,
                    EventPayload::FilterPosition {
                        position,
                        name: context.filter_names.get(position as usize).cloned(),
                    },
                ));
            }
        }
        _ => {}
    }
    events
}

/// `property` as it is after `update`: what the update names is replaced,
/// the rest stays.
fn updated(property: &Property, update: &PropertyUpdate) -> Property {
    let mut next = property.clone();
    if let Some(state) = update.state {
        next.state = state;
    }
    if update.message.is_some() {
        next.message.clone_from(&update.message);
    }
    for (name, value) in &update.members {
        if let Some(member) = next.members.iter_mut().find(|member| &member.name == name) {
            member.value = value.clone();
        }
    }
    next
}

/// The properties of the watched devices as they were last seen.
#[derive(Default)]
struct Seen(HashMap<(String, String), Property>);

impl Seen {
    fn get(&self, device: &str, property: &str) -> Option<&Property> {
        self.0.get(&(device.to_string(), property.to_string()))
    }

    fn put(&mut self, property: Property) {
        self.0
            .insert((property.device.clone(), property.name.clone()), property);
    }

    /// Start again from what the client has now.
    fn reset(&mut self, client: &IndiClient, watched: &Watched) {
        self.0.clear();
        for device in watched.devices() {
            for property in client.properties(device) {
                self.put(property);
            }
        }
    }

    fn context(&self, device: &str) -> Context {
        Context {
            focuser_position: self
                .get(device, focuser::ABS_FOCUS_POSITION)
                .and_then(|property| property.number(focuser::FOCUS_ABSOLUTE_POSITION))
                .map(steps),
            filter_names: self
                .get(device, filter_wheel::FILTER_NAME)
                .map(|property| {
                    property
                        .members
                        .iter()
                        .filter_map(|member| match &member.value {
                            MemberValue::Text(name) => Some(name.clone()),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
}

/// Report what the watched devices do on `bus`, until the client is gone or
/// the task is aborted.
pub(crate) async fn run(client: Arc<IndiClient>, watched: Watched, bus: Arc<UnifiedEventBus>) {
    let backend_event = |event_type| {
        bus.emit(UnifiedEvent::new(
            watched.backend_id.clone(),
            event_type,
            EventPayload::None,
        ));
    };
    let device_event = |source: &DeviceId, event_type, payload| {
        let mut event = UnifiedEvent::new(watched.backend_id.clone(), event_type, payload);
        event.source = Some(source.clone());
        bus.emit(event);
    };

    // Listening before looking, so that nothing falls between the two.
    let mut messages = client.subscribe();
    let mut link = client.link_status();
    let mut status = *link.borrow_and_update();
    let mut seen = Seen::default();
    seen.reset(&client, &watched);
    // What is there when the watching starts is the baseline: it says the
    // instrument is there and nothing else.
    if status.connected {
        backend_event(EventType::Connected);
    }

    loop {
        tokio::select! {
            changed = link.changed() => {
                if changed.is_err() {
                    return;
                }
                let now = *link.borrow_and_update();
                // A new connection number means the server was away, even
                // if it was never seen gone.
                let was_away = now.connection != status.connection;
                if status.connected && (!now.connected || was_away) {
                    backend_event(EventType::Disconnected);
                    // The server defines everything anew when it is back.
                    seen.0.clear();
                }
                if now.connected && (!status.connected || was_away) {
                    backend_event(EventType::Connected);
                }
                status = now;
            }
            message = messages.recv() => match message {
                Err(RecvError::Closed) => return,
                // Something was missed, and with it what changed: start
                // again from what is known now.
                Err(RecvError::Lagged(_)) => seen.reset(&client, &watched),
                // A definition is where a property starts: nothing came
                // before it to compare with.
                Ok(IndiMessage::Define(definition)) => {
                    if !watched.roles(&definition.device).is_empty() {
                        seen.put(definition);
                    }
                }
                Ok(IndiMessage::Delete { device, name }) => match name {
                    Some(name) => {
                        seen.0.remove(&(device, name));
                    }
                    None => seen.0.retain(|(owner, _), _| *owner != device),
                },
                Ok(IndiMessage::Update(update)) => {
                    let roles = watched.roles(&update.device);
                    if roles.is_empty() {
                        continue;
                    }
                    if update.kind == VectorKind::Blob {
                        if update.name == ccd::CCD1 {
                            for (kind, source) in &roles {
                                if *kind == Kind::Camera {
                                    device_event(source, EventType::ImageReady, EventPayload::None);
                                }
                            }
                        }
                        continue;
                    }
                    let Some(before) = seen.get(&update.device, &update.name).cloned() else {
                        // Never seen defined: take it from the client as it
                        // is now, as a start.
                        if let Some(now) = client.property(&update.device, &update.name) {
                            seen.put(now);
                        }
                        continue;
                    };
                    if before.kind != update.kind {
                        continue;
                    }
                    let after = updated(&before, &update);
                    let context = seen.context(&update.device);
                    for (kind, source) in roles {
                        for (event_type, payload) in changes(kind, &before, &after, &context) {
                            device_event(source, event_type, payload);
                        }
                    }
                    seen.put(after);
                }
                Ok(_) => {}
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use scopinator_indi::protocol::parse::parse_element;

    use super::*;

    fn property(xml: &str) -> Property {
        match parse_element(xml.as_bytes()).unwrap() {
            IndiMessage::Define(definition) => definition,
            other => panic!("not a definition: {other:?}"),
        }
    }

    fn numbers(name: &str, state: &str, message: &str, members: &[(&str, f64)]) -> Property {
        let members: String = members
            .iter()
            .map(|(member, value)| {
                format!(
                    r#"<defNumber name="{member}" format="%g" min="0" max="0" step="0">{value}</defNumber>"#
                )
            })
            .collect();
        let message = if message.is_empty() {
            String::new()
        } else {
            format!(r#" message="{message}""#)
        };
        property(&format!(
            r#"<defNumberVector device="D" name="{name}" state="{state}" perm="rw"{message}>{members}</defNumberVector>"#
        ))
    }

    fn switches(name: &str, state: &str, members: &[(&str, bool)]) -> Property {
        let members: String = members
            .iter()
            .map(|(member, on)| {
                format!(
                    r#"<defSwitch name="{member}">{}</defSwitch>"#,
                    if *on { "On" } else { "Off" }
                )
            })
            .collect();
        property(&format!(
            r#"<defSwitchVector device="D" name="{name}" state="{state}" perm="rw" rule="OneOfMany">{members}</defSwitchVector>"#
        ))
    }

    fn position(state: &str, ra: f64, message: &str) -> Property {
        numbers(
            "EQUATORIAL_EOD_COORD",
            state,
            message,
            &[("RA", ra), ("DEC", 20.0)],
        )
    }

    fn types(events: &[(EventType, EventPayload)]) -> Vec<EventType> {
        events
            .iter()
            .map(|(event_type, _)| event_type.clone())
            .collect()
    }

    fn of(kind: Kind, before: &Property, after: &Property) -> Vec<(EventType, EventPayload)> {
        changes(kind, before, after, &Context::default())
    }

    #[test]
    fn a_slew_starts_ends_or_fails_with_the_state_of_the_coordinates() {
        let idle = position("Idle", 6.0, "");
        let ok = position("Ok", 6.0, "");
        let slewing = position("Busy", 6.1, "");
        for before in [&idle, &ok, &position("Alert", 6.0, "")] {
            assert_eq!(
                types(&of(Kind::Mount, before, &slewing)),
                [EventType::SlewStarted]
            );
        }
        for after in [&ok, &idle] {
            let done = of(Kind::Mount, &slewing, after);
            assert_eq!(types(&done), [EventType::SlewCompleted]);
            match &done[0].1 {
                EventPayload::Coordinates(at) => {
                    assert!((at.ra.as_hours() - 6.0).abs() < 1e-9);
                    assert!((at.dec.as_degrees() - 20.0).abs() < 1e-9);
                    assert_eq!(at.epoch, Epoch::JNow);
                }
                other => panic!("got {other:?}"),
            }
        }
        let failed = of(
            Kind::Mount,
            &slewing,
            &position("Alert", 6.05, "Slew limit reached"),
        );
        assert_eq!(types(&failed), [EventType::SlewFailed]);
        match &failed[0].1 {
            EventPayload::Error {
                code,
                message,
                kind,
            } => {
                assert_eq!(*code, 0);
                assert_eq!(message, "Slew limit reached");
                assert_eq!(kind.as_deref(), Some("slew"));
            }
            other => panic!("got {other:?}"),
        }
    }

    #[test]
    fn a_position_that_only_moves_is_no_event() {
        // Tracking: the same state, another right ascension every second.
        assert!(
            of(
                Kind::Mount,
                &position("Ok", 6.0, ""),
                &position("Ok", 6.001, "")
            )
            .is_empty()
        );
        // Still slewing.
        assert!(
            of(
                Kind::Mount,
                &position("Busy", 6.0, ""),
                &position("Busy", 6.5, "")
            )
            .is_empty()
        );
        assert!(
            of(
                Kind::Mount,
                &position("Idle", 6.0, ""),
                &position("Ok", 6.0, "")
            )
            .is_empty()
        );
        // An `Alert` that nothing was under way for is not a failed slew.
        assert!(
            of(
                Kind::Mount,
                &position("Ok", 6.0, ""),
                &position("Alert", 6.0, "no")
            )
            .is_empty()
        );
        // The same property on a device that is not used as a mount.
        assert!(
            of(
                Kind::Camera,
                &position("Ok", 6.0, ""),
                &position("Busy", 6.0, "")
            )
            .is_empty()
        );
    }

    #[test]
    fn parked_is_at_the_park_position_not_on_the_way_to_it() {
        let park = |state, parked: bool| {
            switches(
                "TELESCOPE_PARK",
                state,
                &[("PARK", parked), ("UNPARK", !parked)],
            )
        };
        let out = park("Ok", false);
        let parking = park("Busy", true);
        let parked = park("Ok", true);
        assert!(of(Kind::Mount, &out, &parking).is_empty());
        assert_eq!(
            types(&of(Kind::Mount, &parking, &parked)),
            [EventType::Parked]
        );
        // A mount that parks at once.
        assert_eq!(types(&of(Kind::Mount, &out, &parked)), [EventType::Parked]);
        assert_eq!(
            types(&of(Kind::Mount, &parked, &out)),
            [EventType::Unparked]
        );
        assert_eq!(
            types(&of(Kind::Mount, &parked, &park("Busy", false))),
            [EventType::Unparked]
        );
        // Stopped on the way to park: it never was parked.
        assert!(of(Kind::Mount, &parking, &out).is_empty());
        assert!(of(Kind::Mount, &parked, &parked).is_empty());
    }

    #[test]
    fn tracking_changes_when_the_switch_does() {
        let track = |on: bool| {
            switches(
                "TELESCOPE_TRACK_STATE",
                "Ok",
                &[("TRACK_ON", on), ("TRACK_OFF", !on)],
            )
        };
        let on = of(Kind::Mount, &track(false), &track(true));
        assert_eq!(types(&on), [EventType::TrackingChanged]);
        assert!(matches!(on[0].1, EventPayload::Tracking(true)));
        let off = of(Kind::Mount, &track(true), &track(false));
        assert!(matches!(off[0].1, EventPayload::Tracking(false)));
        assert!(of(Kind::Mount, &track(true), &track(true)).is_empty());
    }

    #[test]
    fn an_exposure_starts_completes_or_fails() {
        let exposure = |state, left: f64, message| {
            numbers(
                "CCD_EXPOSURE",
                state,
                message,
                &[("CCD_EXPOSURE_VALUE", left)],
            )
        };
        let idle = exposure("Idle", 1.0, "");
        let exposing = exposure("Busy", 2.0, "");
        assert_eq!(
            types(&of(Kind::Camera, &idle, &exposing)),
            [EventType::ExposureStarted]
        );
        // Counting down is not an event.
        assert!(of(Kind::Camera, &exposing, &exposure("Busy", 1.0, "")).is_empty());
        assert_eq!(
            types(&of(Kind::Camera, &exposing, &exposure("Ok", 0.0, ""))),
            [EventType::ExposureCompleted]
        );
        // Aborted: over, and not completed.
        assert!(of(Kind::Camera, &exposing, &exposure("Idle", 0.0, "")).is_empty());
        let failed = of(
            Kind::Camera,
            &exposing,
            &exposure("Alert", 0.0, "Shutter stuck"),
        );
        assert_eq!(types(&failed), [EventType::Error]);
        match &failed[0].1 {
            EventPayload::Error { message, kind, .. } => {
                assert_eq!(message, "Shutter stuck");
                assert_eq!(kind.as_deref(), Some("exposure"));
            }
            other => panic!("got {other:?}"),
        }
    }

    #[test]
    fn a_focuser_move_completes_with_the_position_where_it_is_known() {
        let absolute = |state, at: f64| {
            numbers(
                "ABS_FOCUS_POSITION",
                state,
                "",
                &[("FOCUS_ABSOLUTE_POSITION", at)],
            )
        };
        let done = of(
            Kind::Focuser,
            &absolute("Busy", 5200.0),
            &absolute("Ok", 7000.0),
        );
        assert_eq!(types(&done), [EventType::FocuserMoveCompleted]);
        assert!(matches!(done[0].1, EventPayload::FocuserPosition(7000)));
        assert!(
            of(
                Kind::Focuser,
                &absolute("Ok", 5000.0),
                &absolute("Busy", 5000.0)
            )
            .is_empty()
        );
        assert!(
            of(
                Kind::Focuser,
                &absolute("Busy", 5000.0),
                &absolute("Alert", 5100.0)
            )
            .is_empty()
        );

        // A focuser that is never seen busy: it is somewhere else, and
        // that was a move.
        let quick = of(
            Kind::Focuser,
            &absolute("Ok", 5000.0),
            &absolute("Ok", 6000.0),
        );
        assert_eq!(types(&quick), [EventType::FocuserMoveCompleted]);
        assert!(matches!(quick[0].1, EventPayload::FocuserPosition(6000)));
        assert!(
            of(
                Kind::Focuser,
                &absolute("Ok", 5000.0),
                &absolute("Ok", 5000.0)
            )
            .is_empty()
        );

        // A relative move: the position, if any, is in the other property.
        let relative = |state| {
            numbers(
                "REL_FOCUS_POSITION",
                state,
                "",
                &[("FOCUS_RELATIVE_POSITION", 50.0)],
            )
        };
        let unknown = of(Kind::Focuser, &relative("Busy"), &relative("Ok"));
        assert_eq!(types(&unknown), [EventType::FocuserMoveCompleted]);
        assert!(matches!(unknown[0].1, EventPayload::None));
        let known = changes(
            Kind::Focuser,
            &relative("Busy"),
            &relative("Ok"),
            &Context {
                focuser_position: Some(4950),
                ..Context::default()
            },
        );
        assert!(matches!(known[0].1, EventPayload::FocuserPosition(4950)));
    }

    #[test]
    fn a_filter_change_counts_from_zero_and_carries_the_name() {
        let slot =
            |state, slot: f64| numbers("FILTER_SLOT", state, "", &[("FILTER_SLOT_VALUE", slot)]);
        let context = Context {
            filter_names: vec!["Red".into(), "Green".into(), "Blue".into()],
            ..Context::default()
        };
        let arrived = changes(
            Kind::FilterWheel,
            &slot("Busy", 1.0),
            &slot("Ok", 3.0),
            &context,
        );
        assert_eq!(types(&arrived), [EventType::FilterChanged]);
        match &arrived[0].1 {
            EventPayload::FilterPosition { position, name } => {
                assert_eq!(*position, 2);
                assert_eq!(name.as_deref(), Some("Blue"));
            }
            other => panic!("got {other:?}"),
        }
        // A wheel that never shows itself turning.
        let quick = changes(
            Kind::FilterWheel,
            &slot("Ok", 3.0),
            &slot("Ok", 1.0),
            &context,
        );
        assert!(matches!(
            &quick[0].1,
            EventPayload::FilterPosition { position: 0, name } if name.as_deref() == Some("Red")
        ));
        // Starting to turn, the same slot again, and a slot that is none.
        assert!(of(Kind::FilterWheel, &slot("Ok", 1.0), &slot("Busy", 1.0)).is_empty());
        assert!(of(Kind::FilterWheel, &slot("Ok", 1.0), &slot("Ok", 1.0)).is_empty());
        assert!(of(Kind::FilterWheel, &slot("Busy", 1.0), &slot("Ok", 0.0)).is_empty());
        assert!(of(Kind::FilterWheel, &slot("Busy", 1.0), &slot("Alert", 2.0)).is_empty());
        // No names known.
        let unnamed = of(Kind::FilterWheel, &slot("Busy", 1.0), &slot("Ok", 2.0));
        assert!(matches!(
            &unnamed[0].1,
            EventPayload::FilterPosition {
                position: 1,
                name: None
            }
        ));
    }

    #[test]
    fn an_update_replaces_what_it_names_and_leaves_the_rest() {
        let before = position("Ok", 6.0, "");
        let update = match parse_element(
            br#"<setNumberVector device="D" name="EQUATORIAL_EOD_COORD" state="Busy"><oneNumber name="RA">7.5</oneNumber></setNumberVector>"#,
        )
        .unwrap()
        {
            IndiMessage::Update(update) => update,
            other => panic!("{other:?}"),
        };
        let after = updated(&before, &update);
        assert_eq!(after.state, PropertyState::Busy);
        assert_eq!(after.number("RA"), Some(7.5));
        assert_eq!(after.number("DEC"), Some(20.0));
    }

    #[test]
    fn a_device_can_be_watched_as_more_than_one_thing() {
        let id = |suffix: &str| DeviceId::new(format!("indi:test:{suffix}"));
        let watched = Watched {
            backend_id: DeviceId::new("indi:test"),
            mount: Some(("Scope".into(), id("telescope:Scope"))),
            cameras: vec![("Camera".into(), id("camera:Camera"))],
            focuser: None,
            filter_wheel: Some(("Camera".into(), id("filterwheel:Camera"))),
        };
        let kinds = |device: &str| -> Vec<Kind> {
            watched
                .roles(device)
                .iter()
                .map(|(kind, _)| *kind)
                .collect()
        };
        assert_eq!(kinds("Camera"), [Kind::Camera, Kind::FilterWheel]);
        assert_eq!(kinds("Scope"), [Kind::Mount]);
        assert!(kinds("Dome").is_empty());
        assert_eq!(watched.devices(), ["Camera", "Scope"]);
    }
}
