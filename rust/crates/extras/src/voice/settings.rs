//! Speech settings and readiness: the TS `speech-settings.ts`, `speech-config-resolver.ts` and
//! `speech-runtime.ts` readiness rules, over the same `features.voiceMode` tree and environment
//! variables. The tree is kept in `kv` (`speech.settings`), API keys in the secret store.
//!
//! Dictation stays the Groq path configured in config.toml `[dictation]` (spec 7.1); the settings
//! report it read-only.
//!
//! Every voice mode part defaults to the `local` engine, as in TS. An engine that runs downloaded
//! models names the model each part needs ([`SpeechEngine::model_for`]); while voice mode is on,
//! missing ones download in the background and readiness reports them (`speech-runtime.ts`).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use paseo_core::secrets::SecretStore;
use paseo_core::{ApiError, ApiResult, internal};
use paseo_plugin::{
    SpeechEngine, SpeechModels, SpeechPart, SpeechSite, SpeechToText, TextToSpeech, TurnDetector,
};
use serde_json::{Map, Value, json};

const SETTINGS_KEY: &str = "speech.settings";
/// Voice mode is opt-in, as in TS (`VOICE_MODE_ENABLED_BY_DEFAULT`).
const VOICE_MODE_ENABLED_BY_DEFAULT: bool = false;
/// Every site defaults to the `local` engine (sherpa-onnx models, no key), as in TS.
const DEFAULT_TURN_PROVIDER: &str = "local";
const DEFAULT_STT_PROVIDER: &str = "local";
const DEFAULT_TTS_PROVIDER: &str = "local";
const DEFAULT_LANGUAGE: &str = "en";
const DICTATION_SOURCE: &str = "config.toml [dictation]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Stt,
    Tts,
}

impl Kind {
    fn key(self) -> &'static str {
        match self {
            Kind::Stt => "stt",
            Kind::Tts => "tts",
        }
    }
    fn default_provider(self) -> &'static str {
        match self {
            Kind::Stt => DEFAULT_STT_PROVIDER,
            Kind::Tts => DEFAULT_TTS_PROVIDER,
        }
    }
    fn secret(self) -> &'static str {
        match self {
            Kind::Stt => "speech.voice_mode.stt.api_key",
            Kind::Tts => "speech.voice_mode.tts.api_key",
        }
    }
    fn env_provider(self) -> &'static str {
        match self {
            Kind::Stt => "PASEO_VOICE_STT_PROVIDER",
            Kind::Tts => "PASEO_VOICE_TTS_PROVIDER",
        }
    }
    fn part(self) -> SpeechPart {
        match self {
            Kind::Stt => SpeechPart::SpeechToText,
            Kind::Tts => SpeechPart::TextToSpeech,
        }
    }
}

/// How dictation looks from config.toml, for the read-only `features.dictation` entry.
#[derive(Debug, Clone)]
pub struct DictationInfo {
    pub model: String,
    pub url: String,
}

/// One readiness state (`SpeechReadinessState`).
#[derive(Debug, Clone, PartialEq)]
pub struct State {
    pub enabled: bool,
    pub available: bool,
    pub reason_code: &'static str,
    pub message: String,
    pub retryable: bool,
    pub missing_model_ids: Vec<String>,
}

impl State {
    fn new(enabled: bool, available: bool, reason_code: &'static str, message: &str) -> Self {
        Self {
            enabled,
            available,
            reason_code,
            message: message.into(),
            retryable: false,
            missing_model_ids: Vec::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "available": self.available,
            "reasonCode": self.reason_code,
            "message": self.message,
            "retryable": self.retryable,
            "missingModelIds": self.missing_model_ids,
        })
    }
}

/// The background download of missing models (`speech-runtime.ts`).
#[derive(Debug, Clone, Default)]
struct Download {
    in_progress: bool,
    error: Option<String>,
}

/// `SpeechReadinessSnapshot`, with the engines voice mode would run with now.
pub struct Readiness {
    pub services: Services,
    pub voice: State,
    pub dictation: State,
    pub feature: State,
    pub required: Vec<String>,
    pub missing: Vec<String>,
    download: Download,
}

