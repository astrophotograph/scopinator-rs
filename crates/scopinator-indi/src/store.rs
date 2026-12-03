//! The client's copy of what the server has defined.

use std::collections::BTreeMap;
use std::sync::Mutex;

use tokio::sync::watch;

use crate::protocol::message::{IndiMessage, MemberValue, PropertyDefinition, PropertyUpdate};
use crate::protocol::property::{PropertyState, SwitchState};

/// A property as the client knows it now: its definition, with the values,
/// state, timestamp and message of the latest update.
pub type Property = PropertyDefinition;

impl PropertyDefinition {
    /// The value of member `name`, if the property has one by that name.
    pub fn member(&self, name: &str) -> Option<&MemberValue> {
        self.members
            .iter()
            .find(|member| member.name == name)
            .map(|member| &member.value)
    }

    pub fn number(&self, name: &str) -> Option<f64> {
        match self.member(name)? {
            MemberValue::Number(value) => Some(*value),
            _ => None,
        }
    }

    pub fn switch(&self, name: &str) -> Option<SwitchState> {
        match self.member(name)? {
            MemberValue::Switch(state) => Some(*state),
            _ => None,
        }
    }

    pub fn text(&self, name: &str) -> Option<&str> {
        match self.member(name)? {
            MemberValue::Text(text) => Some(text),
            _ => None,
        }
    }

    pub fn light(&self, name: &str) -> Option<PropertyState> {
        match self.member(name)? {
            MemberValue::Light(state) => Some(*state),
            _ => None,
        }
    }

    /// True if member `name` is a switch that is on.
    pub fn is_on(&self, name: &str) -> bool {
        self.switch(name) == Some(SwitchState::On)
    }

    /// The name of the first switch member that is on.
    pub fn selected(&self) -> Option<&str> {
        self.members
            .iter()
            .find(|member| member.value == MemberValue::Switch(SwitchState::On))
            .map(|member| member.name.as_str())
    }
}

/// Properties by device and name, with a signal for every change.
#[derive(Debug)]
pub(crate) struct Store {
    properties: Mutex<BTreeMap<(String, String), Property>>,
    /// Counts changes. Waiters watch it.
    changed: watch::Sender<u64>,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            properties: Mutex::new(BTreeMap::new()),
            changed: watch::channel(0).0,
        }
    }
}

