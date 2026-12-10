//! Voice mode end to end over a WebSocket: the built-in speech engines (`openai` against a mock
//! OpenAI audio API, `local` turn detection on synthesized audio), a fake agent, the `speak` tool
//! and barge-in.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, Uri};
use base64::Engine;
use paseo_core::client::{CallEvent, Client};
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::{ApiError, Caller, Ctx, MethodOpts};
use serde_json::{Value, json};
use tokio::sync::mpsc;

const TTS_BYTES: &[u8] = b"\x01\x00\x02\x00PCM";
const RATE: u32 = 16_000;
const AGENT: &str = "agt_voice";

#[derive(Clone, Debug)]
struct Hit {
    path: String,
    headers: HeaderMap,
    body: Bytes,
}

type Hits = Arc<Mutex<Vec<Hit>>>;

async fn mock() -> anyhow::Result<(String, Hits)> {
    let hits: Hits = Arc::default();
    let h = hits.clone();
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
        let h = h.clone();
        async move {
            let path = uri.path().to_string();
            paseo_core::lock(&h).push(Hit {
                path: path.clone(),
                headers,
                body,
            });
            if path.ends_with("/audio/transcriptions") {
                json!({"text": " hello world "}).to_string().into_bytes()
            } else if path.ends_with("/audio/speech") {
                TTS_BYTES.to_vec()
            } else {
                b"{}".to_vec()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok((format!("http://{addr}"), hits))
}

#[derive(Default)]
struct FakeAgent {
    status: String,
    prompts: Vec<String>,
    cancels: usize,
}

type Agent = Arc<Mutex<FakeAgent>>;

/// A daemon with the built-in speech plugin's engines and a fake `agent.*` for one agent.
async fn daemon(agent: Agent) -> anyhow::Result<(tempfile::TempDir, Ctx)> {
    host(Some(agent), None).await
}

/// A daemon as [`daemon`]; with `cluster_name`, also a cluster host (`paseo-cluster`) of that
/// name; without `agent`, no `agent.*` methods.
async fn host(
    agent: Option<Agent>,
    cluster_name: Option<&str>,
) -> anyhow::Result<(tempfile::TempDir, Ctx)> {
    let dir = tempfile::tempdir()?;
    std::fs::write(
        dir.path().join("config.toml"),
        "[dictation]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n[llm]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n",
    )?;
    let mut config = Config::load(dir.path())?;
    if let Some(name) = cluster_name {
        config.host_name = Some(name.into());
        config.server.listen = "127.0.0.1:0".into();
    }
    let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
    paseo_core::secrets::use_sqlite(&ctx);
    ctx.services.put(Arc::new(paseo_plugin::SpeechEngines(
        paseo_plugins::builtin::speech::plugin().speech_engines(),
    )));
    let mut reg = ctx.new_registry();
    if cluster_name.is_some() {
        paseo_cluster::init(&ctx, &mut reg).await?;
    }
    paseo_core::agent_api::register_events(&mut reg);
    paseo_extras::init(&ctx, &mut reg).await?;
    if let Some(agent) = agent {
        fake_agent(&mut reg, agent);
    }
    ctx.install_registry(reg);
    if cluster_name.is_some() {
        paseo_cluster::start(&ctx).await?;
    }
    paseo_extras::start(&ctx).await?;
    Ok((dir, ctx))
}

fn fake_agent(reg: &mut paseo_core::Registry, agent: Agent) {
    let a = agent.clone();
    reg.method(
        "agent.get",
        MethodOpts::agent("fake"),
        move |_req, p: Value| {
            let a = a.clone();
            async move {
                if p["id"] != AGENT {
                    return Err(ApiError::not_found("no such agent"));
                }
                let status = paseo_core::lock(&a).status.clone();
                Ok(json!({"id": AGENT, "status": status}))
            }
        },
    );
    let a = agent.clone();
    reg.method(
        "agent.prompt",
        MethodOpts::agent("fake"),
        move |_req, p: Value| {
            let a = a.clone();
            async move {
                let text = p["text"].as_str().unwrap_or_default().to_string();
                paseo_core::lock(&a).prompts.push(text);
                Ok(json!({"ok": true}))
            }
        },
    );
    let a = agent;
    reg.method(
        "agent.cancel",
        MethodOpts::agent("fake"),
        move |_req, _p: Value| {
            let a = a.clone();
            async move {
                let mut a = paseo_core::lock(&a);
                a.cancels += 1;
                a.status = "idle".into();
                Ok(json!({"ok": true}))
            }
        },
    );
}

async fn serve(ctx: &Ctx) -> anyhow::Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    Ok(url)
}

async fn enable_voice(client: &Client, base: &str) -> anyhow::Result<()> {
    client
        .call(
            "speech.settings.patch",
            json!({"patch": {"voiceMode": {"enabled": true,
                "stt": {"provider": "openai", "apiKey": "k", "baseUrl": base},
                "tts": {"provider": "openai", "apiKey": "k", "baseUrl": base}}}}),
            None,
        )
        .await?;
    Ok(())
}

fn tone(ms: u32, amplitude: f64) -> Vec<u8> {
    let n = (RATE * ms / 1000) as usize;
    (0..n)
        .flat_map(|i| {
            let t = i as f64 / f64::from(RATE);
            let v = (amplitude * 32767.0 * (2.0 * std::f64::consts::PI * 220.0 * t).sin()) as i16;
            v.to_le_bytes()
        })
        .collect()
}

async fn upload(client: &Client, channel: u16, audio: &[u8]) -> anyhow::Result<()> {
    // 100 ms chunks, like the app's recorder.
    for chunk in audio.chunks(3200) {
        client
            .upload(channel, bytes::Bytes::copy_from_slice(chunk), false)
            .await?;
    }
    Ok(())
}

/// The next event named `name`, skipping others (5s budget).
async fn next_event(
    rx: &mut mpsc::UnboundedReceiver<CallEvent>,
    name: &str,
) -> anyhow::Result<Value> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(e) = rx.recv().await {
            if e.event == name {
                return Ok(e.data);
            }
        }
        anyhow::bail!("events ended before {name}")
    })
    .await
    .map_err(|_| anyhow::anyhow!("no {name} event"))?
}