impl Readiness {
    /// Why voice mode cannot start, in the TS order (`resolveVoiceFeatureUnavailableContext`).
    pub fn voice_unavailable(&self) -> Option<&State> {
        if !self.voice.enabled {
            return Some(&self.voice);
        }
        if !self.feature.available {
            return Some(&self.feature);
        }
        (!self.voice.available).then_some(&self.voice)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "generatedAt": jiff::Timestamp::now().to_string(),
            "requiredLocalModelIds": self.required,
            "missingLocalModelIds": self.missing,
            "download": {"inProgress": self.download.in_progress, "error": self.download.error},
            "realtimeVoice": self.voice.to_json(),
            "dictation": self.dictation.to_json(),
            "voiceFeature": self.feature.to_json(),
        })
    }
}

fn join_ids(ids: &[String]) -> String {
    if ids.is_empty() {
        "none".into()
    } else {
        ids.join(", ")
    }
}

/// `buildVoiceFeatureReadiness`.
fn feature_state(
    voice: &State,
    dictation: &State,
    missing: &[String],
    download: &Download,
) -> State {
    if !voice.enabled && !dictation.enabled {
        return State::new(
            false,
            false,
            "disabled",
            "Voice features are disabled in daemon config.",
        );
    }
    if missing.is_empty() {
        return State::new(true, true, "ready", "Voice features are ready.");
    }
    let ids = join_ids(missing);
    let (reason, message, retryable) = if download.in_progress {
        (
            "model_download_in_progress",
            format!(
                "Voice features are unavailable while models download in the background ({ids})."
            ),
            true,
        )
    } else if let Some(e) = &download.error {
        (
            "model_download_failed",
            format!("Voice features are unavailable: model download failed ({e})."),
            false,
        )
    } else {
        (
            "models_missing",
            format!("Voice features are unavailable: missing local models ({ids})."),
            true,
        )
    };
    State {
        enabled: true,
        available: false,
        reason_code: reason,
        message,
        retryable,
        missing_model_ids: missing.to_vec(),
    }
}

/// The engines voice mode runs with, resolved from the settings now.
#[derive(Clone, Default)]
pub struct Services {
    pub turn: Option<Arc<dyn TurnDetector>>,
    pub stt: Option<Arc<dyn SpeechToText>>,
    pub tts: Option<Arc<dyn TextToSpeech>>,
    pub language: String,
    pub enabled: bool,
}

/// Reads the host's Groq key.
pub type GroqKey = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// `groq` sites use the host's Groq key, not one of their own.
const GROQ_KEY_ERROR: &str =
    "Groq speech uses this host's Groq key; set it where the dictation key is set";

pub struct Settings {
    db: paseo_core::db::Db,
    secrets: Arc<dyn SecretStore>,
    engines: Vec<Arc<dyn SpeechEngine>>,
    env: HashMap<String, String>,
    dictation: DictationInfo,
    /// The host's Groq key (config.toml or `groq.key.set`), read when an engine is built.
    groq_key: GroqKey,
    /// The stored `features` tree, without API keys.
    stored: Mutex<Value>,
    /// Stored API keys by [`Kind::secret`].
    keys: Mutex<HashMap<&'static str, String>>,
    download: Mutex<Download>,
}

fn obj(v: Option<&Value>) -> Map<String, Value> {
    v.and_then(Value::as_object).cloned().unwrap_or_default()
}

fn flag(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "y" | "on" => Some(true),
        "0" | "false" | "no" | "n" | "off" => Some(false),
        _ => None,
    }
}