impl Store {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<(String, String), Property>> {
        self.properties
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn touch(&self) {
        self.changed
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    /// A receiver that is notified of every change from now on.
    pub(crate) fn watch(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    pub(crate) fn get(&self, device: &str, name: &str) -> Option<Property> {
        self.lock()
            .get(&(device.to_string(), name.to_string()))
            .cloned()
    }

    pub(crate) fn of_device(&self, device: &str) -> Vec<Property> {
        self.lock()
            .iter()
            .filter(|((owner, _), _)| owner == device)
            .map(|(_, property)| property.clone())
            .collect()
    }

    pub(crate) fn devices(&self) -> Vec<String> {
        let mut devices: Vec<String> = self
            .lock()
            .keys()
            .map(|(device, _)| device.clone())
            .collect();
        devices.dedup();
        devices
    }

    /// Forget everything: the connection is gone, and a new one starts from
    /// new definitions.
    pub(crate) fn clear(&self) {
        self.lock().clear();
        self.touch();
    }

    /// Take a message in. Returns false for an update that changes nothing
    /// because it fits no property: one that was never defined, or one
    /// defined as another kind of vector.
    pub(crate) fn apply(&self, message: &IndiMessage) -> bool {
        let applied = match message {
            IndiMessage::Define(definition) => {
                self.lock().insert(
                    (definition.device.clone(), definition.name.clone()),
                    definition.clone(),
                );
                true
            }
            IndiMessage::Update(update) => self.update(update),
            IndiMessage::Delete { device, name } => {
                let mut properties = self.lock();
                match name {
                    Some(name) => {
                        properties.remove(&(device.clone(), name.clone()));
                    }
                    None => properties.retain(|(owner, _), _| owner != device),
                }
                true
            }
            _ => return true,
        };
        if applied {
            self.touch();
        }
        applied
    }

    fn update(&self, update: &PropertyUpdate) -> bool {
        let mut properties = self.lock();
        let Some(property) = properties.get_mut(&(update.device.clone(), update.name.clone()))
        else {
            return false;
        };
        // A vector of another kind is not this property: taking its values
        // would put, say, a number where a switch was defined.
        if property.kind != update.kind {
            return false;
        }
        if let Some(state) = update.state {
            property.state = state;
        }
        if update.timeout.is_some() {
            property.timeout = update.timeout;
        }
        if update.timestamp.is_some() {
            property.timestamp.clone_from(&update.timestamp);
        }
        if update.message.is_some() {
            property.message.clone_from(&update.message);
        }
        for (name, value) in &update.members {
            if let Some(member) = property
                .members
                .iter_mut()
                .find(|member| &member.name == name)
            {
                member.value = value.clone();
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::parse::parse_element;

    fn message(xml: &str) -> IndiMessage {
        parse_element(xml.as_bytes()).unwrap()
    }

    const COORDINATES: &str = r#"<defNumberVector device="Scope" name="EQUATORIAL_EOD_COORD" state="Idle" perm="rw"><defNumber name="RA" format="%g" min="0" max="24" step="0">1</defNumber><defNumber name="DEC" format="%g" min="-90" max="90" step="0">2</defNumber></defNumberVector>"#;

    #[test]
    fn a_definition_then_an_update_gives_the_latest_values() {
        let store = Store::default();
        let mut changes = store.watch();
        assert!(store.apply(&message(COORDINATES)));
        assert!(changes.has_changed().unwrap());
        changes.mark_unchanged();

        // One member only, a new state and a message.
        assert!(store.apply(&message(r#"<setNumberVector device="Scope" name="EQUATORIAL_EOD_COORD" state="Busy" message="slewing"><oneNumber name="RA">5.5</oneNumber></setNumberVector>"#)));
        assert!(changes.has_changed().unwrap());
        let property = store.get("Scope", "EQUATORIAL_EOD_COORD").unwrap();
        assert_eq!(property.number("RA"), Some(5.5));
        assert_eq!(property.number("DEC"), Some(2.0));
        assert_eq!(property.state, PropertyState::Busy);
        assert_eq!(property.message.as_deref(), Some("slewing"));
        // An update that says nothing of the state leaves it.
        store.apply(&message(r#"<setNumberVector device="Scope" name="EQUATORIAL_EOD_COORD"><oneNumber name="DEC">3</oneNumber></setNumberVector>"#));
        let property = store.get("Scope", "EQUATORIAL_EOD_COORD").unwrap();
        assert_eq!(
            (property.number("DEC"), property.state),
            (Some(3.0), PropertyState::Busy)
        );
        assert_eq!(property.number("NOPE"), None);
        assert_eq!(property.switch("RA"), None);
    }

    #[test]
    fn an_update_for_what_was_never_defined_changes_nothing() {
        let store = Store::default();
        let changes = store.watch();
        assert!(!store.apply(&message(r#"<setNumberVector device="Scope" name="X" state="Ok"><oneNumber name="A">1</oneNumber></setNumberVector>"#)));
        assert!(!changes.has_changed().unwrap());
        assert!(store.devices().is_empty());
    }

    #[test]
    fn deleting_removes_a_property_or_a_whole_device() {
        let store = Store::default();
        store.apply(&message(COORDINATES));
        store.apply(&message(r#"<defSwitchVector device="Scope" name="CONNECTION" state="Ok" perm="rw" rule="OneOfMany"><defSwitch name="CONNECT">On</defSwitch><defSwitch name="DISCONNECT">Off</defSwitch></defSwitchVector>"#));
        store.apply(&message(r#"<defTextVector device="Camera" name="DRIVER_INFO" state="Idle" perm="ro"><defText name="DRIVER_INTERFACE">2</defText></defTextVector>"#));
        assert_eq!(store.devices(), ["Camera", "Scope"]);
        assert_eq!(store.of_device("Scope").len(), 2);
        let connection = store.get("Scope", "CONNECTION").unwrap();
        assert!(connection.is_on("CONNECT") && !connection.is_on("DISCONNECT"));
        assert_eq!(connection.selected(), Some("CONNECT"));
        assert_eq!(
            store
                .get("Camera", "DRIVER_INFO")
                .unwrap()
                .text("DRIVER_INTERFACE"),
            Some("2")
        );

        store.apply(&message(
            r#"<delProperty device="Scope" name="CONNECTION"/>"#,
        ));
        assert!(store.get("Scope", "CONNECTION").is_none());
        assert_eq!(store.of_device("Scope").len(), 1);
        store.apply(&message(r#"<delProperty device="Scope"/>"#));
        assert_eq!(store.devices(), ["Camera"]);
        store.clear();
        assert!(store.devices().is_empty());
    }

    /// Any order of messages, against a plain map that follows the rules
    /// of the protocol.
    mod prop {
        use proptest::prelude::*;

        use super::*;
        use crate::protocol::message::{Blob, MemberDefinition, Permission, VectorKind};

        const KINDS: [VectorKind; 5] = [
            VectorKind::Number,
            VectorKind::Switch,
            VectorKind::Text,
            VectorKind::Light,
            VectorKind::Blob,
        ];
        const STATES: [PropertyState; 4] = [
            PropertyState::Idle,
            PropertyState::Ok,
            PropertyState::Busy,
            PropertyState::Alert,
        ];

        fn device() -> impl Strategy<Value = String> {
            proptest::sample::select(&["Scope", "Camera"][..]).prop_map(str::to_string)
        }

        fn property() -> impl Strategy<Value = String> {
            proptest::sample::select(&["P", "Q", "R"][..]).prop_map(str::to_string)
        }

        fn member() -> impl Strategy<Value = String> {
            proptest::sample::select(&["x", "y", "z", "w"][..]).prop_map(str::to_string)
        }

        fn state() -> impl Strategy<Value = PropertyState> {
            proptest::sample::select(&STATES[..])
        }

        fn note() -> impl Strategy<Value = Option<String>> {
            proptest::option::of("[a-c]{1,2}")
        }

        /// A value of the kind a vector of `kind` carries in an update.
        fn value(kind: VectorKind) -> BoxedStrategy<MemberValue> {
            match kind {
                VectorKind::Number => (-5i32..5)
                    .prop_map(|n| MemberValue::Number(f64::from(n)))
                    .boxed(),
                VectorKind::Switch => any::<bool>()
                    .prop_map(|on| {
                        MemberValue::Switch(if on {
                            SwitchState::On
                        } else {
                            SwitchState::Off
                        })
                    })
                    .boxed(),
                VectorKind::Text => "[a-c]{0,2}".prop_map(MemberValue::Text).boxed(),
                VectorKind::Light => state().prop_map(MemberValue::Light).boxed(),
                VectorKind::Blob => proptest::collection::vec(any::<u8>(), 0..3)
                    .prop_map(|data| {
                        MemberValue::Blob(Blob {
                            format: ".fits".into(),
                            data,
                        })
                    })
                    .boxed(),
            }
        }

        fn fits(kind: VectorKind, value: &MemberValue) -> bool {
            matches!(
                (kind, value),
                (VectorKind::Number, MemberValue::Number(_))
                    | (VectorKind::Switch, MemberValue::Switch(_))
                    | (VectorKind::Text, MemberValue::Text(_))
                    | (VectorKind::Light, MemberValue::Light(_))
                    | (VectorKind::Blob, MemberValue::Blob(_) | MemberValue::NoBlob)
            )
        }

        fn definition() -> impl Strategy<Value = PropertyDefinition> {
            proptest::sample::select(&KINDS[..]).prop_flat_map(|kind| {
                let members = proptest::collection::btree_map(member(), value(kind), 0..4);
                (device(), property(), state(), note(), note(), members).prop_map(
                    move |(device, name, state, timestamp, message, members)| PropertyDefinition {
                        kind,
                        device,
                        name,
                        label: None,
                        group: None,
                        state,
                        permission: Permission::ReadWrite,
                        rule: None,
                        timeout: None,
                        timestamp,
                        message,
                        members: members
                            .into_iter()
                            .map(|(name, value)| MemberDefinition {
                                name,
                                label: None,
                                // A BLOB is defined without a value.
                                value: if kind == VectorKind::Blob {
                                    MemberValue::NoBlob
                                } else {
                                    value
                                },
                                limits: None,
                            })
                            .collect(),
                    },
                )
            })
        }

        /// An update of any kind for any property: it may be for one that
        /// is not defined, of another kind than it was defined with, name
        /// members it does not have, or name one twice.
        fn update() -> impl Strategy<Value = PropertyUpdate> {
            proptest::sample::select(&KINDS[..]).prop_flat_map(|kind| {
                let members = proptest::collection::vec((member(), value(kind)), 0..5);
                (
                    device(),
                    property(),
                    proptest::option::of(state()),
                    proptest::option::of(0u8..3),
                    note(),
                    note(),
                    members,
                )
                    .prop_map(
                        move |(device, name, state, timeout, timestamp, message, members)| {
                            PropertyUpdate {
                                kind,
                                device,
                                name,
                                state,
                                timeout: timeout.map(f64::from),
                                timestamp,
                                message,
                                members,
                            }
                        },
                    )
            })
        }

        #[derive(Debug, Clone)]
        enum Step {
            Message(IndiMessage),
            /// The connection was lost.
            Clear,
        }

        fn step() -> impl Strategy<Value = Step> {
            prop_oneof![
                5 => definition().prop_map(|d| Step::Message(IndiMessage::Define(d))),
                8 => update().prop_map(|u| Step::Message(IndiMessage::Update(u))),
                2 => (device(), proptest::option::weighted(0.7, property()))
                    .prop_map(|(device, name)| Step::Message(IndiMessage::Delete { device, name })),
                1 => Just(Step::Message(IndiMessage::Message {
                    device: None,
                    timestamp: None,
                    text: "hello".into(),
                })),
                1 => Just(Step::Clear),
            ]
        }

        type Model = BTreeMap<(String, String), PropertyDefinition>;

        /// What the protocol says `message` does to `model`. True if it
        /// changed anything a reader could be waiting for.
        fn follow(model: &mut Model, step: &Step) -> bool {
            let message = match step {
                Step::Clear => {
                    model.clear();
                    return true;
                }
                Step::Message(message) => message,
            };
            match message {
                IndiMessage::Define(definition) => {
                    let key = (definition.device.clone(), definition.name.clone());
                    model.insert(key, definition.clone());
                    true
                }
                IndiMessage::Update(update) => {
                    let key = (update.device.clone(), update.name.clone());
                    let Some(property) = model.get_mut(&key) else {
                        return false;
                    };
                    // A vector of another kind is not this property.
                    if property.kind != update.kind {
                        return false;
                    }
                    property.state = update.state.unwrap_or(property.state);
                    property.timeout = update.timeout.or(property.timeout);
                    property.timestamp = update.timestamp.clone().or(property.timestamp.take());
                    property.message = update.message.clone().or(property.message.take());
                    for member in &mut property.members {
                        // Named twice: the later one stands.
                        if let Some((_, value)) = update
                            .members
                            .iter()
                            .rev()
                            .find(|(name, _)| name == &member.name)
                        {
                            member.value = value.clone();
                        }
                    }
                    true
                }
                IndiMessage::Delete { device, name } => {
                    match name {
                        Some(name) => {
                            model.remove(&(device.clone(), name.clone()));
                        }
                        None => model.retain(|(owner, _), _| owner != device),
                    }
                    true
                }
                _ => false,
            }
        }

        proptest! {
            #[test]
            fn the_store_is_what_the_messages_say(
                steps in proptest::collection::vec(step(), 0..40),
            ) {
                let store = Store::default();
                let mut model = Model::new();
                let changes = store.watch();
                for (index, step) in steps.iter().enumerate() {
                    let before = *changes.borrow();
                    let changed = follow(&mut model, step);
                    match step {
                        Step::Clear => store.clear(),
                        Step::Message(message) => {
                            let applied = store.apply(message);
                            let refused = matches!(message, IndiMessage::Update(_)) && !changed;
                            prop_assert_eq!(applied, !refused, "step {}", index);
                        }
                    }
                    // Waiters are woken for a change, and only for one.
                    prop_assert_eq!(*changes.borrow() != before, changed, "step {}", index);

                    prop_assert_eq!(&*store.lock(), &model, "step {}", index);
                    for ((device, name), property) in &model {
                        prop_assert_eq!(store.get(device, name), Some(property.clone()));
                        // No value of another kind gets into a property.
                        for member in &property.members {
                            prop_assert!(
                                fits(property.kind, &member.value),
                                "step {}: {:?} in a {:?} vector", index, member.value, property.kind
                            );
                        }
                    }
                    let mut devices: Vec<String> =
                        model.keys().map(|(device, _)| device.clone()).collect();
                    devices.dedup();
                    prop_assert_eq!(store.devices(), devices.clone());
                    for device in ["Scope", "Camera"] {
                        let of_device: Vec<PropertyDefinition> = model
                            .iter()
                            .filter(|((owner, _), _)| owner == device)
                            .map(|(_, property)| property.clone())
                            .collect();
                        prop_assert_eq!(store.of_device(device), of_device);
                    }
                }
            }
        }
    }
}
