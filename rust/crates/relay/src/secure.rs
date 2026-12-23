//! Endpoint security for relay-carried sessions, without I/O: a port of the
//! protected mode of `packages/relay/src/secure-channel.ts`.
//! See docs/relay-endpoint-security.md for the wire format.

use base64::Engine;
use base64::alphabet;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use serde_json::{Map, Value, json};

use crate::keypair::{DaemonKeypair, import_public_key};
use crate::noise::{NoiseHandshake, NoiseProtocolError, ReceiveCipher, SendCipher};
use crate::records::{DecodedFrame, FrameKind, decode_protected_record, encode_protected_record};

/// Close for policy refusals and for a hello that changes on an open channel.
pub const POLICY_CLOSE_CODE: u16 = 1008;
pub const PROTECTED_MODE_REQUIRED_CLOSE_REASON: &str = "protected endpoint security required";
const REHANDSHAKE_MISMATCH_CLOSE_REASON: &str = "E2EE re-handshake transcript mismatch";
/// Daemon-side close for a failed handshake or record.
pub const DAEMON_FAILURE_CLOSE_CODE: u16 = 1011;
const HANDSHAKE_FAILED_CLOSE_REASON: &str = "E2EE handshake failed";
/// Client-side close when a protected handshake fails.
pub const PROTECTED_HANDSHAKE_FAILED_CLOSE_CODE: u16 = 4002;
/// Client-side close when an inbound record fails. A browser may not send 1011.
pub const PROTECTED_RECORD_FAILED_CLOSE_CODE: u16 = 4003;

const PROTECTED_ENVELOPE_VERSION: f64 = 1.0;
const PARAMS_VERSION: u8 = 0x01;
const PARAM_FLAG_BINARY_CIPHERTEXT: u8 = 0x01;

/// Decodes what TypeScript's `base64ToArrayBuffer` accepts from a peer, except
/// characters outside the alphabet: those can't authenticate there either.
const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Why a channel failed, and the WebSocket close to send for it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ChannelError {
    pub message: String,
    pub close_code: u16,
    pub close_reason: String,
}

impl ChannelError {
    pub(crate) fn new(close_code: u16, message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            close_reason: message.clone(),
            message,
            close_code,
        }
    }

    pub(crate) fn handshake(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            close_code: DAEMON_FAILURE_CLOSE_CODE,
            close_reason: HANDSHAKE_FAILED_CLOSE_REASON.into(),
        }
    }

    fn protected_required(message: &str) -> Self {
        Self {
            message: message.into(),
            close_code: POLICY_CLOSE_CODE,
            close_reason: PROTECTED_MODE_REQUIRED_CLOSE_REASON.into(),
        }
    }
}

/// An open channel: one half seals what this side sends, the other opens what
/// it receives.
pub struct SecureChannel {
    pub sealer: Sealer,
    pub opener: Opener,
}

/// Bytes for one WebSocket message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wire {
    Text(String),
    Binary(Vec<u8>),
}

/// What an inbound WebSocket message meant.
#[derive(Debug, PartialEq, Eq)]
pub enum Inbound {
    Frame(DecodedFrame),
    /// The peer repeated its hello: send the original ready again.
    RepeatReady,
    Ignored,
}

// ---------------------------------------------------------------------------
// Daemon
// ---------------------------------------------------------------------------

/// The responder's handshake. Each channel needs its own, so each has a fresh
/// ephemeral and a recorded transcript can't be replayed to it.
pub struct DaemonHandshake<'a> {
    key: &'a DaemonKeypair,
}

impl<'a> DaemonHandshake<'a> {
    pub fn new(key: &'a DaemonKeypair) -> Self {
        Self { key }
    }

    /// Answers the client's hello. Returns the ready to send and the channel
    /// that is open once it is sent.
    pub fn accept_hello(self, hello_text: &str) -> Result<(String, SecureChannel), ChannelError> {
        let hello = parse_hello(hello_text)?;
        let message = protected_message(&hello)?;
        self.answer(hello_text, message)
            .map_err(|error| ChannelError::handshake(error.0))
    }

