//! Whole-message encryption on the control port (`rpc1`, firmware 10.03).
//!
//! From firmware 10.03 a verified connection to port 4700 carries each JSON
//! message as one record: the line `rpc1:` followed by the base64 of a
//! header, an AES-128-GCM ciphertext of the message and its tag. The keys
//! come from a 48-byte secret that the telescope sends in its `verify_client`
//! reply (`result.key_envelope.data`), wrapped to the public half of the key
//! the client signed the challenge with. A plain request other than the
//! handshake's makes the telescope close the connection.
//!
//! **Not yet tried on a telescope.** This follows the specification named
//! below and agrees with its reference implementation; no telescope running
//! firmware 10.03 has been used with it.
//!
//! This module is the cryptography alone: [`Session::open_envelope`] turns
//! an envelope into a session, whose [`Sealer`] and [`Opener`] write and
//! read record lines. The control connection uses it by itself; nothing
//! here needs calling to talk to a telescope.
//!
//! The rules are R13 to R21 and R29 to R44 of the secure-communication
//! chapter of [seestar-spec](https://github.com/zmerlynn/seestar-spec), and
//! the records agree byte for byte with that project's reference
//! implementation (a test below holds its known answer).
//!
//! Each end seals one direction and opens the other. [`Side::Device`] is the
//! telescope's end, for simulators and tests; with it comes
//! [`wrap_secret`], what a telescope does to the secret before sending it.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes128Gcm, Nonce};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use hkdf::Hkdf;
use rsa::{Oaep, RsaPublicKey};
use sha2::Sha256;

use crate::auth::InteropKey;

/// What every record line starts with.
pub const PREFIX: &str = "rpc1:";
/// The longest message one record carries, without its line break.
pub const MAX_PLAINTEXT: usize = 2 * 1024 * 1024;
/// The size of the secret a session's keys are derived from.
pub const SECRET_LEN: usize = 48;

const HEADER_LEN: usize = 36;
const TAG_LEN: usize = 16;
const MIN_RECORD: usize = HEADER_LEN + TAG_LEN;
const MAX_RECORD: usize = MIN_RECORD + MAX_PLAINTEXT;
/// What the OAEP label starts with; the challenge follows.
const ENVELOPE_LABEL: &str = "seestar-rpc-envelope-v1:";
/// The first 16 bytes of every record's associated data.
const AAD_PREFIX: &[u8; 16] = b"seestar-field-v1";
/// The four context strings of a message record, each with its two-byte
/// length: `json` and three empty ones.
const AAD_CONTEXT: &[u8; 12] = &[0, 4, b'j', b's', b'o', b'n', 0, 0, 0, 0, 0, 0];

/// What a protected string inside a message starts with (firmware 9.75 and
/// later: the access point's password, and nothing else so far).
pub const FIELD_PREFIX: &str = "enc1:";
/// The longest text one protected string carries.
pub const MAX_FIELD_PLAINTEXT: usize = 128;
/// The longest protected string, prefix included.
const MAX_FIELD_TOKEN: usize = 512;
/// The longest one of the strings a protected string is bound to.
const MAX_CONTEXT: usize = 256;

/// The names a `key_envelope` must give for its wrapping, key derivation and
/// cipher to be the ones implemented here.
pub const WRAP: &str = "RSA-OAEP-SHA256";
pub const KDF: &str = "HKDF-SHA256";
pub const CIPHER: &str = "AES-128-GCM";

/// Why a record or an envelope was refused. No variant carries key
/// material, a nonce or message text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Rpc1Error {
    /// The key envelope is not base64, was not wrapped to this key, or was
    /// wrapped for another challenge.
    #[error("the key envelope cannot be unwrapped with this key and challenge")]
    Envelope,
    /// Not a record: no `rpc1:` prefix, not canonical base64, the wrong
    /// size, or a header that contradicts itself.
    #[error("malformed rpc1 record")]
    Malformed,
    /// A record of another session.
    #[error("rpc1 record is for another session")]
    WrongSession,
    /// The record's sequence is not above the last one accepted.
    #[error("rpc1 record replayed or out of order")]
    Replay,
    /// The record was altered, or sealed with other keys.
    #[error("rpc1 record failed authentication")]
    Authentication,
    /// The message has a line break or a NUL in it, or is too long.
    #[error("message cannot be sent as an rpc1 record")]
    Message,
    /// The text is too long for a protected string, or one of the strings
    /// it is bound to is.
    #[error("text cannot be sent as a protected string")]
    Field,
    /// Every sequence number has been used.
    #[error("rpc1 sequence exhausted")]
    Exhausted,
}

