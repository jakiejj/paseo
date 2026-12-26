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

pub fn models_dir(home: &std::path::Path) -> PathBuf {
    std::env::var_os("PASEO_LOCAL_MODELS_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("models").join("local-speech"))
}

pub fn plugin(models_dir: PathBuf, worker: Option<WorkerCommand>) -> Arc<dyn Plugin> {
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .build()
        .unwrap_or_default();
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