    fn answer(
        self,
        hello_text: &str,
        message: &str,
    ) -> Result<(String, SecureChannel), NoiseProtocolError> {
        let mut noise = NoiseHandshake::responder(self.key.secret())?;
        let selected = decode_params(&noise.read_message(&decode_base64(message)?)?)?;
        let answer = noise.write_message(&encode_params(selected))?;
        let ready_text = json!({
            "type": "e2ee_ready",
            "protected": { "v": 1, "message": STANDARD.encode(answer) },
        })
        .to_string();
        let channel = SecureChannel::new(
            noise,
            selected,
            Some(hello_text.to_owned()),
            DAEMON_FAILURE_CLOSE_CODE,
        )?;
        Ok((ready_text, channel))
    }
}

fn parse_hello(text: &str) -> Result<Map<String, Value>, ChannelError> {
    let invalid = || ChannelError::handshake("Invalid hello message");
    let Ok(Value::Object(hello)) = serde_json::from_str(text) else {
        return Err(invalid());
    };
    let has_key = hello
        .get("key")
        .and_then(Value::as_str)
        .is_some_and(|key| !key.trim().is_empty());
    if envelope_type(&hello) != Some("e2ee_hello") || !has_key || !valid_capabilities(&hello) {
        return Err(invalid());
    }
    Ok(hello)
}