/// Which end of the connection a session is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Seals requests, opens replies and events.
    Client,
    /// Seals replies and events, opens requests. For simulators and tests.
    Device,
}

/// One direction's key, nonce prefix and the byte that names the direction
/// in the associated data.
struct Direction {
    cipher: Aes128Gcm,
    nonce_prefix: [u8; 4],
    /// 0 for what the telescope receives, 1 for what it sends.
    marker: u8,
}

impl Direction {
    /// The keys of one direction (`c2s` or `s2c`) for one use: `json` for
    /// whole messages, `wifi` for the protected strings.
    fn derive(secret: &[u8; SECRET_LEN], context: &str, name: &str, marker: u8) -> Self {
        let (salt, key_material) = secret.split_at(16);
        let mut derived = [0u8; 20];
        Hkdf::<Sha256>::new(Some(salt), key_material)
            .expand(
                format!("seestar-rpc-v1/{context}/{name}").as_bytes(),
                &mut derived,
            )
            .expect("20 bytes is within what HKDF-SHA256 gives");
        let cipher = Aes128Gcm::new_from_slice(&derived[..16]).expect("an AES-128 key is 16 bytes");
        let mut nonce_prefix = [0u8; 4];
        nonce_prefix.copy_from_slice(&derived[16..]);
        Self {
            cipher,
            nonce_prefix,
            marker,
        }
    }

    fn to_device(secret: &[u8; SECRET_LEN], context: &str) -> Self {
        Self::derive(secret, context, "c2s", 0)
    }

    fn from_device(secret: &[u8; SECRET_LEN], context: &str) -> Self {
        Self::derive(secret, context, "s2c", 1)
    }

    /// The associated data of a record: a fixed prefix, the direction, the
    /// header, and `context`, the serialized strings the record is bound to.
    fn associated_data(&self, header: &[u8], context: &[u8]) -> Vec<u8> {
        let mut data = Vec::with_capacity(AAD_PREFIX.len() + 1 + HEADER_LEN + context.len());
        data.extend_from_slice(AAD_PREFIX);
        data.push(self.marker);
        data.extend_from_slice(header);
        data.extend_from_slice(context);
        data
    }

    /// The header of the record with this sequence number.
    fn header(&self, id: &[u8; 16], sequence: u64) -> [u8; HEADER_LEN] {
        let mut header = [0u8; HEADER_LEN];
        header[..16].copy_from_slice(id);
        header[16..24].copy_from_slice(&sequence.to_be_bytes());
        header[24..28].copy_from_slice(&self.nonce_prefix);
        header[28..36].copy_from_slice(&sequence.to_be_bytes());
        header
    }

    /// Header, ciphertext and tag of `text` under this direction's key.
    fn seal(&self, id: &[u8; 16], sequence: u64, text: &[u8], context: &[u8]) -> Option<Vec<u8>> {
        let header = self.header(id, sequence);
        let sealed = self
            .cipher
            .encrypt(
                Nonce::from_slice(&header[24..36]),
                Payload {
                    msg: text,
                    aad: &self.associated_data(&header, context),
                },
            )
            .ok()?;
        let mut record = Vec::with_capacity(HEADER_LEN + sealed.len());
        record.extend_from_slice(&header);
        record.extend_from_slice(&sealed);
        Some(record)
    }

    /// The text of a record of session `id`, and its sequence number, if
    /// the record is of that session, above `accepted`, and verifies.
    fn open(
        &self,
        id: &[u8; 16],
        accepted: u64,
        record: &[u8],
        context: &[u8],
    ) -> Result<(String, u64), Rpc1Error> {
        let (header, sealed) = record.split_at(HEADER_LEN);
        if header[..16] != *id {
            return Err(Rpc1Error::WrongSession);
        }
        // The nonce is this direction's prefix and the sequence again.
        if header[24..28] != self.nonce_prefix || header[28..36] != header[16..24] {
            return Err(Rpc1Error::Malformed);
        }
        let sequence = u64::from_be_bytes(header[16..24].try_into().expect("eight bytes"));
        if sequence <= accepted {
            return Err(Rpc1Error::Replay);
        }
        let text = self
            .cipher
            .decrypt(
                Nonce::from_slice(&header[24..36]),
                Payload {
                    msg: sealed,
                    aad: &self.associated_data(header, context),
                },
            )
            .map_err(|_| Rpc1Error::Authentication)?;
        let text = String::from_utf8(text).map_err(|_| Rpc1Error::Malformed)?;
        if text.contains('\0') {
            return Err(Rpc1Error::Malformed);
        }
        Ok((text, sequence))
    }
}

