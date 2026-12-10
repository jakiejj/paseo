//! Built-in speech engines (port of `packages/server/src/server/speech/providers/`):
//!
//! - `local`, the default for every voice mode part as in TS: Silero turn detection and offline
//!   sherpa-onnx speech-to-text and text-to-speech, with models downloaded to the models directory
//!   (`$PASEO_LOCAL_MODELS_DIR`, else `<home>/models/local-speech`). No key, nothing paid.
//! - `openai`: speech-to-text and text-to-speech over the OpenAI audio API, or any service that
//!   speaks it (`baseUrl`), like the TS `OpenAISTT` / `OpenAITTS`.
//! - `groq`: speech-to-text with Whisper and text-to-speech with the Orpheus voices, on the
//!   host's Groq key (not in TS).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use paseo_plugin::{Plugin, PluginInfo, SpeechEngine};
use paseo_speech_local::{LocalSpeech, ModelLibrary, WorkerCommand};

pub mod groq;
pub mod local;
pub mod openai;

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

/// The models directory: `$PASEO_LOCAL_MODELS_DIR`, else `<home>/models/local-speech`.
pub fn models_dir(home: &std::path::Path) -> PathBuf {
    std::env::var_os("PASEO_LOCAL_MODELS_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("models").join("local-speech"))
}

/// The speech plugin with its models in `models_dir`, running models with `worker` (default:
/// [`WorkerCommand::from_env`]).
pub fn plugin(models_dir: PathBuf, worker: Option<WorkerCommand>) -> Arc<dyn Plugin> {
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .build()
        .unwrap_or_default();
    // Model archives are hundreds of MB: no overall timeout, only on connecting.
    let downloads = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .build()
        .unwrap_or_default();
    let mut engines: Vec<Arc<dyn SpeechEngine>> = vec![
        Arc::new(openai::OpenAiEngine::new(http.clone())),
        Arc::new(groq::GroqEngine::new(http)),
    ];
    match worker.or_else(WorkerCommand::from_env) {
        Some(worker) => {
            let library = ModelLibrary::new(models_dir, downloads);
            engines.push(Arc::new(local::LocalEngine::new(LocalSpeech::new(
                library, worker,
            ))));
        }
        None => tracing::warn!("local speech is unavailable: this executable's path is unknown"),
    }
    Arc::new(SpeechPlugin { engines })
}
