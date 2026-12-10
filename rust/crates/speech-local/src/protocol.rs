//! The speech worker's stdio protocol (the TS `worker-protocol.ts`, as JSON lines): one request
//! per line on stdin, one response per line on stdout, matched by `id`. Audio is base64 PCM16LE
//! mono.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub op: Op,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Load a model ahead of its first use.
    Load {
        model: String,
        model_dir: String,
    },
    /// Transcribe one utterance at the model's rate (16 kHz).
    Transcribe {
        model: String,
        model_dir: String,
        pcm: String,
    },
    /// Synthesize text; answers PCM at the model's rate.
    Synthesize {
        model: String,
        model_dir: String,
        text: String,
        speaker_id: i32,
        speed: f32,
    },
    /// Start a Silero VAD session.
    VadCreate {
        session: String,
        vad_model: String,
    },
    /// Feed 16 kHz PCM; answers the turn boundaries it crossed.
    VadPush {
        session: String,
        pcm: String,
    },
    VadReset {
        session: String,
    },
    VadClose {
        session: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TranscribeResult {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SynthesizeResult {
    pub pcm: String,
    pub sample_rate: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VadEvent {
    SpeechStarted,
    SpeechStopped,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VadPushResult {
    pub events: Vec<VadEvent>,
}