fn agent_caller() -> Caller {
    Caller::Agent {
        name: "voice agent".into(),
        agent_id: AGENT.into(),
        workspace_id: "wks_1".into(),
        host: "local".into(),
    }
}

#[tokio::test]
async fn voice_mode_over_websocket() -> anyhow::Result<()> {
    let (url, hits) = mock().await?;
    let agent: Agent = Arc::new(Mutex::new(FakeAgent {
        status: "idle".into(),
        ..FakeAgent::default()
    }));
    let (_dir, ctx) = daemon(agent.clone()).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (_, token) = ctx.auth.issue_client("test").await?;
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let client = Arc::new(Client::connect(&format!("ws://{addr}/ws"), &token).await?);
    assert!(client.welcome.capabilities.iter().any(|c| c == "speech"));

    // Voice mode is opt-in: off until the settings turn it on.
    let r = client.call("speech.readiness", json!({}), None).await?;
    assert_eq!(r["realtimeVoice"]["reasonCode"], "disabled");
    let e = client
        .call("voice.start", json!({"agent": AGENT}), None)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("voice.start ran while voice mode was off"))?;
    assert_eq!(e.code, "failed_precondition");
    assert_eq!(
        e.data.as_ref().map(|d| &d["reasonCode"]),
        Some(&json!("disabled"))
    );

    // Without keys the OpenAI engine is not ready.
    client
        .call(
            "speech.settings.patch",
            json!({"patch": {"voiceMode": {"enabled": true, "stt": {"provider": "openai"}, "tts": {"provider": "openai"}}}}),
            None,
        )
        .await?;
    let r = client.call("speech.readiness", json!({}), None).await?;
    if std::env::var_os("OPENAI_API_KEY").is_none()
        && std::env::var_os("OPENAI_STT_API_KEY").is_none()
    {
        assert_eq!(r["realtimeVoice"]["reasonCode"], "stt_unavailable");
    }

    let base = format!("{url}/v1");
    let s = client
        .call(
            "speech.settings.patch",
            json!({"patch": {"voiceMode": {
                "stt": {"apiKey": "sk-stt", "baseUrl": base},
                "tts": {"apiKey": "sk-tts", "baseUrl": base, "voice": "nova"},
            }}}),
            None,
        )
        .await?;
    let vm = &s["features"]["voiceMode"];
    assert_eq!(vm["enabled"], true);
    assert_eq!(vm["stt"]["hasApiKey"], true);
    assert_eq!(vm["tts"]["voice"], "nova");
    assert!(
        vm["stt"].get("apiKey").is_none(),
        "keys are never read back"
    );
    assert_eq!(vm["turnDetection"], Value::Null);
    let r = client.call("speech.readiness", json!({}), None).await?;
    assert_eq!(r["realtimeVoice"]["reasonCode"], "ready", "{r}");

    // Start: the first event names the session and its upload channel.
    let (tx, mut rx) = mpsc::unbounded_channel();
    let c = client.clone();
    let call = tokio::spawn(async move {
        c.call_with_events("voice.start", json!({"agent": AGENT}), None, tx)
            .await
    });
    let started = next_event(&mut rx, "started").await?;
    let session = started["session"].clone();
    let channel = started["channel"]
        .as_u64()
        .and_then(|c| u16::try_from(c).ok())
        .ok_or_else(|| anyhow::anyhow!("no channel"))?;
    assert_eq!(started["agentId"], AGENT);

    // One utterance: quiet, speech, then silence long enough to end the turn.
    let mut audio = tone(500, 0.0005);
    audio.extend(tone(1500, 0.3));
    audio.extend(tone(1500, 0.0005));
    upload(&client, channel, &audio).await?;
    assert_eq!(
        next_event(&mut rx, "voice_input_state").await?,
        json!({"isSpeaking": true})
    );
    assert_eq!(
        next_event(&mut rx, "voice_input_state").await?,
        json!({"isSpeaking": false})
    );
    let t = next_event(&mut rx, "transcription_result").await?;
    assert_eq!(t["text"], "hello world");
    let transcribe = paseo_core::lock(&hits)
        .iter()
        .find(|h| h.path == "/v1/audio/transcriptions")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no transcription request"))?;
    assert_eq!(
        transcribe
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some("Bearer sk-stt")
    );
    assert!(String::from_utf8_lossy(&transcribe.body).contains("whisper-1"));
    for _ in 0..50 {
        if !paseo_core::lock(&agent).prompts.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let prompt = paseo_core::lock(&agent)
        .prompts
        .first()
        .cloned()
        .unwrap_or_default();
    assert!(prompt.starts_with("<paseo_voice_mode>"), "{prompt}");
    assert!(
        prompt.contains("<spoken-input>\nhello world\n</spoken-input>"),
        "{prompt}"
    );

    // The agent answers with speak: one audio_output per sentence, each waiting for its ack.
    let c = ctx.clone();
    let speak = tokio::spawn(async move {
        c.call(
            &agent_caller(),
            None,
            "voice.speak",
            json!({"text": "First sentence. Second one."}),
        )
        .await
    });
    for _ in 0..2 {
        let out = next_event(&mut rx, "audio_output").await?;
        assert_eq!(out["isVoiceMode"], true);
        assert_eq!(out["isLastChunk"], true);
        assert_eq!(out["format"], "pcm");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(out["audio"].as_str().unwrap_or_default())?,
            TTS_BYTES
        );
        assert!(!speak.is_finished(), "speak waits for playback");
        client
            .call(
                "voice.played",
                json!({"session": session, "id": out["id"]}),
                None,
            )
            .await?;
    }
    assert_eq!(speak.await??, json!({"ok": true}));
    let said = next_event(&mut rx, "activity_log").await?;
    let said = if said["type"] == "assistant" {
        said
    } else {
        next_event(&mut rx, "activity_log").await?
    };
    assert_eq!(said["content"], "First sentence. Second one.");
    let tts: Vec<Value> = paseo_core::lock(&hits)
        .iter()
        .filter(|h| h.path == "/v1/audio/speech")
        .map(|h| serde_json::from_slice(&h.body).unwrap_or_default())
        .collect();
    assert_eq!(tts.len(), 2);
    assert_eq!(tts[0]["input"], "First sentence.");
    assert_eq!(tts[0]["voice"], "nova");

    // Barge-in: speech while the agent talks stops playback and cancels its turn.
    paseo_core::lock(&agent).status = "running".into();
    let c = ctx.clone();
    let speak = tokio::spawn(async move {
        c.call(
            &agent_caller(),
            None,
            "voice.speak",
            json!({"text": "A long answer."}),
        )
        .await
    });
    next_event(&mut rx, "audio_output").await?;
    upload(&client, channel, &tone(1200, 0.3)).await?;
    assert_eq!(
        next_event(&mut rx, "voice_input_state").await?,
        json!({"isSpeaking": true})
    );
    let r = tokio::time::timeout(Duration::from_secs(5), speak).await???;
    assert_eq!(
        r,
        json!({"ok": true}),
        "an interrupted speak is not an error"
    );
    assert_eq!(paseo_core::lock(&agent).cancels, 1);

    // Stop ends the call; speak then has no session.
    client
        .call("voice.stop", json!({"session": session}), None)
        .await?;
    let done = tokio::time::timeout(Duration::from_secs(5), call).await???;
    assert_eq!(done, json!({"ok": true}));
    let e = ctx
        .call(
            &agent_caller(),
            None,
            "voice.speak",
            json!({"text": "hello"}),
        )
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("speak worked without a voice session"))?;
    assert!(e.message.contains("No speak handler"), "{}", e.message);
    Ok(())
}