/// The record state of one verified connection: a [`Sealer`] for what this
/// end sends and an [`Opener`] for what it receives. A session belongs to
/// the connection whose `verify_client` produced it and ends with it.
pub struct Session {
    sealer: Sealer,
    opener: Opener,
    fields: Fields,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").finish_non_exhaustive()
    }
}

impl Session {
    /// The session for a secret, for one end of the connection.
    pub fn from_secret(secret: &[u8; SECRET_LEN], side: Side) -> Self {
        let mut id = [0u8; 16];
        id.copy_from_slice(&secret[..16]);
        let pair = |context: &str| match side {
            Side::Client => (
                Direction::to_device(secret, context),
                Direction::from_device(secret, context),
            ),
            Side::Device => (
                Direction::from_device(secret, context),
                Direction::to_device(secret, context),
            ),
        };
        let (sealing, opening) = pair("json");
        let (field_sealing, field_opening) = pair("wifi");
        Self {
            fields: Fields {
                id,
                sealing: field_sealing,
                opening: field_opening,
                sent: 0,
                accepted: 0,
            },
            sealer: Sealer {
                id,
                direction: sealing,
                sent: 0,
            },
            opener: Opener {
                id,
                direction: opening,
                accepted: 0,
            },
        }
    }

    /// The client's session from a `verify_client` reply: unwrap
    /// `key_envelope.data` with the key that signed `challenge`, the string
    /// of the `get_verify_str` reply before it. An envelope opens only with
    /// the challenge it was made for.
    pub fn open_envelope(key: &InteropKey, data: &str, challenge: &str) -> Result<Self, Rpc1Error> {
        let wrapped = BASE64
            .decode(data.trim())
            .map_err(|_| Rpc1Error::Envelope)?;
        let padding = Oaep::new_with_label::<Sha256, _>(format!("{ENVELOPE_LABEL}{challenge}"));
        let secret = key
            .private_key()
            .decrypt(padding, &wrapped)
            .map_err(|_| Rpc1Error::Envelope)?;
        let secret: [u8; SECRET_LEN] = secret.try_into().map_err(|_| Rpc1Error::Envelope)?;
        Ok(Self::from_secret(&secret, Side::Client))
    }

    /// The two halves, to be used by a writer and a reader separately.
    pub fn split(self) -> (Sealer, Opener) {
        (self.sealer, self.opener)
    }

    /// The two halves and the session's protected strings.
    pub fn into_parts(self) -> (Sealer, Opener, Fields) {
        (self.sealer, self.opener, self.fields)
    }
}

/// What a telescope does with a session's secret before sending it: wrap it
/// to the client key's public half, labelled with the challenge. The result
/// is the `data` of a `key_envelope`. For simulators and tests.
pub fn wrap_secret<R: rsa::rand_core::CryptoRngCore>(
    rng: &mut R,
    public_key: &RsaPublicKey,
    secret: &[u8; SECRET_LEN],
    challenge: &str,
) -> Result<String, Rpc1Error> {
    let padding = Oaep::new_with_label::<Sha256, _>(format!("{ENVELOPE_LABEL}{challenge}"));
    public_key
        .encrypt(rng, padding, secret)
        .map(|wrapped| BASE64.encode(wrapped))
        .map_err(|_| Rpc1Error::Envelope)
}

/// Seals the messages one end sends. Each record takes the next sequence
/// number, starting at 1; none is used twice.
pub struct Sealer {
    id: [u8; 16],
    direction: Direction,
    sent: u64,
}

impl std::fmt::Debug for Sealer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sealer")
            .field("sent", &self.sent)
            .finish_non_exhaustive()
    }
}

impl Sealer {
    /// One JSON message as a record line ending in CR LF. The message must
    /// be without its own line break, and have no NUL in it.
    pub fn seal(&mut self, message: &str) -> Result<String, Rpc1Error> {
        if message.len() > MAX_PLAINTEXT || message.contains(['\r', '\n', '\0']) {
            return Err(Rpc1Error::Message);
        }
        let sequence = self.sent.checked_add(1).ok_or(Rpc1Error::Exhausted)?;
        let record = self
            .direction
            .seal(&self.id, sequence, message.as_bytes(), AAD_CONTEXT)
            .ok_or(Rpc1Error::Message)?;
        // Counted only once the record exists.
        self.sent = sequence;
        let mut line = String::with_capacity(PREFIX.len() + record.len().div_ceil(3) * 4 + 2);
        line.push_str(PREFIX);
        BASE64.encode_string(&record, &mut line);
        line.push_str("\r\n");
        Ok(line)
    }
}

/// Opens the records one end receives. A record is accepted once: its
/// sequence must be above the last accepted one.
pub struct Opener {
    id: [u8; 16],
    direction: Direction,
    accepted: u64,
}

