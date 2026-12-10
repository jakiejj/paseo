//! Built-in speech engines (port of `packages/server/src/server/speech/providers/`):
//!
//! - `openai`: speech-to-text and text-to-speech over the OpenAI audio API, or any service that
//!   speaks it (`baseUrl`), like the TS `OpenAISTT` / `OpenAITTS`.
//! - `local`: voice turn detection. TS runs Silero VAD in sherpa-onnx; this one runs the same
//!   boundary state machine over an energy detector, so it needs no native model. Local
//!   speech-to-text and text-to-speech models are not built in.

use std::sync::Arc;
use std::time::Duration;

use paseo_plugin::{Plugin, PluginInfo, SpeechEngine};

pub mod openai;
pub mod vad;

pub const ID: &str = "speech";

struct SpeechPlugin {
    engines: Vec<Arc<dyn SpeechEngine>>,
}

impl Plugin for SpeechPlugin {
    fn info(&self) -> PluginInfo {
        PluginInfo {
            id: ID.into(),
            name: "Speech".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    fn speech_engines(&self) -> Vec<Arc<dyn SpeechEngine>> {
        self.engines.clone()
    }
}

pub fn plugin() -> Arc<dyn Plugin> {
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .build()
        .unwrap_or_default();
    Arc::new(SpeechPlugin {
        engines: vec![
            Arc::new(openai::OpenAiEngine::new(http)),
            Arc::new(vad::LocalEngine),
        ],
    })
}
