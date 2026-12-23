//! Dictation, voice mode, structured generation, the Groq key and ntfy notifications (spec 7.1, 7.2, 2.17, 5.5). Method names: API.md.

use std::time::Duration;

use paseo_core::{Ctx, Registry};

mod config;
mod dictation;
mod keys;
mod llm;
mod notify;
mod peers;
mod schedule;
pub mod voice;

pub use notify::{notify_old_holder, notify_upgrade};
pub use schedule::MIGRATIONS;

/// Create tables, register methods and topics, store services.
pub async fn init(ctx: &Ctx, reg: &mut Registry) -> anyhow::Result<()> {
    ctx.db.migrate(&[&MIGRATIONS])?;
    schedule::register(reg);
    // Transcribing a long clip can take a while; ntfy and chat calls are short.
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .build()?;
    let dictation_cfg: config::DictationConfig = ctx.config.section("dictation")?;
    let llm_cfg: config::LlmConfig = ctx.config.section("llm")?;
    // With `base_url` the LLM has its own key; the Groq key serves dictation only.
    let groq_llm_key = llm_cfg.base_url.is_none().then(|| llm_cfg.key()).flatten();
    let secrets = paseo_core::secrets::for_ctx(ctx).await?;
    let keys = keys::GroqKeys::load(secrets.clone(), dictation_cfg.key(), groq_llm_key).await;
    keys::register(reg, keys.clone());
    // Engines come from the speech plugins (`paseo-plugins` stores them before this runs).
    let engines = ctx
        .services
        .get::<paseo_plugin::SpeechEngines>()
        .map(|e| e.0.clone())
        .unwrap_or_default();
    let speech = voice::settings::Settings::load(
        ctx.db.clone(),
        secrets,
        engines,
        std::env::vars().collect(),
        {
            let default = config::DictationConfig::default();
            voice::settings::DictationInfo {
                model: dictation_cfg.model.clone(),
                url: dictation_cfg.url.clone(),
                model_set: dictation_cfg.model != default.model,
                url_set: dictation_cfg.url != default.url,
            }
        },
        {
            let keys = keys.clone();
            std::sync::Arc::new(move || keys.dictation().map(|k| k.expose().to_string()))
        },
    )
    .await?;
    let speech = std::sync::Arc::new(speech);
    voice::register(
        reg,
        voice::Deps {
            settings: speech.clone(),
        },
    );
    dictation::register(ctx, reg, http.clone(), dictation_cfg, speech, keys.clone())?;
    llm::register(ctx, reg, http.clone(), llm_cfg, keys)?;
    ctx.services.put(notify::register(ctx, reg, http)?);
    Ok(())
}

/// Runs after every crate registered (registry installed): background tasks, restart recovery.
pub async fn start(ctx: &Ctx) -> anyhow::Result<()> {
    schedule::start(ctx).await?;
    match ctx.services.get::<notify::Notifier>() {
        Some(n) => n.spawn(),
        None => tracing::warn!("extras::start called without init; notifications are off"),
    }
    Ok(())
}
