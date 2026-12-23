//! `Noise_NK_25519_ChaChaPoly_SHA256` over `snow`, with the behavior of
//! `packages/relay/src/noise/`: low-order keys are refused, each direction has
//! its own counter, and a counter never wraps.

use std::sync::Arc;

use snow::params::{CipherChoice, DHChoice, HashChoice, NoiseParams};
use snow::resolvers::{CryptoResolver, DefaultResolver};
use snow::types::{Cipher, Dh, Hash, Random};
use snow::{Builder, HandshakeState, StatelessTransportState};

pub const NOISE_TAG_BYTES: usize = 16;
pub const NOISE_MAX_MESSAGE_BYTES: usize = 65535;
pub const KEY_BYTES: usize = 32;

const NOISE_NK_PROTOCOL_NAME: &str = "Noise_NK_25519_ChaChaPoly_SHA256";
const NOISE_PROLOGUE: &[u8] = b"paseo-relay-e2ee/1";

/// A Noise or record framing violation. The channel it happened on must close.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct NoiseProtocolError(pub &'static str);

impl From<snow::Error> for NoiseProtocolError {
    fn from(error: snow::Error) -> Self {
        use snow::error::StateProblem;
        Self(match error {
            snow::Error::Dh => "invalid DH public key",
            snow::Error::Decrypt => "authentication failed",
            snow::Error::Input => "handshake message truncated",
            snow::Error::State(StateProblem::Exhausted) => "nonce exhausted",
            snow::Error::State(StateProblem::HandshakeNotFinished) => "handshake incomplete",
            snow::Error::State(StateProblem::HandshakeAlreadyFinished) => "handshake complete",
            snow::Error::State(_) => "handshake message out of turn",
            _ => "noise setup failed",
        })
    }
}

/// The X25519 public key of `secret`.
pub(crate) fn public_key(secret: &[u8; KEY_BYTES]) -> Result<[u8; KEY_BYTES], NoiseProtocolError> {
    let mut dh = DefaultResolver
        .resolve_dh(&DHChoice::Curve25519)
        .ok_or(NoiseProtocolError("X25519 unavailable"))?;
    dh.set(secret);
    dh.pubkey()
        .try_into()
        .map_err(|_| NoiseProtocolError("X25519 unavailable"))
}