/// The Noise message inside a hello's `protected` field.
fn protected_message(hello: &Map<String, Value>) -> Result<&str, ChannelError> {
    let Some(envelope) = hello.get("protected") else {
        return Err(ChannelError::protected_required(
            "client offered only legacy endpoint security",
        ));
    };
    parse_protected(envelope).map_err(|error| ChannelError::protected_required(error.0))
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// The initiator's handshake. The app uses the TypeScript one; this one lets
/// Rust code and tests reach a daemon.
pub struct ClientHandshake {
    noise: NoiseHandshake,
    hello_text: String,
}

impl ClientHandshake {
    pub fn new(daemon_public_key_b64: &str) -> anyhow::Result<Self> {
        let daemon = import_public_key(daemon_public_key_b64)?;
        let mut noise = NoiseHandshake::initiator(&daemon)?;
        let message = noise.write_message(&encode_params(Params {
            binary_ciphertext: true,
        }))?;
        // An old daemon would use `key` for the legacy mode, which this side
        // refuses, so it only has to look like a key. The public relay closes with
        // 1008 "Invalid handshake key" when the top bit, always 0 in X25519, is set.
        let mut key = rand::random::<[u8; 32]>();
        key[31] &= 0x7f;
        let hello_text = json!({
            "type": "e2ee_hello",
            "key": STANDARD.encode(key),
            "capabilities": { "binaryCiphertext": true },
            "protected": { "v": 1, "message": STANDARD.encode(message) },
        })
        .to_string();
        Ok(Self { noise, hello_text })
    }

    /// The hello to send, and to resend unchanged until a ready arrives.
    pub fn hello_text(&self) -> &str {
        &self.hello_text
    }

    pub fn accept_ready(mut self, ready_text: &str) -> Result<SecureChannel, ChannelError> {
        self.open(ready_text)
            .and_then(|params| {
                SecureChannel::new(self.noise, params, None, PROTECTED_RECORD_FAILED_CLOSE_CODE)
            })
            .map_err(|error| ChannelError::new(PROTECTED_HANDSHAKE_FAILED_CLOSE_CODE, error.0))
    }

    fn open(&mut self, ready_text: &str) -> Result<Params, NoiseProtocolError> {
        let ready = match serde_json::from_str(ready_text) {
            Ok(Value::Object(ready))
                if envelope_type(&ready) == Some("e2ee_ready") && valid_capabilities(&ready) =>
            {
                ready
            }
            _ => return Err(NoiseProtocolError("malformed ready envelope")),
        };
        let envelope = ready.get("protected").ok_or(NoiseProtocolError(
            "daemon offered only legacy endpoint security",
        ))?;
        let message = decode_base64(parse_protected(envelope)?)?;
        decode_params(&self.noise.read_message(&message)?)
    }
}

// ---------------------------------------------------------------------------
// Open channel
// ---------------------------------------------------------------------------

impl SecureChannel {
    fn new(
        noise: NoiseHandshake,
        params: Params,
        hello_text: Option<String>,
        failure_close_code: u16,
    ) -> Result<Self, NoiseProtocolError> {
        let (sender, receiver) = noise.split()?;
        Ok(Self {
            sealer: Sealer {
                cipher: Some(sender),
                binary_ciphertext: params.binary_ciphertext,
                failure_close_code,
            },
            opener: Opener {
                cipher: Some(receiver),
                hello_text,
                failure_close_code,
            },
        })
    }
}

/// Seals this side's frames. After an error it stays closed and holds no key.
pub struct Sealer {
    cipher: Option<SendCipher>,
    binary_ciphertext: bool,
    failure_close_code: u16,
}

impl Sealer {
    pub fn seal(&mut self, kind: FrameKind, frame: &[u8]) -> Result<Wire, ChannelError> {
        let sealed = match &mut self.cipher {
            Some(cipher) => encode_protected_record(kind, frame, |chunk| cipher.encrypt(chunk)),
            None => Err(NoiseProtocolError("Channel not open")),
        };
        match sealed {
            Ok(record) if self.binary_ciphertext => Ok(Wire::Binary(record)),
            Ok(record) => Ok(Wire::Text(STANDARD.encode(record))),
            Err(error) => {
                self.cipher = None;
                Err(ChannelError::new(self.failure_close_code, error.0))
            }
        }
    }
}

/// Opens the peer's messages. After an error it stays closed and holds no key.
pub struct Opener {
    cipher: Option<ReceiveCipher>,
    /// Daemon side only: the exact hello this channel answered.
    hello_text: Option<String>,
    failure_close_code: u16,
}

impl Opener {
    pub(crate) fn failure_close_code(&self) -> u16 {
        self.failure_close_code
    }

    pub fn open_text(&mut self, text: &str) -> Result<Inbound, ChannelError> {
        let result = self.try_open_text(text);
        self.closing_on_error(result)
    }

    pub fn open_binary(&mut self, record: &[u8]) -> Result<Inbound, ChannelError> {
        let result = self.open_record(record);
        self.closing_on_error(result)
    }

    fn closing_on_error(
        &mut self,
        result: Result<Inbound, ChannelError>,
    ) -> Result<Inbound, ChannelError> {
        if result.is_err() {
            self.cipher = None;
        }
        result
    }

    fn try_open_text(&mut self, text: &str) -> Result<Inbound, ChannelError> {
        if self.cipher.is_some() && text.trim().starts_with('{') {
            return self.handshake_traffic(text);
        }
        let record = decode_base64(text)
            .map_err(|error| ChannelError::new(self.failure_close_code, error.0))?;
        self.open_record(&record)
    }

    fn open_record(&mut self, record: &[u8]) -> Result<Inbound, ChannelError> {
        let decoded = match &mut self.cipher {
            Some(cipher) => decode_protected_record(record, |chunk| cipher.decrypt(chunk)),
            None => Err(NoiseProtocolError("Channel not open")),
        };
        decoded
            .map(Inbound::Frame)
            .map_err(|error| ChannelError::new(self.failure_close_code, error.0))
    }

    /// Plaintext JSON on an open channel: only a repeated handshake is legal.
    fn handshake_traffic(&self, text: &str) -> Result<Inbound, ChannelError> {
        let parsed: Option<Map<String, Value>> = serde_json::from_str(text).ok();
        match parsed.as_ref().and_then(envelope_type) {
            Some("e2ee_ready") => Ok(Inbound::Ignored),
            Some("e2ee_hello") => match &self.hello_text {
                None => Ok(Inbound::Ignored), // a client never answers hellos
                Some(hello) if hello == text => Ok(Inbound::RepeatReady),
                Some(_) => Err(ChannelError::new(
                    POLICY_CLOSE_CODE,
                    REHANDSHAKE_MISMATCH_CLOSE_REASON,
                )),
            },
            _ => Err(ChannelError::new(
                self.failure_close_code,
                "Received plaintext frame on encrypted channel",
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// Envelope parsing and parameter encoding
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Params {
    binary_ciphertext: bool,
}

fn envelope_type(envelope: &Map<String, Value>) -> Option<&str> {
    envelope.get("type").and_then(Value::as_str)
}

fn valid_capabilities(envelope: &Map<String, Value>) -> bool {
    match envelope.get("capabilities") {
        None => true,
        Some(Value::Object(capabilities)) => capabilities
            .get("binaryCiphertext")
            .is_none_or(Value::is_boolean),
        Some(_) => false,
    }
}

fn parse_protected(envelope: &Value) -> Result<&str, NoiseProtocolError> {
    let version = envelope.get("v").and_then(Value::as_f64);
    let message = envelope.get("message").and_then(Value::as_str);
    let (Some(version), Some(message)) = (version, message.filter(|text| !text.is_empty())) else {
        return Err(NoiseProtocolError("malformed protected envelope"));
    };
    if version != PROTECTED_ENVELOPE_VERSION {
        return Err(NoiseProtocolError("unsupported protected envelope version"));
    }
    Ok(message)
}

fn encode_params(params: Params) -> [u8; 2] {
    let flags = if params.binary_ciphertext {
        PARAM_FLAG_BINARY_CIPHERTEXT
    } else {
        0
    };
    [PARAMS_VERSION, flags]
}

fn decode_params(payload: &[u8]) -> Result<Params, NoiseProtocolError> {
    let &[version, flags] = payload else {
        return Err(NoiseProtocolError("invalid parameter payload"));
    };
    if version != PARAMS_VERSION {
        return Err(NoiseProtocolError("unsupported parameter version"));
    }
    if flags & !PARAM_FLAG_BINARY_CIPHERTEXT != 0 {
        return Err(NoiseProtocolError("reserved parameter flag set"));
    }
    Ok(Params {
        binary_ciphertext: flags & PARAM_FLAG_BINARY_CIPHERTEXT != 0,
    })
}

fn decode_base64(text: &str) -> Result<Vec<u8>, NoiseProtocolError> {
    let standard = text.trim().replace('-', "+").replace('_', "/");
    LENIENT
        .decode(standard)
        .map_err(|_| NoiseProtocolError("invalid base64"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;

    /// A hello whose encrypted parameters are exactly `params`.
    fn hello(key: &DaemonKeypair, params: &[u8]) -> Result<(NoiseHandshake, String)> {
        let mut noise = NoiseHandshake::initiator(&import_public_key(&key.public_key_b64())?)?;
        let message = STANDARD.encode(noise.write_message(params)?);
        let text = json!({ "type": "e2ee_hello", "key": "k", "protected": { "v": 1, "message": message } });
        Ok((noise, text.to_string()))
    }

    #[test]
    fn selects_the_offered_binary_ciphertext_flag() -> Result<()> {
        let key = DaemonKeypair::generate()?;
        for (offered, binary) in [([1, 1], true), ([1, 0], false)] {
            let (mut noise, text) = hello(&key, &offered)?;
            let (ready, mut channel) = DaemonHandshake::new(&key).accept_hello(&text)?;
            let ready: Value = serde_json::from_str(&ready)?;
            let answer = parse_protected(&ready["protected"])?;
            assert_eq!(noise.read_message(&decode_base64(answer)?)?, offered);
            let wire = channel.sealer.seal(FrameKind::Binary, b"x")?;
            assert_eq!(matches!(wire, Wire::Binary(_)), binary);
        }
        Ok(())
    }

    #[test]
    fn refuses_unknown_parameters() -> Result<()> {
        let key = DaemonKeypair::generate()?;
        for params in [
            &[][..],
            &[1],
            &[1, 1, 0],
            &[2, 1],
            &[0, 1],
            &[1, 2],
            &[1, 0x81],
        ] {
            let (_, text) = hello(&key, params)?;
            let error = DaemonHandshake::new(&key).accept_hello(&text).err();
            assert_eq!(
                error.map(|error| error.close_code),
                Some(DAEMON_FAILURE_CLOSE_CODE),
                "{params:?}"
            );
        }
        Ok(())
    }
}