impl std::fmt::Debug for Opener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Opener")
            .field("accepted", &self.accepted)
            .finish_non_exhaustive()
    }
}

/// True if `line` claims to be a record. Anything else on a connection is a
/// plain JSON line.
pub fn is_record(line: &str) -> bool {
    line.starts_with(PREFIX)
}

impl Opener {
    /// The JSON message in a record line, with or without its line break.
    pub fn open(&mut self, line: &str) -> Result<String, Rpc1Error> {
        let line = line.strip_suffix('\n').unwrap_or(line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let text = line.strip_prefix(PREFIX).ok_or(Rpc1Error::Malformed)?;
        if text.len() > MAX_RECORD.div_ceil(3) * 4 {
            return Err(Rpc1Error::Malformed);
        }
        let record = BASE64.decode(text).map_err(|_| Rpc1Error::Malformed)?;
        // Canonical base64 only: what was sent is what encoding gives back.
        if !(MIN_RECORD..=MAX_RECORD).contains(&record.len()) || BASE64.encode(&record) != text {
            return Err(Rpc1Error::Malformed);
        }
        let (message, sequence) =
            self.direction
                .open(&self.id, self.accepted, &record, AAD_CONTEXT)?;
        // Only a record that verified moves the mark.
        self.accepted = sequence;
        Ok(message)
    }
}

/// What a protected string is bound to: the method and the member it
/// travels in, and the network name it belongs to. A string sealed for one
/// place does not open in another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldContext<'a> {
    /// The method whose request or reply carries the string.
    pub method: &'a str,
    /// The member, as the firmware names it (`ap.passwd`, `key`, `psk`).
    pub field: &'a str,
    /// The SSID of the network the password is for.
    pub ssid: &'a str,
}

impl<'a> FieldContext<'a> {
    /// The access point's password in a `get_device_state` reply.
    pub fn access_point_password(ssid: &'a str) -> Self {
        Self {
            method: "get_device_state",
            field: "ap.passwd",
            ssid,
        }
    }

    /// The four strings as they go into the associated data, each after its
    /// two-byte length: `wifi`, then these three.
    fn serialized(&self) -> Result<Vec<u8>, Rpc1Error> {
        let mut out = Vec::new();
        for text in ["wifi", self.method, self.field, self.ssid] {
            if text.len() > MAX_CONTEXT {
                return Err(Rpc1Error::Field);
            }
            let length = u16::try_from(text.len()).map_err(|_| Rpc1Error::Field)?;
            out.extend_from_slice(&length.to_be_bytes());
            out.extend_from_slice(text.as_bytes());
        }
        Ok(out)
    }
}

/// The protected strings of a session (`enc1`): single values inside
/// otherwise plain messages, which is all that firmware 9.75 encrypts and
/// which 10.03 still uses inside its encrypted messages. They have keys and
/// sequence numbers of their own, apart from the message records'.
///
/// Not yet tried on a telescope.
pub struct Fields {
    id: [u8; 16],
    sealing: Direction,
    opening: Direction,
    sent: u64,
    accepted: u64,
}

impl std::fmt::Debug for Fields {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fields")
            .field("sent", &self.sent)
            .field("accepted", &self.accepted)
            .finish_non_exhaustive()
    }
}

/// True if `value` claims to be a protected string. Anything else is the
/// text itself, as older firmware sends it.
pub fn is_field(value: &str) -> bool {
    value.starts_with(FIELD_PREFIX)
}

impl Fields {
    /// `text` as a protected string for the place `context` names.
    pub fn seal(&mut self, text: &str, context: &FieldContext<'_>) -> Result<String, Rpc1Error> {
        if text.len() > MAX_FIELD_PLAINTEXT || text.contains('\0') {
            return Err(Rpc1Error::Field);
        }
        let context = context.serialized()?;
        let sequence = self.sent.checked_add(1).ok_or(Rpc1Error::Exhausted)?;
        let record = self
            .sealing
            .seal(&self.id, sequence, text.as_bytes(), &context)
            .ok_or(Rpc1Error::Field)?;
        self.sent = sequence;
        Ok(format!("{FIELD_PREFIX}{}", BASE64.encode(record)))
    }