enum Role<'a> {
    Initiator { remote_static: &'a [u8; KEY_BYTES] },
    Responder { local_secret: &'a [u8; KEY_BYTES] },
}

/// One side of the two-message NK handshake.
pub struct NoiseHandshake(HandshakeState);

impl NoiseHandshake {
    /// The client side. `remote_static` is the daemon key from pairing.
    pub fn initiator(remote_static: &[u8; KEY_BYTES]) -> Result<Self, NoiseProtocolError> {
        Self::build(Role::Initiator { remote_static }, NOISE_PROLOGUE, None)
    }

    /// The daemon side.
    pub fn responder(local_secret: &[u8; KEY_BYTES]) -> Result<Self, NoiseProtocolError> {
        Self::build(Role::Responder { local_secret }, NOISE_PROLOGUE, None)
    }

    /// `ephemeral` is for the vector tests; `None` draws a fresh one.
    fn build(
        role: Role<'_>,
        prologue: &[u8],
        ephemeral: Option<&[u8; KEY_BYTES]>,
    ) -> Result<Self, NoiseProtocolError> {
        let params: NoiseParams = NOISE_NK_PROTOCOL_NAME.parse()?;
        let mut builder =
            Builder::with_resolver(params, Box::new(StrictResolver)).prologue(prologue)?;
        if let Some(ephemeral) = ephemeral {
            builder = builder.fixed_ephemeral_key_for_testing_only(ephemeral);
        }
        Ok(Self(match role {
            Role::Initiator { remote_static } => builder
                .remote_public_key(remote_static)?
                .build_initiator()?,
            Role::Responder { local_secret } => {
                builder.local_private_key(local_secret)?.build_responder()?
            }
        }))
    }

    /// Builds the handshake message this side is due to write.
    pub fn write_message(&mut self, payload: &[u8]) -> Result<Vec<u8>, NoiseProtocolError> {
        let mut message = vec![0; KEY_BYTES + payload.len() + NOISE_TAG_BYTES];
        let written = self.0.write_message(payload, &mut message)?;
        message.truncate(written);
        Ok(message)
    }

    /// Consumes the handshake message this side is due to read; returns its payload.
    pub fn read_message(&mut self, message: &[u8]) -> Result<Vec<u8>, NoiseProtocolError> {
        if message.len() > NOISE_MAX_MESSAGE_BYTES {
            return Err(NoiseProtocolError("handshake message too large"));
        }
        let mut payload = vec![0; message.len()];
        let read = self.0.read_message(message, &mut payload)?;
        payload.truncate(read);
        Ok(payload)
    }

    /// Derives the transport keys, oriented for this side.
    pub fn split(self) -> Result<(SendCipher, ReceiveCipher), NoiseProtocolError> {
        let state = Arc::new(self.0.into_stateless_transport_mode()?);
        let sender = SendCipher {
            state: state.clone(),
            nonce: 0,
        };
        Ok((sender, ReceiveCipher { state, nonce: 0 }))
    }
}

/// Encrypts this side's transport messages in order.
pub struct SendCipher {
    state: Arc<StatelessTransportState>,
    nonce: u64,
}

impl SendCipher {
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, NoiseProtocolError> {
        let nonce = self.nonce;
        // 2^64-1 is reserved, so a counter that reaches it stays there.
        self.nonce = nonce
            .checked_add(1)
            .ok_or(NoiseProtocolError("nonce exhausted"))?;
        if plaintext.len() + NOISE_TAG_BYTES > NOISE_MAX_MESSAGE_BYTES {
            return Err(NoiseProtocolError("transport message too large"));
        }
        let mut message = vec![0; plaintext.len() + NOISE_TAG_BYTES];
        self.state.write_message(nonce, plaintext, &mut message)?;
        Ok(message)
    }
}

/// Decrypts the peer's transport messages, accepting only the next one.
pub struct ReceiveCipher {
    state: Arc<StatelessTransportState>,
    nonce: u64,
}

impl ReceiveCipher {
    pub fn decrypt(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>, NoiseProtocolError> {
        let next = self
            .nonce
            .checked_add(1)
            .ok_or(NoiseProtocolError("nonce exhausted"))?;
        if ciphertext.len() < NOISE_TAG_BYTES || ciphertext.len() > NOISE_MAX_MESSAGE_BYTES {
            return Err(NoiseProtocolError("authentication failed"));
        }
        let mut plaintext = vec![0; ciphertext.len() - NOISE_TAG_BYTES];
        self.state
            .read_message(self.nonce, ciphertext, &mut plaintext)?;
        // Only a successful authentication advances the receive counter.
        self.nonce = next;
        Ok(plaintext)
    }
}

/// `snow`'s primitives, except that an all-zero X25519 result is an error.
/// `snow` accepts one, which lets a peer choose a low-order key and so a known
/// shared secret; the TypeScript implementation refuses it.
struct StrictResolver;

impl CryptoResolver for StrictResolver {
    fn resolve_rng(&self) -> Option<Box<dyn Random>> {
        DefaultResolver.resolve_rng()
    }

    fn resolve_dh(&self, choice: &DHChoice) -> Option<Box<dyn Dh>> {
        let inner = DefaultResolver.resolve_dh(choice)?;
        Some(Box::new(StrictDh(inner)))
    }

    fn resolve_hash(&self, choice: &HashChoice) -> Option<Box<dyn Hash>> {
        DefaultResolver.resolve_hash(choice)
    }

    fn resolve_cipher(&self, choice: &CipherChoice) -> Option<Box<dyn Cipher>> {
        DefaultResolver.resolve_cipher(choice)
    }
}

struct StrictDh(Box<dyn Dh>);

impl Dh for StrictDh {
    fn name(&self) -> &'static str {
        self.0.name()
    }

    fn pub_len(&self) -> usize {
        self.0.pub_len()
    }

    fn priv_len(&self) -> usize {
        self.0.priv_len()
    }

    fn set(&mut self, privkey: &[u8]) {
        self.0.set(privkey);
    }

    fn generate(&mut self, rng: &mut dyn Random) -> Result<(), snow::Error> {
        self.0.generate(rng)
    }

    fn pubkey(&self) -> &[u8] {
        self.0.pubkey()
    }

    fn privkey(&self) -> &[u8] {
        self.0.privkey()
    }

    fn dh(&self, pubkey: &[u8], out: &mut [u8]) -> Result<(), snow::Error> {
        self.0.dh(pubkey, out)?;
        let shared = &out[..self.0.dh_len()];
        if shared.iter().fold(0, |acc, byte| acc | byte) == 0 {
            return Err(snow::Error::Dh);
        }
        Ok(())
    }

    fn dh_len(&self) -> usize {
        self.0.dh_len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, Result};
    use serde_json::Value;

    const VECTORS: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../packages/relay/src/noise/fixtures/nk-25519-chachapoly-sha256.json"
    ));

    fn hex(value: &Value) -> Result<Vec<u8>> {
        let text = value.as_str().context("hex string")?;
        (0..text.len())
            .step_by(2)
            .map(|at| Ok(u8::from_str_radix(&text[at..at + 2], 16)?))
            .collect()
    }

    fn key(value: &Value) -> Result<[u8; KEY_BYTES]> {
        hex(value)?.try_into().ok().context("32 bytes")
    }

    fn pair() -> Result<((SendCipher, ReceiveCipher), (SendCipher, ReceiveCipher))> {
        let secret = [7; KEY_BYTES];
        let mut client = NoiseHandshake::initiator(&public_key(&secret)?)?;
        let mut daemon = NoiseHandshake::responder(&secret)?;
        daemon.read_message(&client.write_message(b"")?)?;
        client.read_message(&daemon.write_message(b"")?)?;
        Ok((client.split()?, daemon.split()?))
    }

    #[test]
    fn matches_the_vendored_vectors() -> Result<()> {
        let fixture: Value = serde_json::from_str(VECTORS)?;
        let vectors = fixture["vectors"].as_array().context("vectors")?;
        assert!(!vectors.is_empty());
        for vector in vectors {
            assert_eq!(vector["name"], NOISE_NK_PROTOCOL_NAME);
            let secret = key(&vector["resp_static"])?;
            let public = key(&vector["init_remote_static"])?;
            assert_eq!(public_key(&secret)?, public);
            let mut client = NoiseHandshake::build(
                Role::Initiator {
                    remote_static: &public,
                },
                &hex(&vector["init_prologue"])?,
                Some(&key(&vector["init_ephemeral"])?),
            )?;
            let mut daemon = NoiseHandshake::build(
                Role::Responder {
                    local_secret: &secret,
                },
                &hex(&vector["resp_prologue"])?,
                Some(&key(&vector["resp_ephemeral"])?),
            )?;
            let messages = vector["messages"].as_array().context("messages")?;
            let (handshake, transport) = messages.split_at(2);

            let first = client.write_message(&hex(&handshake[0]["payload"])?)?;
            assert_eq!(first, hex(&handshake[0]["ciphertext"])?);
            assert_eq!(daemon.read_message(&first)?, hex(&handshake[0]["payload"])?);
            let second = daemon.write_message(&hex(&handshake[1]["payload"])?)?;
            assert_eq!(second, hex(&handshake[1]["ciphertext"])?);
            assert_eq!(
                client.read_message(&second)?,
                hex(&handshake[1]["payload"])?
            );
            if let Some(hash) = vector.get("handshake_hash") {
                assert_eq!(client.0.get_handshake_hash(), hex(hash)?);
                assert_eq!(daemon.0.get_handshake_hash(), hex(hash)?);
            }

            let (mut client, mut daemon) = (client.split()?, daemon.split()?);
            assert!(!transport.is_empty());
            for (index, message) in transport.iter().enumerate() {
                let (sender, receiver) = if index % 2 == 0 {
                    (&mut client.0, &mut daemon.1)
                } else {
                    (&mut daemon.0, &mut client.1)
                };
                let ciphertext = sender.encrypt(&hex(&message["payload"])?)?;
                assert_eq!(ciphertext, hex(&message["ciphertext"])?);
                assert_eq!(receiver.decrypt(&ciphertext)?, hex(&message["payload"])?);
            }
        }
        Ok(())
    }

    #[test]
    fn rejects_a_replayed_reflected_or_out_of_order_message() -> Result<()> {
        let (mut client, mut daemon) = pair()?;
        let first = client.0.encrypt(&[1])?;
        let second = client.0.encrypt(&[2])?;
        let third = client.0.encrypt(&[3])?;
        assert_eq!(daemon.1.decrypt(&first)?, [1]);
        assert!(daemon.1.decrypt(&first).is_err());
        assert!(client.1.decrypt(&second).is_err());
        assert!(daemon.1.decrypt(&third).is_err());
        // A failed attempt does not advance the counter.
        assert_eq!(daemon.1.decrypt(&second)?, [2]);
        assert_eq!(daemon.1.decrypt(&third)?, [3]);
        Ok(())
    }

    #[test]
    fn stops_at_the_last_nonce_in_both_directions() -> Result<()> {
        let (mut client, mut daemon) = pair()?;
        client.0.nonce = u64::MAX - 1;
        daemon.1.nonce = u64::MAX - 1;
        let last = client.0.encrypt(&[1, 2, 3])?;
        for _ in 0..2 {
            assert_eq!(
                client.0.encrypt(&[4]),
                Err(NoiseProtocolError("nonce exhausted"))
            );
        }
        let mut tampered = last.clone();
        tampered[0] ^= 1;
        assert_eq!(
            daemon.1.decrypt(&tampered),
            Err(NoiseProtocolError("authentication failed"))
        );
        assert_eq!(daemon.1.decrypt(&last)?, [1, 2, 3]);
        for _ in 0..2 {
            assert_eq!(
                daemon.1.decrypt(&last),
                Err(NoiseProtocolError("nonce exhausted"))
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_low_order_and_wrong_keys() -> Result<()> {
        let secret = [7; KEY_BYTES];
        // u = 0 and u = 1 both have small order.
        for low_order in [0, 1] {
            let mut message = [0; KEY_BYTES + NOISE_TAG_BYTES];
            message[0] = low_order;
            assert_eq!(
                NoiseHandshake::responder(&secret)?.read_message(&message),
                Err(NoiseProtocolError("invalid DH public key"))
            );
        }
        let mut client = NoiseHandshake::initiator(&public_key(&[8; KEY_BYTES])?)?;
        let message = client.write_message(b"")?;
        assert_eq!(
            NoiseHandshake::responder(&secret)?.read_message(&message),
            Err(NoiseProtocolError("authentication failed"))
        );
        Ok(())
    }
}
