use std::sync::Arc;

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::{
    CryptoError, Frame, FrameKind, KeyPair, MAX_WIRE_BYTES, NOISE_PROLOGUE, base64_length,
    decode_base64,
    noise::{MAX_MESSAGE_BYTES, NoiseHandshake, TransportKeys},
    records::{decode_protected_record, encode_protected_record, protected_record_byte_length},
};

#[derive(Clone, Copy, Debug)]
pub struct InitiatorOptions {
    pub binary_ciphertext: bool,
}

impl Default for InitiatorOptions {
    fn default() -> Self {
        Self {
            binary_ciphertext: true,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ChannelUpdate {
    pub outbound: Option<Frame>,
    pub opened: bool,
    pub message: Option<Frame>,
}

#[derive(Debug, thiserror::Error)]
#[error("{reason}")]
pub struct ChannelError {
    #[source]
    pub kind: CryptoError,
    pub close_code: u16,
    pub reason: String,
}

#[derive(Clone, Copy)]
enum Role {
    Initiator,
    Responder,
}

struct ClientHandshake {
    noise: NoiseHandshake,
    hello: String,
    offered_binary: bool,
}

enum State {
    Client(ClientHandshake),
    Server(Arc<KeyPair>),
    Open(OpenChannel),
    Closed,
}

struct Retry {
    hello: String,
    ready: String,
    pending: bool,
}

struct OpenChannel {
    keys: TransportKeys,
    binary: bool,
    retry: Option<Retry>,
}

/// Single-owner, synchronous crypto actor. Socket I/O and application credentials
/// intentionally remain outside this state machine. All fatal failures close it
/// immediately and drop/zeroize the directional and handshake secret states.
pub struct SecureChannel {
    role: Role,
    state: State,
}

impl SecureChannel {
    pub fn initiator(remote_public: [u8; 32]) -> Result<Self, CryptoError> {
        Self::initiator_with_options(remote_public, InitiatorOptions::default())
    }

    pub fn initiator_with_options(
        remote_public: [u8; 32],
        options: InitiatorOptions,
    ) -> Result<Self, CryptoError> {
        let mut noise = NoiseHandshake::initiator(remote_public, NOISE_PROLOGUE);
        let message = noise.write_message(&encode_params(options.binary_ciphertext))?;
        let hello = serialize(&HelloOut {
            message_type: "e2ee_hello",
            // The v1 envelope requires an independent outer key. Only the Noise
            // transcript authenticates the peer and negotiates framing.
            key: KeyPair::generate()?.export_public_key(),
            protected: ProtectedOut {
                v: 1,
                message: STANDARD.encode(message),
            },
        })?;
        Ok(Self {
            role: Role::Initiator,
            state: State::Client(ClientHandshake {
                noise,
                hello,
                offered_binary: options.binary_ciphertext,
            }),
        })
    }

    pub fn responder(static_key: Arc<KeyPair>) -> Self {
        Self {
            role: Role::Responder,
            state: State::Server(static_key),
        }
    }

    /// Exact initial hello text, also used for every one-second retry. None after
    /// opening or closing, so an old timer cannot restart a completed handshake.
    pub fn hello(&self) -> Option<&str> {
        match &self.state {
            State::Client(state) => Some(&state.hello),
            _ => None,
        }
    }

    pub fn is_open(&self) -> bool {
        matches!(self.state, State::Open(_))
    }
    pub fn is_closed(&self) -> bool {
        matches!(self.state, State::Closed)
    }

    /// Call after successfully sending an outbound plaintext ready. Identical
    /// hello retries arriving while that retry's send is pending are coalesced.
    /// A failed socket send must call close(), never this method and a replay.
    pub fn acknowledge_ready(&mut self) {
        if let State::Open(open) = &mut self.state
            && let Some(retry) = &mut open.retry
        {
            retry.pending = false;
        }
    }

    pub fn close(&mut self) {
        self.state = State::Closed;
    }

    pub fn receive(&mut self, frame: Frame) -> Result<ChannelUpdate, ChannelError> {
        let handshaking = matches!(self.state, State::Client(_) | State::Server(_));
        let result = if frame.as_bytes().len() > MAX_WIRE_BYTES {
            Err(CryptoError::WireLimit)
        } else {
            let state = std::mem::replace(&mut self.state, State::Closed);
            process(state, frame)
        };
        match result {
            Ok((state, update)) => {
                self.state = state;
                Ok(update)
            }
            Err(error) => {
                self.close();
                Err(channel_error(self.role, handshaking, error))
            }
        }
    }

    /// Protects one complete application frame, reserving all counters before
    /// returning. Do not retry an encode/send after ambiguous socket acceptance.
    pub fn encode(&mut self, frame: Frame) -> Result<Frame, ChannelError> {
        let handshaking = matches!(self.state, State::Client(_) | State::Server(_));
        let result = self.encode_inner(frame);
        result.map_err(|error| {
            // Calling encode before open is an API misuse, not a peer handshake
            // failure; leave the pending handshake intact for the caller's queue.
            if error != CryptoError::NotOpen {
                self.close();
            }
            channel_error(self.role, handshaking, error)
        })
    }

    fn encode_inner(&mut self, frame: Frame) -> Result<Frame, CryptoError> {
        if !self.is_open() {
            return Err(CryptoError::NotOpen);
        }
        if self.outbound_wire_byte_length(&frame)? > MAX_WIRE_BYTES {
            return Err(CryptoError::WireLimit);
        }
        let kind = frame.kind();
        let plaintext = Zeroizing::new(frame.into_bytes());
        let State::Open(open) = &mut self.state else {
            return Err(CryptoError::NotOpen);
        };
        let wire = encode_protected_record(kind, &plaintext, &mut open.keys.send)?;
        Ok(if open.binary && kind == FrameKind::Binary {
            Frame::Binary(wire)
        } else {
            Frame::Text(STANDARD.encode(wire))
        })
    }

    pub fn outbound_wire_byte_length(&self, frame: &Frame) -> Result<usize, CryptoError> {
        if self.is_closed() {
            return Err(CryptoError::Closed);
        }
        let bytes = protected_record_byte_length(frame.as_bytes().len())?;
        if matches!(&self.state, State::Open(open) if open.binary)
            && frame.kind() == FrameKind::Binary
        {
            Ok(bytes)
        } else {
            base64_length(bytes)
        }
    }
}

impl Drop for SecureChannel {
    fn drop(&mut self) {
        self.close();
    }
}

fn channel_error(role: Role, handshaking: bool, kind: CryptoError) -> ChannelError {
    let close_code = match (&kind, role, handshaking) {
        (CryptoError::TranscriptMismatch, _, _) => 1008,
        (CryptoError::ProtectedRequired, Role::Responder, true) => 1008,
        (_, Role::Initiator, true) => 4002,
        (_, Role::Initiator, false) => 4003,
        _ => 1011,
    };
    let reason =
        if matches!(role, Role::Responder) && handshaking && kind != CryptoError::ProtectedRequired
        {
            "E2EE handshake failed".to_owned()
        } else if matches!(role, Role::Initiator)
            && handshaking
            && kind == CryptoError::ProtectedRequired
        {
            "daemon offered only legacy endpoint security".to_owned()
        } else {
            kind.to_string()
        };
    ChannelError {
        kind,
        close_code,
        reason,
    }
}

fn process(state: State, frame: Frame) -> Result<(State, ChannelUpdate), CryptoError> {
    match state {
        State::Client(mut pending) => {
            let Frame::Text(text) = frame else {
                return Ok((State::Client(pending), ChannelUpdate::default()));
            };
            // Unrelated traffic is ignored while waiting; a recognizable ready
            // with malformed fields is fatal and can never select legacy later.
            if envelope_type(&text).as_deref() != Some("e2ee_ready") {
                return Ok((State::Client(pending), ChannelUpdate::default()));
            }
            let ready: ReadyIn = serde_json::from_str(&text)
                .map_err(|_| CryptoError::Handshake("malformed ready envelope"))?;
            let message = protected_message(ready.protected)?;
            let payload = Zeroizing::new(pending.noise.read_message(&message)?);
            let binary = decode_params(&payload)?;
            if binary && !pending.offered_binary {
                return Err(CryptoError::Handshake(
                    "daemon selected an unoffered parameter",
                ));
            }
            let open = OpenChannel {
                keys: pending.noise.split()?,
                binary,
                retry: None,
            };
            Ok((
                State::Open(open),
                ChannelUpdate {
                    opened: true,
                    ..Default::default()
                },
            ))
        }
        State::Server(static_key) => {
            let Frame::Text(text) = frame else {
                return Err(CryptoError::Handshake(
                    "Invalid hello message (binary frame)",
                ));
            };
            let hello: HelloIn = serde_json::from_str(&text)
                .map_err(|_| CryptoError::Handshake("malformed hello envelope"))?;
            if hello.message_type != "e2ee_hello" || hello.key.trim().is_empty() {
                return Err(CryptoError::Handshake("malformed hello envelope"));
            }
            let message = protected_message(hello.protected)?;
            let mut noise = NoiseHandshake::responder(static_key, NOISE_PROLOGUE);
            let payload = Zeroizing::new(noise.read_message(&message)?);
            let binary = decode_params(&payload)?;
            let reply = noise.write_message(&encode_params(binary))?;
            let ready = serialize(&ReadyOut {
                message_type: "e2ee_ready",
                protected: ProtectedOut {
                    v: 1,
                    message: STANDARD.encode(reply),
                },
            })?;
            let open = OpenChannel {
                keys: noise.split()?,
                binary,
                retry: Some(Retry {
                    hello: text,
                    ready: ready.clone(),
                    pending: false,
                }),
            };
            Ok((
                State::Open(open),
                ChannelUpdate {
                    outbound: Some(Frame::Text(ready)),
                    opened: true,
                    message: None,
                },
            ))
        }
        State::Open(mut open) => {
            if let Frame::Text(text) = &frame
                && text.trim_start().starts_with('{')
            {
                let outbound = handle_plaintext(&mut open, text)?;
                return Ok((
                    State::Open(open),
                    ChannelUpdate {
                        outbound,
                        ..Default::default()
                    },
                ));
            }
            let wire = match frame {
                Frame::Text(text) => decode_base64(&text, MAX_WIRE_BYTES)?,
                Frame::Binary(bytes) => bytes,
            };
            let decoded = decode_protected_record(wire, &mut open.keys.receive)?;
            let plaintext = Frame::from_parts(decoded.kind, decoded.data)?;
            Ok((
                State::Open(open),
                ChannelUpdate {
                    message: Some(plaintext),
                    ..Default::default()
                },
            ))
        }
        State::Closed => Err(CryptoError::Closed),
    }
}

fn handle_plaintext(open: &mut OpenChannel, text: &str) -> Result<Option<Frame>, CryptoError> {
    match envelope_type(text).as_deref() {
        Some("e2ee_ready") => Ok(None), // Never recreate keys or reset counters.
        Some("e2ee_hello") => {
            let Some(retry) = &mut open.retry else {
                return Ok(None);
            };
            if text != retry.hello {
                return Err(CryptoError::TranscriptMismatch);
            }
            if retry.pending {
                return Ok(None);
            }
            retry.pending = true;
            Ok(Some(Frame::Text(retry.ready.clone())))
        }
        _ => Err(CryptoError::Plaintext),
    }
}

fn encode_params(binary: bool) -> [u8; 2] {
    [1, u8::from(binary)]
}

fn decode_params(payload: &[u8]) -> Result<bool, CryptoError> {
    if payload.len() != 2 {
        return Err(CryptoError::Handshake("invalid parameter payload"));
    }
    if payload[0] != 1 {
        return Err(CryptoError::Handshake("unsupported parameter version"));
    }
    if payload[1] & !1 != 0 {
        return Err(CryptoError::Handshake("reserved parameter flag set"));
    }
    Ok(payload[1] & 1 != 0)
}

fn protected_message(envelope: Option<ProtectedIn>) -> Result<Vec<u8>, CryptoError> {
    let envelope = envelope.ok_or(CryptoError::ProtectedRequired)?;
    if envelope.v != 1.0 {
        return Err(CryptoError::Handshake(
            "unsupported protected envelope version",
        ));
    }
    if envelope.message.is_empty() {
        return Err(CryptoError::Handshake("malformed protected envelope"));
    }
    decode_base64(&envelope.message, MAX_MESSAGE_BYTES)
}

fn serialize(value: &impl Serialize) -> Result<String, CryptoError> {
    serde_json::to_string(value)
        .map_err(|_| CryptoError::Handshake("cannot encode handshake envelope"))
}

fn envelope_type(text: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct TypeOnly {
        #[serde(rename = "type")]
        kind: String,
    }
    serde_json::from_str::<TypeOnly>(text)
        .ok()
        .map(|value| value.kind)
}

#[derive(Deserialize)]
struct ProtectedIn {
    v: f64,
    message: String,
}

#[derive(Deserialize)]
struct HelloIn {
    #[serde(rename = "type")]
    message_type: String,
    key: String,
    protected: Option<ProtectedIn>,
}

#[derive(Deserialize)]
struct ReadyIn {
    protected: Option<ProtectedIn>,
}

#[derive(Serialize)]
struct ProtectedOut {
    v: u8,
    message: String,
}
#[derive(Serialize)]
struct HelloOut {
    #[serde(rename = "type")]
    message_type: &'static str,
    key: String,
    protected: ProtectedOut,
}
#[derive(Serialize)]
struct ReadyOut {
    #[serde(rename = "type")]
    message_type: &'static str,
    protected: ProtectedOut,
}