impl Settings {
    pub async fn load(
        db: paseo_core::db::Db,
        secrets: Arc<dyn SecretStore>,
        engines: Vec<Arc<dyn SpeechEngine>>,
        env: HashMap<String, String>,
        dictation: DictationInfo,
        groq_key: GroqKey,
    ) -> anyhow::Result<Self> {
        let stored = db
            .kv_get(SETTINGS_KEY)
            .await?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}));
        let mut keys = HashMap::new();
        for kind in [Kind::Stt, Kind::Tts] {
            match secrets.get(kind.secret()).await {
                Ok(Some(k)) if !k.trim().is_empty() => {
                    keys.insert(kind.secret(), k);
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("speech key {} unreadable: {e:#}", kind.secret()),
            }
        }
        Ok(Self {
            db,
            secrets,
            engines,
            env,
            dictation,
            groq_key,
            stored: Mutex::new(stored),
            keys: Mutex::new(keys),
            download: Mutex::new(Download::default()),
        })
    }

    fn env(&self, name: &str) -> Option<&str> {
        self.env
            .get(name)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
    }

    fn first_env<'a>(&'a self, names: &[&'a str]) -> Option<(&'a str, &'a str)> {
        names.iter().find_map(|n| self.env(n).map(|v| (*n, v)))
    }

    fn voice_mode(&self) -> Map<String, Value> {
        obj(paseo_core::lock(&self.stored).get("voiceMode"))
    }

    pub fn voice_enabled(&self) -> bool {
        let vm = self.voice_mode();
        self.env("PASEO_VOICE_MODE_ENABLED")
            .and_then(flag)
            .or_else(|| vm.get("enabled").and_then(Value::as_bool))
            .unwrap_or(VOICE_MODE_ENABLED_BY_DEFAULT)
    }

    fn provider(&self, kind: Kind) -> String {
        let stored = self.voice_mode();
        self.env(kind.env_provider())
            .map(|p| p.to_ascii_lowercase())
            .or_else(|| {
                obj(stored.get(kind.key()))
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| kind.default_provider().into())
    }

    fn turn_provider(&self) -> String {
        let stored = self.voice_mode();
        self.env("PASEO_VOICE_TURN_DETECTION_PROVIDER")
            .map(|p| p.to_ascii_lowercase())
            .or_else(|| {
                obj(stored.get("turnDetection"))
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| DEFAULT_TURN_PROVIDER.into())
    }

    /// The stored fields of a site when it is for `provider`.
    fn stored_site(&self, kind: Kind, provider: &str) -> Map<String, Value> {
        let site = obj(self.voice_mode().get(kind.key()));
        if site.get("provider").and_then(Value::as_str) == Some(provider) {
            site
        } else {
            Map::new()
        }
    }

    fn stored_key(&self, kind: Kind) -> Option<String> {
        paseo_core::lock(&self.keys).get(kind.secret()).cloned()
    }

    /// The site an engine is built from: stored fields with the TS environment precedence.
    pub fn site(&self, kind: Kind) -> (String, SpeechSite) {
        let provider = self.provider(kind);
        let site = self.site_for(kind, &provider);
        (provider, site)
    }

    /// The Groq endpoint: the one dictation uses, or Groq's.
    fn groq_base_url(&self) -> String {
        self.dictation
            .url
            .strip_suffix("/audio/transcriptions")
            .map_or_else(|| "https://api.groq.com/openai/v1".into(), str::to_string)
    }

    /// The site for `provider` with the stored fields, when it is the stored provider.
    fn site_for(&self, kind: Kind, provider: &str) -> SpeechSite {
        let provider = provider.to_string();
        let mut fields = self.stored_site(kind, &provider);
        let mut api_key = None;
        if provider == "openai" {
            let k = kind.key().to_ascii_uppercase();
            api_key = self.stored_key(kind).or_else(|| {
                self.first_env(&[&format!("OPENAI_{k}_API_KEY"), "OPENAI_API_KEY"])
                    .map(|(_, v)| v.to_string())
            });
            if fields.get("baseUrl").and_then(Value::as_str).is_none()
                && let Some((_, v)) =
                    self.first_env(&[&format!("OPENAI_{k}_BASE_URL"), "OPENAI_BASE_URL"])
            {
                fields.insert("baseUrl".into(), v.into());
            }
            let model_env = if kind == Kind::Stt {
                "STT_MODEL"
            } else {
                "TTS_MODEL"
            };
            if let Some(v) = self.env(model_env) {
                fields.insert("model".into(), v.into());
            }
            match kind {
                Kind::Stt => {
                    if let Some(v) = self
                        .env("STT_CONFIDENCE_THRESHOLD")
                        .and_then(|v| v.parse::<f64>().ok())
                        .filter(|v| v.is_finite())
                    {
                        fields.insert("confidenceThreshold".into(), json!(v));
                    }
                }
                Kind::Tts => {
                    if let Some(v) = self.env("TTS_VOICE") {
                        fields.insert("voice".into(), v.into());
                    }
                }
            }
        }
        if provider == "local" {
            let model_env = match kind {
                Kind::Stt => "PASEO_VOICE_LOCAL_STT_MODEL",
                Kind::Tts => "PASEO_VOICE_LOCAL_TTS_MODEL",
            };
            if let Some(v) = self.env(model_env) {
                fields.insert("model".into(), v.into());
            }
            if kind == Kind::Tts {
                for (env, field) in [
                    ("PASEO_VOICE_LOCAL_TTS_SPEAKER_ID", "speakerId"),
                    ("PASEO_VOICE_LOCAL_TTS_SPEED", "speed"),
                ] {
                    if let Some(v) = self
                        .env(env)
                        .and_then(|v| v.parse::<f64>().ok())
                        .filter(|v| v.is_finite())
                    {
                        fields.insert(field.into(), json!(v));
                    }
                }
            }
        }
        if provider == "groq" {
            api_key = (self.groq_key)();
            if fields.get("baseUrl").and_then(Value::as_str).is_none() {
                fields.insert("baseUrl".into(), self.groq_base_url().into());
            }
        }
        fields.remove("apiKey");
        SpeechSite { fields, api_key }
    }

    pub fn language(&self) -> String {
        self.first_env(&["PASEO_VOICE_LANGUAGE", "PASEO_DICTATION_LANGUAGE"])
            .map(|(_, v)| v.to_string())
            .or_else(|| {
                self.stored_site(Kind::Stt, &self.provider(Kind::Stt))
                    .get("language")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| DEFAULT_LANGUAGE.into())
    }

    fn engine(&self, id: &str) -> Option<&Arc<dyn SpeechEngine>> {
        self.engines.iter().find(|e| e.id() == id)
    }

    fn turn_site(&self) -> SpeechSite {
        SpeechSite {
            fields: obj(self.voice_mode().get("turnDetection")),
            api_key: None,
        }
    }

    /// The models the voice mode parts need from their engines, while voice mode is on
    /// (`computeRequiredLocalModelIds`).
    fn required_models(&self) -> Vec<(Arc<dyn SpeechModels>, String)> {
        if !self.voice_enabled() {
            return Vec::new();
        }
        let (stt, stt_site) = self.site(Kind::Stt);
        let (tts, tts_site) = self.site(Kind::Tts);
        let parts = [
            (
                SpeechPart::TurnDetection,
                self.turn_provider(),
                self.turn_site(),
            ),
            (SpeechPart::SpeechToText, stt, stt_site),
            (SpeechPart::TextToSpeech, tts, tts_site),
        ];
        let mut out: Vec<(Arc<dyn SpeechModels>, String)> = Vec::new();
        for (part, provider, site) in parts {
            let Some(engine) = self.engine(&provider) else {
                continue;
            };
            if let (Some(models), Some(id)) = (engine.models(), engine.model_for(part, &site))
                && !out.iter().any(|(_, have)| *have == id)
            {
                out.push((models, id));
            }
        }
        out
    }

    async fn missing_models(required: &[(Arc<dyn SpeechModels>, String)]) -> Vec<String> {
        let mut missing = Vec::new();
        for (models, id) in required {
            missing.extend(models.missing(std::slice::from_ref(id)).await);
        }
        missing
    }

    /// Download the missing models in the background, unless a download runs or the last one
    /// failed (`startBackgroundDownload`). A settings change clears the failure first.
    pub async fn fetch_missing_models(self: &Arc<Self>) {
        let required = self.required_models();
        let missing = Self::missing_models(&required).await;
        if missing.is_empty() {
            return;
        }
        {
            let mut d = paseo_core::lock(&self.download);
            if d.in_progress || d.error.is_some() {
                return;
            }
            d.in_progress = true;
        }
        tracing::info!(models = ?missing, "downloading missing local speech models");
        let me = self.clone();
        tokio::spawn(async move {
            let downloads = required
                .into_iter()
                .filter(|(_, id)| missing.contains(id))
                .map(|(models, id)| async move { models.download(&id).await });
            let result = futures::future::try_join_all(downloads).await;
            let mut d = paseo_core::lock(&me.download);
            d.in_progress = false;
            match result {
                Ok(_) => {
                    d.error = None;
                    tracing::info!("local speech models are ready");
                }
                Err(e) => {
                    tracing::warn!("local speech model download failed: {e:#}");
                    d.error = Some(format!("{e:#}"));
                }
            }
        });
    }

    /// The engines with downloadable models, and the model ids voice mode needs now.
    pub fn model_sources(&self) -> (Vec<Arc<dyn SpeechModels>>, Vec<String>) {
        let sources = self.engines.iter().filter_map(|e| e.models()).collect();
        let in_use = self
            .required_models()
            .into_iter()
            .map(|(_, id)| id)
            .collect();
        (sources, in_use)
    }

    /// Every engine's id.
    pub fn engine_ids(&self) -> Vec<String> {
        self.engines.iter().map(|e| e.id().to_string()).collect()
    }

    /// The default engine for `kind`, built from its site, for when `current` is rate limited:
    /// only when it is another engine and has its models.
    async fn fallback_engine(
        &self,
        kind: Kind,
        current: &str,
    ) -> Option<(&Arc<dyn SpeechEngine>, SpeechSite)> {
        let provider = kind.default_provider();
        if provider == current {
            return None;
        }
        let engine = self.engine(provider)?;
        let site = self.site_for(kind, provider);
        if let (Some(models), Some(id)) = (engine.models(), engine.model_for(kind.part(), &site))
            && !models.missing(&[id]).await.is_empty()
        {
            return None;
        }
        Some((engine, site))
    }

    /// The default text-to-speech engine, for when `current` is rate limited.
    pub async fn fallback_tts(&self, current: &str) -> Option<Arc<dyn TextToSpeech>> {
        let (engine, site) = self.fallback_engine(Kind::Tts, current).await?;
        log_err(engine.text_to_speech(&site), "fallback text-to-speech")
    }

    /// The default speech-to-text engine, for when `current` is rate limited.
    pub async fn fallback_stt(&self, current: &str) -> Option<Arc<dyn SpeechToText>> {
        let (engine, site) = self.fallback_engine(Kind::Stt, current).await?;
        log_err(engine.speech_to_text(&site), "fallback speech-to-text")
    }

    /// Build the voice engines from the settings now.
    pub fn services(&self) -> Services {
        let enabled = self.voice_enabled();
        if !enabled {
            return Services {
                enabled,
                language: self.language(),
                ..Services::default()
            };
        }
        let turn_site = self.turn_site();
        let turn = self
            .engine(&self.turn_provider())
            .and_then(|e| log_err(e.turn_detector(&turn_site), "turn detection"));
        let (p, site) = self.site(Kind::Stt);
        let stt = self
            .engine(&p)
            .and_then(|e| log_err(e.speech_to_text(&site), "speech-to-text"));
        let (p, site) = self.site(Kind::Tts);
        let tts = self
            .engine(&p)
            .and_then(|e| log_err(e.text_to_speech(&site), "text-to-speech"));
        Services {
            turn,
            stt,
            tts,
            language: self.language(),
            enabled,
        }
    }

    /// `realtimeVoice` readiness (`buildRealtimeVoiceReadiness`).
    pub fn voice_readiness(&self, s: &Services) -> State {
        if !s.enabled {
            return State::new(
                false,
                false,
                "disabled",
                "Voice mode is off. Turn it on in Settings > Voice.",
            );
        }
        if s.turn.is_none() {
            return State::new(
                true,
                false,
                "turn_detection_unavailable",
                "Realtime voice is unavailable: turn-detection service is not ready.",
            );
        }
        if s.stt.is_none() {
            return State::new(
                true,
                false,
                "stt_unavailable",
                "Realtime voice is unavailable: speech-to-text service is not ready.",
            );
        }
        if s.tts.is_none() {
            return State::new(
                true,
                false,
                "tts_unavailable",
                "Realtime voice is unavailable: text-to-speech service is not ready.",
            );
        }
        State::new(true, true, "ready", "Realtime voice is ready.")
    }

    /// The `SpeechReadinessSnapshot`. Dictation readiness comes from the `dictation` capability.
    pub async fn readiness(&self, dictation_available: bool) -> Readiness {
        let services = self.services();
        let voice = self.voice_readiness(&services);
        let required = self.required_models();
        let missing = Self::missing_models(&required).await;
        let download = paseo_core::lock(&self.download).clone();
        let dictation = if dictation_available {
            State::new(true, true, "ready", "Dictation is ready.")
        } else {
            State::new(
                true,
                false,
                "stt_unavailable",
                "Dictation is unavailable: speech-to-text service is not ready.",
            )
        };
        let feature = feature_state(&voice, &dictation, &missing, &download);
        Readiness {
            services,
            voice,
            dictation,
            feature,
            required: required.into_iter().map(|(_, id)| id).collect(),
            missing,
            download,
        }
    }

    /// `{features, envOverrides}` as `get_daemon_config` carries them (`readSpeechSettings`).
    pub fn read(&self, dictation_has_key: bool) -> Value {
        let mut overrides = BTreeMap::new();
        let mut record = |path: String, names: &[&str], fallback: bool| {
            if fallback {
                return;
            }
            if let Some((name, _)) = self.first_env(names) {
                overrides.insert(path, name.to_string());
            }
        };
        record(
            "features.voiceMode.enabled".into(),
            &["PASEO_VOICE_MODE_ENABLED"],
            false,
        );
        record(
            "features.voiceMode.turnDetection.provider".into(),
            &["PASEO_VOICE_TURN_DETECTION_PROVIDER"],
            false,
        );
        let vm = self.voice_mode();
        let mut voice_mode = Map::new();
        voice_mode.insert("enabled".into(), self.voice_enabled().into());
        if let Some(llm) = vm.get("llm") {
            voice_mode.insert("llm".into(), llm.clone());
        }
        if let Some(Value::Object(td)) = vm.get("turnDetection") {
            let mut td = td.clone();
            td.insert("provider".into(), self.turn_provider().into());
            voice_mode.insert("turnDetection".into(), Value::Object(td));
        }
        for kind in [Kind::Stt, Kind::Tts] {
            let provider = self.provider(kind);
            let path = format!("features.voiceMode.{}", kind.key());
            record(format!("{path}.provider"), &[kind.env_provider()], false);
            let mut site = self.stored_site(kind, &provider);
            site.remove("apiKey");
            let model_env = match (provider.as_str(), kind) {
                ("openai", Kind::Stt) => Some("STT_MODEL"),
                ("openai", Kind::Tts) => Some("TTS_MODEL"),
                ("local", Kind::Stt) => Some("PASEO_VOICE_LOCAL_STT_MODEL"),
                ("local", Kind::Tts) => Some("PASEO_VOICE_LOCAL_TTS_MODEL"),
                _ => None,
            };
            if let Some(env) = model_env {
                record(format!("{path}.model"), &[env], false);
            }
            if kind == Kind::Stt {
                record(
                    format!("{path}.language"),
                    &["PASEO_VOICE_LANGUAGE", "PASEO_DICTATION_LANGUAGE"],
                    false,
                );
            }
            if provider == "openai" {
                let k = kind.key().to_ascii_uppercase();
                let has_key = self.stored_key(kind).is_some();
                record(
                    format!("{path}.apiKey"),
                    &[&format!("OPENAI_{k}_API_KEY"), "OPENAI_API_KEY"],
                    has_key,
                );
                record(
                    format!("{path}.baseUrl"),
                    &[&format!("OPENAI_{k}_BASE_URL"), "OPENAI_BASE_URL"],
                    site.contains_key("baseUrl"),
                );
                match kind {
                    Kind::Stt => record(
                        format!("{path}.confidenceThreshold"),
                        &["STT_CONFIDENCE_THRESHOLD"],
                        false,
                    ),
                    Kind::Tts => record(format!("{path}.voice"), &["TTS_VOICE"], false),
                }
                site.insert("hasApiKey".into(), has_key.into());
            } else if provider == "groq" {
                site.insert("hasApiKey".into(), (self.groq_key)().is_some().into());
            } else if provider == "local" && kind == Kind::Tts {
                record(
                    format!("{path}.speakerId"),
                    &["PASEO_VOICE_LOCAL_TTS_SPEAKER_ID"],
                    false,
                );
                record(
                    format!("{path}.speed"),
                    &["PASEO_VOICE_LOCAL_TTS_SPEED"],
                    false,
                );
            }
            site.insert("provider".into(), provider.into());
            voice_mode.insert(kind.key().into(), Value::Object(site));
        }
        for field in ["enabled", "stt.provider", "stt.model"] {
            overrides.insert(
                format!("features.dictation.{field}"),
                DICTATION_SOURCE.into(),
            );
        }
        let base_url = self
            .dictation
            .url
            .trim_end_matches("/audio/transcriptions")
            .to_string();
        json!({
            "features": {
                "dictation": {
                    "enabled": true,
                    "stt": {
                        "provider": "openai",
                        "model": self.dictation.model,
                        "baseUrl": base_url,
                        "hasApiKey": dictation_has_key,
                    },
                },
                "voiceMode": voice_mode,
            },
            "envOverrides": overrides,
        })
    }

    /// Apply a `SpeechSettingsPatch` (`mergeSpeechSettingsPatch`).
    pub async fn patch(&self, patch: &Value) -> ApiResult<()> {
        let patch = patch
            .as_object()
            .ok_or_else(|| ApiError::bad_request("speech settings patch must be an object"))?;
        if patch.get("dictation").is_some_and(|d| !d.is_null()) {
            return Err(ApiError::bad_request(
                "Dictation on this host is set in config.toml [dictation]",
            ));
        }
        let Some(vm_patch) = patch.get("voiceMode").filter(|v| !v.is_null()) else {
            return Ok(());
        };
        let vm_patch = vm_patch
            .as_object()
            .ok_or_else(|| ApiError::bad_request("voiceMode must be an object"))?;
        let mut vm = self.voice_mode();
        let mut key_changes: Vec<(Kind, Option<String>)> = Vec::new();
        for (field, value) in vm_patch {
            match field.as_str() {
                "stt" | "tts" => {
                    let kind = if field == "stt" { Kind::Stt } else { Kind::Tts };
                    let p = value.as_object().ok_or_else(|| {
                        ApiError::bad_request(format!("{field} must be an object"))
                    })?;
                    let (site, key) = merge_site(obj(vm.get(field.as_str())), p, kind)?;
                    if site.get("provider").and_then(Value::as_str) == Some("groq")
                        && p.get("apiKey").is_some_and(|k| !k.is_null())
                    {
                        return Err(ApiError::bad_request(GROQ_KEY_ERROR));
                    }
                    if let Some(k) = key {
                        key_changes.push((kind, k));
                    }
                    vm.insert(field.clone(), Value::Object(site));
                }
                "llm" | "turnDetection" => {
                    let p = value.as_object().ok_or_else(|| {
                        ApiError::bad_request(format!("{field} must be an object"))
                    })?;
                    let merged = merge_fields(obj(vm.get(field.as_str())), p);
                    vm.insert(field.clone(), Value::Object(merged));
                }
                "enabled" => match value {
                    Value::Null => {
                        vm.remove("enabled");
                    }
                    Value::Bool(b) => {
                        vm.insert("enabled".into(), (*b).into());
                    }
                    _ => return Err(ApiError::bad_request("voiceMode.enabled must be a boolean")),
                },
                other => {
                    let merged = merge_fields(
                        vm.clone(),
                        &Map::from_iter([(other.to_string(), value.clone())]),
                    );
                    vm = merged;
                }
            }
        }
        for kind in [Kind::Stt, Kind::Tts] {
            self.check_model(kind, &obj(vm.get(kind.key())))?;
        }
        for (kind, key) in &key_changes {
            match key {
                Some(k) => self.secrets.set(kind.secret(), k).await,
                None => self.secrets.delete(kind.secret()).await,
            }
            .map_err(internal)?;
        }
        let next = {
            let mut stored = paseo_core::lock(&self.stored);
            let mut next = stored.as_object().cloned().unwrap_or_default();
            next.insert("voiceMode".into(), Value::Object(vm));
            *stored = Value::Object(next);
            stored.clone()
        };
        {
            let mut keys = paseo_core::lock(&self.keys);
            for (kind, key) in key_changes {
                match key {
                    Some(k) => keys.insert(kind.secret(), k),
                    None => keys.remove(kind.secret()),
                };
            }
        }
        self.db
            .kv_set(SETTINGS_KEY, next.to_string())
            .await
            .map_err(internal)?;
        // A failure for the previous selection must not block downloading the new one.
        paseo_core::lock(&self.download).error = None;
        Ok(())
    }

    /// A site's `model` must be one its engine runs, when the engine runs downloaded models.
    fn check_model(&self, kind: Kind, site: &Map<String, Value>) -> ApiResult<()> {
        let provider = site
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or(kind.default_provider());
        let Some(model) = site.get("model").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(models) = self.engine(provider).and_then(|e| e.models()) else {
            return Ok(());
        };
        if models.knows(kind.part(), model) {
            return Ok(());
        }
        let what = match kind {
            Kind::Stt => "speech-to-text",
            Kind::Tts => "voice",
        };
        Err(ApiError::bad_request(format!(
            "Unknown local {what} model: {model}"
        )))
    }
}

fn log_err<T>(r: anyhow::Result<Option<T>>, what: &str) -> Option<T> {
    r.unwrap_or_else(|e| {
        tracing::warn!("speech {what} engine failed to start: {e:#}");
        None
    })
}

/// `mergeFields`: `null` or a blank string deletes, strings are trimmed, absent keys stay.
fn merge_fields(mut current: Map<String, Value>, patch: &Map<String, Value>) -> Map<String, Value> {
    for (k, v) in patch {
        match v {
            Value::Null => {
                current.remove(k);
            }
            Value::String(s) if s.trim().is_empty() => {
                current.remove(k);
            }
            Value::String(s) => {
                current.insert(k.clone(), s.trim().into());
            }
            other => {
                current.insert(k.clone(), other.clone());
            }
        }
    }
    current
}

/// `mergeSite`: a new provider starts the site over. The API key goes to the secret store, never
/// into the tree: the second value is `Some(Some(key))` to store, `Some(None)` to delete.
type KeyChange = Option<Option<String>>;

fn merge_site(
    current: Map<String, Value>,
    patch: &Map<String, Value>,
    kind: Kind,
) -> ApiResult<(Map<String, Value>, KeyChange)> {
    let current_provider = current
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or(kind.default_provider())
        .to_string();
    let provider_changed = match patch.get("provider") {
        Some(Value::String(p)) => p.trim() != current_provider,
        Some(Value::Null) => true,
        _ => false,
    };
    let mut fields = patch.clone();
    let key = match fields.remove("apiKey") {
        Some(Value::String(k)) if !k.trim().is_empty() => Some(Some(k.trim().to_string())),
        Some(Value::String(_) | Value::Null) => Some(None),
        Some(_) => return Err(ApiError::bad_request("apiKey must be a string")),
        None => provider_changed.then_some(None),
    };
    let base = if provider_changed {
        Map::new()
    } else {
        current
    };
    let mut next = merge_fields(base, &fields);
    if !next.contains_key("provider") {
        next.insert("provider".into(), kind.default_provider().into());
    }
    Ok((next, key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_fields_deletes_on_null_and_blank() {
        let cur = Map::from_iter([("a".to_string(), json!("x")), ("b".to_string(), json!("y"))]);
        let patch = Map::from_iter([
            ("a".to_string(), Value::Null),
            ("b".to_string(), json!("  ")),
            ("c".to_string(), json!(" z ")),
        ]);
        assert_eq!(Value::Object(merge_fields(cur, &patch)), json!({"c": "z"}));
    }

    #[test]
    fn a_new_provider_starts_the_site_over_and_drops_the_key() -> ApiResult<()> {
        let cur = Map::from_iter([
            ("provider".to_string(), json!("openai")),
            ("model".to_string(), json!("whisper-1")),
        ]);
        let patch = Map::from_iter([("provider".to_string(), json!("local"))]);
        let (site, key) = merge_site(cur.clone(), &patch, Kind::Stt)?;
        assert_eq!(Value::Object(site), json!({"provider": "local"}));
        assert_eq!(key, Some(None));

        let patch = Map::from_iter([("apiKey".to_string(), json!("sk-1"))]);
        let (site, key) = merge_site(cur, &patch, Kind::Stt)?;
        assert_eq!(
            Value::Object(site),
            json!({"provider": "openai", "model": "whisper-1"})
        );
        assert_eq!(key, Some(Some("sk-1".into())));
        Ok(())
    }
}