    /// The text of a protected string received in the place `context`
    /// names.
    pub fn open(&mut self, token: &str, context: &FieldContext<'_>) -> Result<String, Rpc1Error> {
        if token.len() > MAX_FIELD_TOKEN {
            return Err(Rpc1Error::Malformed);
        }
        let text = token
            .strip_prefix(FIELD_PREFIX)
            .ok_or(Rpc1Error::Malformed)?;
        let record = BASE64.decode(text).map_err(|_| Rpc1Error::Malformed)?;
        if !(MIN_RECORD..=MIN_RECORD + MAX_FIELD_PLAINTEXT).contains(&record.len())
            || BASE64.encode(&record) != text
        {
            return Err(Rpc1Error::Malformed);
        }
        let context = context.serialized().map_err(|_| Rpc1Error::Malformed)?;
        let (text, sequence) = self
            .opening
            .open(&self.id, self.accepted, &record, &context)?;
        self.accepted = sequence;
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use rsa::RsaPrivateKey;
    use rsa::pkcs8::EncodePrivateKey;

    use super::*;

    fn fixed_secret() -> [u8; SECRET_LEN] {
        let mut secret = [0u8; SECRET_LEN];
        for (index, byte) in secret.iter_mut().enumerate() {
            *byte = u8::try_from(index).unwrap();
        }
        secret
    }

    fn pair() -> (Session, Session) {
        (
            Session::from_secret(&fixed_secret(), Side::Client),
            Session::from_secret(&fixed_secret(), Side::Device),
        )
    }

    /// The known answer of the spec's reference implementation
    /// (zmerlynn/seestar-wormhole, `internal/proxy/rpc1/rpc1_test.go`, public
    /// domain), which its authors computed three independent ways: the
    /// secret 0, 1, .. 47, the first record a client sends.
    const KNOWN_MESSAGE: &str = r#"{"id":3,"method":"get_device_state"}"#;
    const KNOWN_RECORD: &str = "rpc1:AAECAwQFBgcICQoLDA0ODwAAAAAAAAABYIarFgAAAAAAAAABz1PpLr97K1UDYJBUHi8gCsZJBJBx54rt4jQw3uVyBXXAz5JJoebRPl+yObiyjHN3VSYAdg==\r\n";

    #[test]
    fn the_first_record_of_a_known_secret_is_the_reference_implementations() {
        let (client, device) = pair();
        let (mut sealer, _) = client.split();
        assert_eq!(sealer.seal(KNOWN_MESSAGE).unwrap(), KNOWN_RECORD);
        // And the device's end reads it.
        let (_, mut opener) = device.split();
        assert_eq!(opener.open(KNOWN_RECORD).unwrap(), KNOWN_MESSAGE);
    }

    #[test]
    fn each_end_reads_what_the_other_seals_and_not_its_own() {
        let (client, device) = pair();
        let (mut to_device, mut from_device) = client.split();
        let (mut to_client, mut from_client) = device.split();

        let request = to_device
            .seal(r#"{"id":1,"method":"pi_get_time"}"#)
            .unwrap();
        assert!(is_record(&request) && request.ends_with("\r\n"));
        assert_eq!(
            from_client.open(&request).unwrap(),
            r#"{"id":1,"method":"pi_get_time"}"#
        );
        let reply = to_client.seal(r#"{"id":1,"code":0,"result":0}"#).unwrap();
        // With or without the line break.
        assert_eq!(
            from_device.open(reply.trim_end()).unwrap(),
            r#"{"id":1,"code":0,"result":0}"#
        );

        // The two directions have different keys: a client cannot read a
        // request, its own or another's, as if the telescope had sent it.
        let again = to_device.seal("{}").unwrap();
        assert!(from_device.open(&again).is_err());
        // Non-ASCII text goes through as it is.
        let named = to_device.seal(r#"{"name":"Ré 中"}"#).unwrap();
        assert_eq!(from_client.open(&named).unwrap(), r#"{"name":"Ré 中"}"#);
    }

    #[test]
    fn sequences_start_at_one_and_a_record_is_accepted_once() {
        let (client, device) = pair();
        let (mut sealer, _) = client.split();
        let (_, mut opener) = device.split();
        let first = sealer.seal("{\"n\":1}").unwrap();
        let second = sealer.seal("{\"n\":2}").unwrap();
        let third = sealer.seal("{\"n\":3}").unwrap();
        let sequence = |line: &str| {
            let record = BASE64
                .decode(line.trim_end().strip_prefix(PREFIX).unwrap())
                .unwrap();
            u64::from_be_bytes(record[16..24].try_into().unwrap())
        };
        assert_eq!(
            [sequence(&first), sequence(&second), sequence(&third)],
            [1, 2, 3]
        );

        // Gaps are allowed; going back is not.
        assert_eq!(opener.open(&first).unwrap(), "{\"n\":1}");
        assert_eq!(opener.open(&third).unwrap(), "{\"n\":3}");
        assert_eq!(opener.open(&second), Err(Rpc1Error::Replay));
        assert_eq!(opener.open(&third), Err(Rpc1Error::Replay));
        assert_eq!(opener.open(&first), Err(Rpc1Error::Replay));
    }

    #[test]
    fn a_record_that_does_not_verify_does_not_move_the_mark() {
        let (client, device) = pair();
        let (mut sealer, _) = client.split();
        let (_, mut opener) = device.split();
        let good = sealer.seal("{\"n\":1}").unwrap();
        // The last byte of the tag, changed.
        let mut record = BASE64
            .decode(good.trim_end().strip_prefix(PREFIX).unwrap())
            .unwrap();
        *record.last_mut().unwrap() ^= 1;
        let bad = format!("{PREFIX}{}", BASE64.encode(&record));
        assert_eq!(opener.open(&bad), Err(Rpc1Error::Authentication));
        // The real one is still accepted afterwards.
        assert_eq!(opener.open(&good).unwrap(), "{\"n\":1}");
    }

    #[test]
    fn what_is_not_a_well_formed_record_of_this_session_is_refused() {
        let (client, device) = pair();
        let (mut sealer, _) = client.split();
        let (_, mut opener) = device.split();
        let good = sealer.seal("{}").unwrap();
        let record = BASE64
            .decode(good.trim_end().strip_prefix(PREFIX).unwrap())
            .unwrap();
        let line = |record: &[u8]| format!("{PREFIX}{}", BASE64.encode(record));

        assert_eq!(opener.open("{\"id\":1}"), Err(Rpc1Error::Malformed));
        assert_eq!(opener.open("rpc1:"), Err(Rpc1Error::Malformed));
        assert_eq!(opener.open("rpc1:!!!!"), Err(Rpc1Error::Malformed));
        assert_eq!(opener.open("RPC1:AAAA"), Err(Rpc1Error::Malformed));
        // Too short to hold a header and a tag.
        assert_eq!(opener.open(&line(&record[..51])), Err(Rpc1Error::Malformed));
        // Base64 with its padding left off.
        let padded = sealer.seal("{\"a\":1}").unwrap();
        let unpadded = padded.trim_end().trim_end_matches('=');
        assert_ne!(unpadded, padded.trim_end());
        assert_eq!(opener.open(unpadded), Err(Rpc1Error::Malformed));

        let mut other_session = record.clone();
        other_session[0] ^= 0xff;
        assert_eq!(
            opener.open(&line(&other_session)),
            Err(Rpc1Error::WrongSession)
        );
        let mut other_prefix = record.clone();
        other_prefix[24] ^= 0xff;
        assert_eq!(opener.open(&line(&other_prefix)), Err(Rpc1Error::Malformed));
        // The two copies of the sequence disagree.
        let mut split_sequence = record.clone();
        split_sequence[35] ^= 1;
        assert_eq!(
            opener.open(&line(&split_sequence)),
            Err(Rpc1Error::Malformed)
        );
        // A sequence of zero is below the first that is accepted.
        let mut zero = record.clone();
        zero[16..24].fill(0);
        zero[28..36].fill(0);
        assert_eq!(opener.open(&line(&zero)), Err(Rpc1Error::Replay));
        // A session with the same identifier and other key material: its
        // nonce prefix differs too, so the header already contradicts it.
        let mut other = fixed_secret();
        other[40] ^= 1;
        let (_, mut stranger) = Session::from_secret(&other, Side::Device).split();
        assert_eq!(stranger.open(&good), Err(Rpc1Error::Malformed));

        assert_eq!(opener.open(&good).unwrap(), "{}");
    }

    #[test]
    fn a_message_with_a_line_break_or_a_nul_is_not_sealed() {
        let (mut sealer, _) = Session::from_secret(&fixed_secret(), Side::Client).split();
        for message in ["{}\r\n", "{\n}", "a\rb", "a\0b"] {
            assert_eq!(sealer.seal(message), Err(Rpc1Error::Message), "{message:?}");
        }
        let too_long = "x".repeat(MAX_PLAINTEXT + 1);
        assert_eq!(sealer.seal(&too_long), Err(Rpc1Error::Message));
        // None of those used a sequence number.
        assert_eq!(sealer.seal(KNOWN_MESSAGE).unwrap(), KNOWN_RECORD);
    }

    #[test]
    fn the_largest_message_goes_through() {
        let (client, device) = pair();
        let (mut sealer, _) = client.split();
        let (_, mut opener) = device.split();
        let largest = "x".repeat(MAX_PLAINTEXT);
        let line = sealer.seal(&largest).unwrap();
        assert_eq!(opener.open(&line).unwrap().len(), MAX_PLAINTEXT);
    }

    fn test_key() -> (InteropKey, RsaPublicKey) {
        let private = RsaPrivateKey::new(&mut rand::thread_rng(), 1024).unwrap();
        let public = private.to_public_key();
        let pem = private.to_pkcs8_pem(rsa::pkcs8::LineEnding::LF).unwrap();
        (InteropKey::from_pem(pem.as_str()).unwrap(), public)
    }

    #[test]
    fn an_envelope_opens_with_its_key_and_its_challenge_only() {
        let (key, public) = test_key();
        let challenge = "c3ludGhldGljLWNoYWxsZW5nZS0wMDAx";
        let data =
            wrap_secret(&mut rand::thread_rng(), &public, &fixed_secret(), challenge).unwrap();

        // The session it gives is the one of the secret.
        let (mut sealer, _) = Session::open_envelope(&key, &data, challenge)
            .unwrap()
            .split();
        assert_eq!(sealer.seal(KNOWN_MESSAGE).unwrap(), KNOWN_RECORD);

        // Another challenge, another key, and what is not an envelope.
        assert_eq!(
            Session::open_envelope(&key, &data, "another-challenge-of-32-chars-00").err(),
            Some(Rpc1Error::Envelope)
        );
        let (stranger, _) = test_key();
        assert_eq!(
            Session::open_envelope(&stranger, &data, challenge).err(),
            Some(Rpc1Error::Envelope)
        );
        for junk in ["", "not base64", "AAAA"] {
            assert_eq!(
                Session::open_envelope(&key, junk, challenge).err(),
                Some(Rpc1Error::Envelope),
                "{junk:?}"
            );
        }
        // A secret of the wrong length, wrapped properly.
        let padding = Oaep::new_with_label::<Sha256, _>(format!("{ENVELOPE_LABEL}{challenge}"));
        let short = public
            .encrypt(&mut rand::thread_rng(), padding, &[7u8; 32])
            .unwrap();
        assert_eq!(
            Session::open_envelope(&key, &BASE64.encode(short), challenge).err(),
            Some(Rpc1Error::Envelope)
        );
    }

    const AP: FieldContext<'static> = FieldContext {
        method: "get_device_state",
        field: "ap.passwd",
        ssid: "S30_1a2b3c",
    };

    fn fields() -> (Fields, Fields) {
        let (client, device) = pair();
        (client.into_parts().2, device.into_parts().2)
    }

    #[test]
    fn a_protected_string_opens_at_the_other_end_in_the_place_it_was_sealed_for() {
        let (mut client, mut device) = fields();
        let token = device.seal("correct horse", &AP).unwrap();
        assert!(is_field(&token) && !token.contains(['\r', '\n']));
        assert_eq!(FieldContext::access_point_password("S30_1a2b3c"), AP);

        // Not in another member, method or network.
        for elsewhere in [
            FieldContext {
                field: "passwd",
                ..AP
            },
            FieldContext {
                method: "pi_get_ap",
                ..AP
            },
            FieldContext {
                ssid: "S30_000000",
                ..AP
            },
            FieldContext { ssid: "", ..AP },
        ] {
            assert_eq!(
                client.open(&token, &elsewhere),
                Err(Rpc1Error::Authentication),
                "{elsewhere:?}"
            );
        }
        // None of those used it up.
        assert_eq!(client.open(&token, &AP).unwrap(), "correct horse");
        // Once.
        assert_eq!(client.open(&token, &AP), Err(Rpc1Error::Replay));

        // And the other way, for the passwords a client sends.
        let key = FieldContext {
            method: "pi_set_ap",
            field: "key",
            ssid: "S30_1a2b3c",
        };
        let token = client.seal("new password", &key).unwrap();
        assert_eq!(device.open(&token, &key).unwrap(), "new password");
        // An end does not read what it sealed itself.
        let own = client.seal("x", &key).unwrap();
        assert!(client.open(&own, &key).is_err());
    }

    #[test]
    fn protected_strings_and_message_records_do_not_stand_in_for_each_other() {
        let (client, device) = pair();
        let (mut sealer, _, _) = client.into_parts();
        let (_, mut opener, mut device_fields) = device.into_parts();
        // The same secret, other keys: a string is not a message.
        let token = device_fields.seal("secret", &AP).unwrap();
        let as_record = format!("{PREFIX}{}", token.strip_prefix(FIELD_PREFIX).unwrap());
        let (_, mut client_opener, mut client_fields) =
            Session::from_secret(&fixed_secret(), Side::Client).into_parts();
        assert!(client_opener.open(&as_record).is_err());
        // Nor a message a string.
        let record = sealer.seal("{}").unwrap();
        let as_token = format!(
            "{FIELD_PREFIX}{}",
            record.trim_end().strip_prefix(PREFIX).unwrap()
        );
        let mut device_side = Session::from_secret(&fixed_secret(), Side::Device)
            .into_parts()
            .2;
        assert!(device_side.open(&as_token, &AP).is_err());
        // Their sequence numbers are counted apart: a string sent does not
        // use up a message's number.
        assert_eq!(opener.open(&record).unwrap(), "{}");
        assert_eq!(client_fields.open(&token, &AP).unwrap(), "secret");
    }

    #[test]
    fn a_protected_string_has_its_limits() {
        let (mut client, mut device) = fields();
        let longest = "p".repeat(MAX_FIELD_PLAINTEXT);
        let token = device.seal(&longest, &AP).unwrap();
        assert!(token.len() <= MAX_FIELD_TOKEN);
        assert_eq!(client.open(&token, &AP).unwrap(), longest);
        assert_eq!(
            device.seal(&"p".repeat(MAX_FIELD_PLAINTEXT + 1), &AP),
            Err(Rpc1Error::Field)
        );
        assert_eq!(device.seal("a\0b", &AP), Err(Rpc1Error::Field));
        let long_name = "n".repeat(MAX_CONTEXT + 1);
        assert_eq!(
            device.seal(
                "x",
                &FieldContext {
                    ssid: &long_name,
                    ..AP
                }
            ),
            Err(Rpc1Error::Field)
        );
        // The empty password is a password.
        let empty = device.seal("", &AP).unwrap();
        assert_eq!(client.open(&empty, &AP).unwrap(), "");

        for junk in ["", "enc1:", "enc1:AAAA", "password", "rpc1:AAAA"] {
            assert_eq!(
                client.open(junk, &AP),
                Err(Rpc1Error::Malformed),
                "{junk:?}"
            );
        }
        let too_long = format!("{FIELD_PREFIX}{}", "A".repeat(MAX_FIELD_TOKEN));
        assert_eq!(client.open(&too_long, &AP), Err(Rpc1Error::Malformed));
    }

    #[test]
    fn nothing_secret_is_in_the_debug_output() {
        let session = Session::from_secret(&fixed_secret(), Side::Client);
        assert_eq!(format!("{session:?}"), "Session { .. }");
        let (sealer, opener) = session.split();
        assert_eq!(format!("{sealer:?}"), "Sealer { sent: 0, .. }");
        assert_eq!(format!("{opener:?}"), "Opener { accepted: 0, .. }");
    }

    mod prop {
        use proptest::prelude::*;

        use super::*;

        fn message() -> impl Strategy<Value = String> {
            // Any text a JSON line can hold: no line breaks, no NUL.
            "[^\r\n\0]{0,200}"
        }

        proptest! {
            #[test]
            fn any_messages_round_trip_in_order(
                secret in proptest::array::uniform32(any::<u8>()),
                more in proptest::array::uniform16(any::<u8>()),
                messages in proptest::collection::vec(message(), 1..8),
            ) {
                let mut whole = [0u8; SECRET_LEN];
                whole[..32].copy_from_slice(&secret);
                whole[32..].copy_from_slice(&more);
                let (mut sealer, _) = Session::from_secret(&whole, Side::Client).split();
                let (_, mut opener) = Session::from_secret(&whole, Side::Device).split();
                let mut lines = std::collections::HashSet::new();
                for message in &messages {
                    let line = sealer.seal(message).unwrap();
                    prop_assert_eq!(&opener.open(&line).unwrap(), message);
                    // No two records are the same, even of the same message.
                    prop_assert!(lines.insert(line));
                }
            }

            #[test]
            fn a_record_with_any_bit_changed_is_refused(
                message in message(),
                position in any::<proptest::sample::Index>(),
                bit in 0u8..8,
            ) {
                let (client, device) = pair();
                let (mut sealer, _) = client.split();
                let (_, mut opener) = device.split();
                let good = sealer.seal(&message).unwrap();
                let mut record = BASE64
                    .decode(good.trim_end().strip_prefix(PREFIX).unwrap())
                    .unwrap();
                let at = position.index(record.len());
                record[at] ^= 1 << bit;
                let bad = format!("{PREFIX}{}", BASE64.encode(&record));
                prop_assert!(opener.open(&bad).is_err());
                // And the untouched one still opens.
                prop_assert_eq!(opener.open(&good).unwrap(), message);
            }

            #[test]
            fn any_line_is_opened_or_refused_without_panicking(line in ".{0,120}", tail in ".{0,120}") {
                let (_, mut opener) = Session::from_secret(&fixed_secret(), Side::Client).split();
                let _ = opener.open(&line);
                let _ = opener.open(&format!("{PREFIX}{tail}"));
            }
        }
    }
}