#[tokio::test]
async fn closing_the_socket_ends_voice_mode() -> anyhow::Result<()> {
    let (url, _hits) = mock().await?;
    let agent: Agent = Arc::new(Mutex::new(FakeAgent {
        status: "idle".into(),
        ..FakeAgent::default()
    }));
    let (_dir, ctx) = daemon(agent).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (_, token) = ctx.auth.issue_client("test").await?;
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let client = Arc::new(Client::connect(&format!("ws://{addr}/ws"), &token).await?);
    let base = format!("{url}/v1");
    client
        .call(
            "speech.settings.patch",
            json!({"patch": {"voiceMode": {"enabled": true,
                "stt": {"provider": "openai", "apiKey": "k", "baseUrl": base},
                "tts": {"provider": "openai", "apiKey": "k", "baseUrl": base}}}}),
            None,
        )
        .await?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let c = client.clone();
    tokio::spawn(async move {
        c.call_with_events("voice.start", json!({"agent": AGENT}), None, tx)
            .await
    });
    next_event(&mut rx, "started").await?;
    client.close();
    for _ in 0..100 {
        let r = ctx
            .call(&agent_caller(), None, "voice.speak", json!({"text": "hi"}))
            .await;
        if r.as_ref()
            .is_err_and(|e| e.message.contains("No speak handler"))
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("the voice session outlived its socket")
}

/// Voice mode runs on the host the app is connected to; the agent may run on another cluster
/// host. Its prompts go there, and its `speak` calls there come back to the voice session.
#[tokio::test]
async fn voice_mode_with_an_agent_on_another_host() -> anyhow::Result<()> {
    let (url, _hits) = mock().await?;
    let agent: Agent = Arc::new(Mutex::new(FakeAgent {
        status: "idle".into(),
        ..FakeAgent::default()
    }));
    let (_da, a) = host(None, Some("alpha")).await?;
    let (_db, b) = host(Some(agent.clone()), Some("beta")).await?;
    let (a_url, b_url) = (serve(&a).await?, serve(&b).await?);
    let local = Caller::Client { name: "t".into() };
    a.call(
        &local,
        None,
        "cluster.create",
        json!({"name": "home", "address": a_url}),
    )
    .await?;
    let code = a.call(&local, None, "cluster.invite", Value::Null).await?["code"].clone();
    b.call(
        &local,
        None,
        "cluster.join",
        json!({"code": code, "self_address": b_url}),
    )
    .await?;
    let mut linked = false;
    for _ in 0..400 {
        let hosts = a.call(&local, None, "host.list", Value::Null).await?;
        let hosts = hosts.as_array().cloned().unwrap_or_default();
        if hosts.len() == 2 && hosts.iter().all(|h| h["reachable"] == json!(true)) {
            linked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(linked, "cluster never became reachable");

    let (_, token) = a.auth.issue_client("test").await?;
    let client = Arc::new(Client::connect(&a_url, &token).await?);
    enable_voice(&client, &format!("{url}/v1")).await?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let c = client.clone();
    let host_b = b.host_id.clone();
    tokio::spawn(async move {
        c.call_with_events(
            "voice.start",
            json!({"agent": AGENT, "host": host_b}),
            None,
            tx,
        )
        .await
    });
    let started = next_event(&mut rx, "started").await?;
    let channel = started["channel"]
        .as_u64()
        .and_then(|c| u16::try_from(c).ok())
        .ok_or_else(|| anyhow::anyhow!("no channel"))?;

    let mut audio = tone(500, 0.0005);
    audio.extend(tone(1500, 0.3));
    audio.extend(tone(1500, 0.0005));
    upload(&client, channel, &audio).await?;
    assert_eq!(
        next_event(&mut rx, "transcription_result").await?["text"],
        "hello world"
    );
    for _ in 0..100 {
        if !paseo_core::lock(&agent).prompts.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        paseo_core::lock(&agent).prompts.len(),
        1,
        "the prompt reached beta's agent"
    );

    // The agent speaks on beta; the audio plays on alpha's socket.
    let b2 = b.clone();
    let speak = tokio::spawn(async move {
        let caller = Caller::Agent {
            name: "voice agent".into(),
            agent_id: AGENT.into(),
            workspace_id: "wks_1".into(),
            host: b2.host_id.clone(),
        };
        b2.call(
            &caller,
            None,
            "voice.speak",
            json!({"text": "Hello from beta."}),
        )
        .await
    });
    let out = next_event(&mut rx, "audio_output").await?;
    client
        .call(
            "voice.played",
            json!({"session": started["session"], "id": out["id"]}),
            None,
        )
        .await?;
    let r = tokio::time::timeout(Duration::from_secs(5), speak).await???;
    assert_eq!(r, json!({"ok": true}));
    a.cancel.cancel();
    b.cancel.cancel();
    Ok(())
}
