use axum::{
    extract::{Json, State},
    http::{HeaderMap, Method, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Router,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tower_http::cors::{Any, CorsLayer};
use tracing::{error, info, warn};

#[derive(Clone)]
pub struct AppState {
    pub models_dir: PathBuf,
    pub beellama_bin: String,
    /// Il motore sovrano (siliceo-infer-core): per i modelli che non entrano
    /// nella VRAM, lo streamma dagli esperti su host con la L1 in VRAM.
    /// Stesso contratto HTTP di llama-server: e' un engine come un altro.
    pub siliceo_bin: String,
    /// Se il nome del modello contiene questa stringa, si lancia il motore
    /// sovrano invece di llama-server.
    pub siliceo_match: String,
    pub internal_port: u16,
    pub context_size: u32,
    pub default_cache_k: String,
    pub default_cache_v: String,
    pub default_flash_attn: String,
    /// Modello da caricare alla prima richiesta se non c'e' nessun modello.
    /// Vuoto = nessun caricamento automatico (il nodo resta freddo).
    pub lazy_model: Option<String>,
    /// Secondi di inattivita' dopo i quali il modello viene scaricato.
    /// 0 = nessun idle-unload. Decisione 30/11: la GPU non resta occupata
    /// da un processo fermo (una sola GPU, un servizio alla volta).
    pub idle_unload_sec: u64,
    pub loaded_at_epoch: Arc<AtomicU64>,
    pub last_request_epoch: Arc<AtomicU64>,
    /// Serializza i caricamenti: due richieste simultanee non devono
    /// lanciare due volte lo stesso modello.
    pub load_guard: Arc<Mutex<()>>,
    /// Engine alternativo (llama.cpp upstream) per i modelli che il build
    /// del nodo non conosce: 'lfm3' e 'spark2_5'. Vuoto = non usarlo.
    /// L'upstream non ha TurboQuant: per lui la KV resta f16.
    pub alt_bin: String,
    pub alt_match: String,
    pub active_process: Arc<Mutex<Option<tokio::process::Child>>>,
    pub active_model: Arc<Mutex<String>>,
    pub client: reqwest::Client,
}

#[derive(Serialize)]
pub struct ModelItem {
    pub id: String,
    pub name: String,
    pub size_bytes: u64,
    pub path: String,
}

#[derive(Deserialize)]
pub struct SwitchModelRequest {
    pub model: String,
    pub cache_k: Option<String>,
    pub cache_v: Option<String>,
    pub flash_attn: Option<String>,
    pub context_size: Option<u32>,
    pub draft_model: Option<String>,
    pub slots: Option<u32>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let models_dir_str = std::env::var("BEELLAMA_MODELS_DIR")
        .unwrap_or_else(|_| "/home/alforiva/inference/models".to_string());
    let models_dir = PathBuf::from(&models_dir_str);

    if !models_dir.exists() {
        let _ = std::fs::create_dir_all(&models_dir);
    }

    let beellama_bin = std::env::var("BEELLAMA_BIN")
        .unwrap_or_else(|_| "/home/alforiva/inference/beellama_src/build/bin/llama-server".to_string());
    let siliceo_bin = std::env::var("SILICEO_ENGINE_BIN")
        .unwrap_or_else(|_| "/home/alforiva/siliceo-infer-core/target/release/siliceo_server".to_string());
    let siliceo_match = std::env::var("SILICEO_ENGINE_MATCH")
        .unwrap_or_else(|_| "35B-A3B".to_string());
    let internal_port = std::env::var("BEELLAMA_PORT")
        .unwrap_or_else(|_| "8081".to_string())
        .parse::<u16>()
        .unwrap_or(8081);
    // Context size configurabile via env (default 8192; gemma-4-E4B vuole 65536)
    let context_size = std::env::var("BEELLAMA_CONTEXT")
        .unwrap_or_else(|_| "8192".to_string())
        .parse::<u32>()
        .unwrap_or(8192);
    let default_cache_k = std::env::var("BEELLAMA_CACHE_K")
        .unwrap_or_else(|_| "turbo4".to_string());
    let default_cache_v = std::env::var("BEELLAMA_CACHE_V")
        .unwrap_or_else(|_| "turbo3_tcq".to_string());
    let default_flash_attn = std::env::var("BEELLAMA_FLASH_ATTN")
        .unwrap_or_else(|_| "on".to_string());

    let state = AppState {
        models_dir,
        beellama_bin,
        siliceo_bin,
        siliceo_match,
        internal_port,
        context_size,
        default_cache_k,
        default_cache_v,
        default_flash_attn,
        lazy_model: std::env::var("BEELLAMA_LAZY_MODEL")
            .ok()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty()),
        idle_unload_sec: std::env::var("BEELLAMA_IDLE_UNLOAD_SEC")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(300),
        loaded_at_epoch: Arc::new(AtomicU64::new(0)),
        last_request_epoch: Arc::new(AtomicU64::new(0)),
        load_guard: Arc::new(Mutex::new(())),
        alt_bin: std::env::var("BEELLAMA_ALT_BIN").unwrap_or_default(),
        alt_match: std::env::var("BEELLAMA_ALT_MATCH")
            .unwrap_or_else(|_| "LFM3,Spark".to_string()),
        active_process: Arc::new(Mutex::new(None)),
        active_model: Arc::new(Mutex::new("none".to_string())),
        // 900 s: una generazione lunga sul 35B (prefill ~11 t/s + decode) supera
        // i 5 minuti, e il taglio a 300 faceva fallire la coda LectureLens
        // (misurato 18/11/2026: 502 a 300.0 s esatti con l'engine vivo e sano).
        client: reqwest::Client::builder()
            .timeout(Duration::from_secs(900))
            .build()?,
    };

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers(Any);

    let app = Router::new()
        .route("/health", get(handle_health))
        .route("/gpu", get(handle_gpu))
        .route("/status", get(handle_status))
        .route("/unload", post(handle_unload))
        .route("/unload", get(handle_unload))
        .route("/v1/models", get(handle_list_models))
        .route("/models", get(handle_list_models))
        .route("/v1/switch_model", post(handle_switch_model))
        .route("/switch_model", post(handle_switch_model))
        .route("/v1/chat/completions", post(handle_proxy_chat))
        .route("/v1/completions", post(handle_proxy_chat))
        .layer(cors)
        .with_state(state.clone());

    // Idle unload (accordo 30/11): la GPU non resta occupata da un modello
    // fermo. Lo switcher scarica dopo BEELLAMA_IDLE_UNLOAD_SEC senza richieste.
    spawn_idle_unload(state);

    let listen_addr = std::env::var("LISTEN_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".to_string());
    info!("🚀 BeeLlama Switcher (Rust) in ascolto su http://{}", listen_addr);
    info!("📁 Cartella Modelli GGUF/TurboQuant: {:?}", models_dir_str);

    let listener = tokio::net::TcpListener::bind(&listen_addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

async fn handle_health(State(state): State<AppState>) -> Json<serde_json::Value> {
    let current = state.active_model.lock().await.clone();
    Json(serde_json::json!({
        "status": "online",
        "service": "beellama-switcher-rust",
        "active_model": current,
        "internal_port": state.internal_port,
        "default_cache_k": state.default_cache_k,
        "default_cache_v": state.default_cache_v,
        "default_flash_attn": state.default_flash_attn,
        "models_dir": state.models_dir.to_string_lossy()
    }))
}

/// Statistiche GPU reali dalla 2070. Contratto consumato dal nexus
/// (`dashboard.rs`): utilization_pct, memory_used_mib, memory_total_mib,
/// temperature_c. Se nvidia-smi non risponde lo diciamo, non inventiamo zeri.
async fn nvidia_stats() -> Result<serde_json::Value, String> {
    let out = tokio::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=utilization.gpu,memory.used,memory.total,temperature.gpu",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .await
        .map_err(|e| format!("nvidia-smi non eseguibile: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "nvidia-smi uscito con {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next().unwrap_or("").trim();
    let parts: Vec<&str> = line.split(',').map(|p| p.trim()).collect();
    if parts.len() < 4 {
        return Err(format!("nvidia-smi output inatteso: '{}'", line));
    }
    let parse = |s: &str| s.parse::<f64>().map_err(|e| format!("valore '{}': {}", s, e));
    Ok(serde_json::json!({
        "status": "ok",
        "utilization_pct": parse(parts[0])?,
        "memory_used_mib": parse(parts[1])?,
        "memory_total_mib": parse(parts[2])?,
        "temperature_c": parse(parts[3])?,
        "active_model": serde_json::Value::Null, // riempito dal chiamante
    }))
}

async fn handle_gpu(State(state): State<AppState>) -> Json<serde_json::Value> {
    let mut body = match nvidia_stats().await {
        Ok(v) => v,
        Err(e) => serde_json::json!({ "status": "error", "error": e }),
    };
    if body.get("status").and_then(|s| s.as_str()) == Some("ok") {
        let model = state.active_model.lock().await.clone();
        body["active_model"] = serde_json::Value::String(model);
    }
    Json(body)
}

async fn handle_list_models(State(state): State<AppState>) -> Json<serde_json::Value> {
    let mut models = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&state.models_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                if let Some(ext) = path.extension() {
                    if ext == "gguf" || ext == "bin" || ext == "tq" {
                        let filename = path.file_name().unwrap_or_default().to_string_lossy().to_string();
                        // std::fs::metadata segue i symlink: i modelli sono link a
                        // /home/alforiva/models-ssd e a /mnt/disco*, e DirEntry::metadata
                        // riportava la lunghezza del link (35B = "0 byte").
                        let (size, is_symlink) = match std::fs::metadata(&path) {
                            Ok(m) => (m.len(), path.is_symlink()),
                            Err(_) => (0, path.is_symlink()),
                        };
                        let engine = if usa_engine_alternativo(&state.alt_bin, &state.alt_match, &filename) {
                            "upstream"
                        } else if !state.siliceo_match.is_empty()
                            && filename.contains(&state.siliceo_match)
                            && std::path::Path::new(&state.siliceo_bin).exists()
                        {
                            "sovrano"
                        } else {
                            "llama"
                        };
                        models.push(serde_json::json!({
                            "id": filename,
                            "name": filename,
                            "size_bytes": size,
                            "path": path.to_string_lossy(),
                            "symlink": is_symlink,
                            "engine": engine
                        }));
                    }
                }
            }
        }
    }

    models.sort_by_key(|m| m["id"].as_str().unwrap_or("").to_string());

    Json(serde_json::json!({
        "object": "list",
        "data": models,
        "count": models.len()
    }))
}

async fn handle_switch_model(
    State(state): State<AppState>,
    Json(payload): Json<SwitchModelRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    do_switch(&state, payload).await.map(Json)
}

/// Carica un modello sul motore interno. Estratto dal handler HTTP perche'
/// l'autoload all'avvio deve fare esattamente la stessa cosa, senza passare
/// da una richiesta a se stesso.
///
/// Regola (imparata il 01/12/2026, provando a caricare LFM3 su un build che
/// non conosce l'architettura `lfm3`): un modello nuovo si carica DOPO aver
/// ucciso il precedente, quindi un fallimento lasciava il nodo freddo mentre
/// `/health` continuava a dichiarare il vecchio modello. Qui: si azzera lo
/// stato e, se possibile, si torna al modello che funzionava.
async fn do_switch(
    state: &AppState,
    payload: SwitchModelRequest,
) -> Result<serde_json::Value, (StatusCode, String)> {
    let previous = state.active_model.lock().await.clone();
    let requested = payload.model.trim().to_string();
    match switch_once(state, payload).await {
        Ok(v) => Ok(v),
        Err(err) => {
            *state.active_model.lock().await = "none".to_string();
            if previous == "none" || previous == requested || !state.models_dir.join(&previous).exists() {
                return Err(err);
            }
            info!("↩️  switch a '{}' fallito: provo a tornare a '{}'", requested, previous);
            let rollback = SwitchModelRequest {
                model: previous.clone(),
                cache_k: None,
                cache_v: None,
                flash_attn: None,
                context_size: None,
                draft_model: None,
                slots: None,
            };
            match switch_once(state, rollback).await {
                Ok(_) => Err((err.0, format!(
                    "{}. Rollback riuscito su '{}': il servizio resta attivo.", err.1, previous
                ))),
                Err((_, why2)) => {
                    *state.active_model.lock().await = "none".to_string();
                    Err((err.0, format!(
                        "{}. Anche il rollback su '{}' e' fallito: {}. Nessun modello attivo.",
                        err.1, previous, why2
                    )))
                }
            }
        }
    }
}

async fn switch_once(
    state: &AppState,
    payload: SwitchModelRequest,
) -> Result<serde_json::Value, (StatusCode, String)> {
    let model_name = payload.model.trim();
    if model_name.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Nome modello non specificato".to_string()));
    }
    // Sanitizzazione path traversal: blocca componenti pericolose
    if model_name.contains("..") || model_name.contains('/') || model_name.contains('\\') {
        return Err((StatusCode::BAD_REQUEST, "Nome modello non valido (path traversal bloccato)".to_string()));
    }

    let target_path = state.models_dir.join(model_name);
    if !target_path.exists() {
        return Err((
            StatusCode::NOT_FOUND,
            format!("File modello '{}' non trovato nella directory {:?}", model_name, state.models_dir),
        ));
    }

    info!("🔄 Arresto istanza beellama corrente in corso...");
    let mut proc_lock = state.active_process.lock().await;
    if let Some(mut child) = proc_lock.take() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    // Fallback robusto: uccidi QUALSIASI llama-server esistente sulla porta interna.
    // Copre il caso in cui il processo precedente è stato avviato prima di questo
    // switcher (es. dopo un riavvio del servizio) e non è nel nostro Child state.
    let port = state.internal_port;
    let _ = tokio::process::Command::new("pkill")
        .arg("-f")
        .arg(format!("llama-server.*--port {}", port))
        .status()
        .await;
    // Anche il motore sovrano, se era in esercizio sulla porta interna.
    let _ = tokio::process::Command::new("pkill")
        .arg("-f")
        .arg(format!("siliceo_server.*--port {}", port))
        .status()
        .await;
    // Attendi che la VRAM si liberi
    tokio::time::sleep(Duration::from_millis(1500)).await;

    // Cache richieste (payload) o default. Nota: turbo4 richiede un block size 128
    // che divide n_embd_head_k del modello (es. LFM2.5 ha 64 -> incompatibile).
    // Per questo, se il primo avvio non riesce, si ritenta con cache f16/f16.
    let base_cache_k = payload.cache_k.clone().unwrap_or_else(|| state.default_cache_k.clone());
    let base_cache_v = payload.cache_v.clone().unwrap_or_else(|| state.default_cache_v.clone());
    // L'engine alternativo (llama.cpp upstream) non conosce TurboQuant:
    // dichiarare turbo4/turbo3_tcq sarebbe una bugia nel responso.
    let usa_alt_qui = usa_engine_alternativo(&state.alt_bin, &state.alt_match, model_name);
    let (base_cache_k, base_cache_v) = if usa_alt_qui {
        ("f16".to_string(), "f16".to_string())
    } else {
        (base_cache_k, base_cache_v)
    };
    let req_flash_attn = payload.flash_attn.clone().unwrap_or_else(|| state.default_flash_attn.clone());
    let model_ctx = payload.context_size.unwrap_or_else(|| context_for_model(model_name, state.context_size));
    // Motore sovrano: il limite VERO e' SILICEO_MAX_SEQ (spawn_and_wait lo
    // passa come --max-seq e ignora model_ctx). Se dichiariamo un numero piu'
    // alto, il client che si fida manda prompt che il motore rifiuta (o peggio:
    // prima del fix del 18/11/2026 li accettava e si avvelenava per giorni).
    // Stessa condizione di spawn_and_wait: se parte il motore, dichiara il
    // suo limite reale.
    let usa_motore = !state.siliceo_match.is_empty()
        && model_name.contains(&state.siliceo_match)
        && std::path::Path::new(&state.siliceo_bin).exists();
    let declared_ctx = if usa_motore {
        std::env::var("SILICEO_MAX_SEQ")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(4096)
    } else {
        model_ctx
    };
    let slots = payload.slots.unwrap_or(1);

    let mut final_k = base_cache_k.clone();
    let mut final_v = base_cache_v.clone();
    let mut fallback_f16 = false;

    let mut attempt = spawn_and_wait(
        &state, &mut proc_lock, &target_path, model_name, model_ctx,
        &req_flash_attn, &base_cache_k, &base_cache_v, slots, payload.draft_model.as_deref(),
    ).await;

    if attempt.is_err()
        && !usa_alt_qui
        && !(base_cache_k == "f16" && base_cache_v == "f16")
    {
        info!("⚠️  Primo avvio non riuscito ({}): retry con cache f16/f16",
              attempt.as_ref().err().map(|s| s.as_str()).unwrap_or("?"));
        fallback_f16 = true;
        final_k = "f16".to_string();
        final_v = "f16".to_string();
        attempt = spawn_and_wait(
            state, &mut proc_lock, &target_path, model_name, model_ctx,
            &req_flash_attn, "f16", "f16", slots, payload.draft_model.as_deref(),
        ).await;
    }

    match attempt {
        Ok(()) => {
            let mut active_lock = state.active_model.lock().await;
            *active_lock = model_name.to_string();
            drop(active_lock);
            state.loaded_at_epoch.store(now_epoch(), Ordering::Relaxed);
            state.last_request_epoch.store(now_epoch(), Ordering::Relaxed);
            info!("✅ Server pronto per '{}' (KV: {}/{}{})", model_name, final_k, final_v,
                  if fallback_f16 { ", fallback f16" } else { "" });
            Ok(serde_json::json!({
                "status": "switched",
                "model": model_name,
                "path": target_path.to_string_lossy(),
                "internal_port": state.internal_port,
                "context_size": declared_ctx,
                "cache_type_k": final_k,
                "cache_type_v": final_v,
                "flash_attn": req_flash_attn,
                "fallback_f16": fallback_f16
            }))
        }
        Err(why) => {
            error!("❌ Avvio fallito per '{}': {}", model_name, why);
            Err((StatusCode::BAD_GATEWAY, format!(
                "Avvio modello fallito: {}. Log server: {}",
                why, server_log_path(state.internal_port).display()
            )))
        }
    }
}

async fn handle_proxy_chat(
    State(state): State<AppState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: String,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    // Il path si conserva: /v1/completions deve arrivare a /v1/completions,
    // non essere riscritto su /v1/chat/completions (bug fino al 01/12/2026).
    let path = upstream_path(uri.path());

    // Segna l'uso (per l'idle-unload) e carica on-demand se serve.
    state.last_request_epoch.store(now_epoch(), Ordering::Relaxed);
    ensure_model_loaded(&state).await?;
    let url = format!("http://127.0.0.1:{}{}", state.internal_port, path);

    let mut req = state.client.post(&url);
    for (k, v) in headers.iter() {
        if k != "host" && k != "content-length" {
            req = req.header(k, v);
        }
    }

    let resp = req
        .body(body)
        .send()
        .await
        .map_err(|e| {
            warn!("⚠️  proxy {} -> {} fallito: {}", path, url, e);
            if e.is_connect() {
                // Caso reale (01/12/2026): switcher su, nessun modello caricato,
                // il nexus riceveva un opaco "error sending request". Meglio dire
                // cosa manca e come rimediare.
                (StatusCode::SERVICE_UNAVAILABLE, format!(
                    "Nessun modello in ascolto su 127.0.0.1:{}: carica un modello con POST /v1/switch_model ({})",
                    state.internal_port, e
                ))
            } else {
                (StatusCode::BAD_GATEWAY, format!("Errore inoltro a beellama: {}", e))
            }
        })?;

    let status = resp.status();
    if !status.is_success() {
        warn!("⚠️  proxy {} -> {}: upstream risponde {}", path, url, status);
    }

    // Il content-type e' quello dell'upstream: forzare text/event-stream su una
    // risposta JSON faceva credere ai client che fosse uno stream SSE.
    let upstream_ct = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();
    let is_sse = upstream_ct.contains("text/event-stream");

    // Pass-through in streaming: NON bufferizzare con bytes() che rompe lo SSE.
    let stream = resp.bytes_stream();
    let body = axum::body::Body::from_stream(stream);
    let mut builder = axum::response::Response::builder()
        .status(status)
        .header(axum::http::header::CONTENT_TYPE, upstream_ct);
    if is_sse {
        builder = builder
            .header("cache-control", "no-cache")
            .header("x-accel-buffering", "no");
    }
    let response = builder
        .body(body)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(response)
}

fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Scarica il modello attivo. Usata da `/unload` (contratto concordato con
/// Nova il 30/11: il gpu-broker deve poter liberare la VRAM senza fermare il
/// servizio) e dall'idle-unload.
async fn unload_active(state: &AppState) -> Option<String> {
    let mut proc_lock = state.active_process.lock().await;
    if let Some(mut child) = proc_lock.take() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    // Orfani sulla porta interna, se il child non era nostro (riavvii).
    let _ = tokio::process::Command::new("pkill")
        .arg("-f")
        .arg(format!("llama-server.*--port {}", state.internal_port))
        .status()
        .await;
    let _ = tokio::process::Command::new("pkill")
        .arg("-f")
        .arg(format!("siliceo_server.*--port {}", state.internal_port))
        .status()
        .await;
    let mut active = state.active_model.lock().await;
    let had = active.clone();
    *active = "none".to_string();
    drop(active);
    state.loaded_at_epoch.store(0, Ordering::Relaxed);
    let _ = proc_lock;
    if had != "none" { Some(had) } else { None }
}

/// `/status` — lo stato che il broker e il cockpit leggono prima di decidere.
async fn handle_status(State(state): State<AppState>) -> Json<serde_json::Value> {
    let active = state.active_model.lock().await.clone();
    let loaded_at = state.loaded_at_epoch.load(Ordering::Relaxed);
    let last = state.last_request_epoch.load(Ordering::Relaxed);
    let now = now_epoch();
    let loaded_for = if active != "none" && loaded_at > 0 {
        serde_json::json!(now.saturating_sub(loaded_at))
    } else {
        serde_json::Value::Null
    };
    let idle = if last > 0 {
        serde_json::json!(now.saturating_sub(last))
    } else {
        serde_json::Value::Null
    };
    let gpu = match nvidia_stats().await {
        Ok(v) => v,
        Err(e) => serde_json::json!({ "status": "error", "error": e }),
    };
    Json(serde_json::json!({
        "service": "beellama-switcher-rust",
        "status": "online",
        "active_model": active,
        "loaded": active != "none",
        "loaded_for_secs": loaded_for,
        "idle_secs": idle,
        "internal_port": state.internal_port,
        "idle_unload_sec": state.idle_unload_sec,
        "lazy_model": state.lazy_model,
        "models_dir": state.models_dir.to_string_lossy(),
        "gpu": gpu,
    }))
}

/// `/unload` — libera la VRAM senza fermare lo switcher. Idempotente.
async fn handle_unload(State(state): State<AppState>) -> Json<serde_json::Value> {
    let removed = unload_active(&state).await;
    match removed {
        Some(model) => {
            info!("🧹 unload: scaricato '{}'", model);
            Json(serde_json::json!({ "status": "unloaded", "model": model, "active_model": "none" }))
        }
        None => Json(serde_json::json!({ "status": "already_empty", "model": null, "active_model": "none" })),
    }
}

/// Idle unload: dopo N secondi senza richieste il modello lascia la GPU.
/// "La GPU non resta occupata da un processo fermo" (misura 30/11: 7665 MiB
/// su 8192 con utilizzo 0%).
fn spawn_idle_unload(state: AppState) {
    if state.idle_unload_sec == 0 {
        info!("💤 idle-unload disattivato (BEELLAMA_IDLE_UNLOAD_SEC=0)");
        return;
    }
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        loop {
            tick.tick().await;
            let active = state.active_model.lock().await.clone();
            if active == "none" {
                continue;
            }
            let last = state.last_request_epoch.load(Ordering::Relaxed);
            if last == 0 {
                continue;
            }
            let idle = now_epoch().saturating_sub(last);
            if idle >= state.idle_unload_sec {
                info!("💤 idle {}s >= {}s: scarico '{}'", idle, state.idle_unload_sec, active);
                if let Some(m) = unload_active(&state).await {
                    info!("💤 scaricato '{}': VRAM libera", m);
                }
            }
        }
    });
}

/// Caricamento on-demand: se non c'e' modello e BEELLAMA_LAZY_MODEL e'
/// impostato, carica prima di inoltrare. Rispetta la regola della GPU: se la
/// VRAM libera non basta (Fooocus/ComfyUI ci stanno lavorando) non la ruba,
/// risponde 503 dicendo chi la occupa.
async fn ensure_model_loaded(state: &AppState) -> Result<(), (StatusCode, String)> {
    if state.active_model.lock().await.as_str() != "none" {
        return Ok(());
    }
    let lazy = match &state.lazy_model {
        Some(m) => m.clone(),
        None => return Ok(()),
    };
    let _guard = state.load_guard.lock().await;
    if state.active_model.lock().await.as_str() != "none" {
        return Ok(()); // un'altra richiesta l'ha gia' caricato
    }
    let path = state.models_dir.join(&lazy);
    if !path.exists() {
        return Err((StatusCode::SERVICE_UNAVAILABLE, format!(
            "Nessun modello caricato e BEELLAMA_LAZY_MODEL='{}' non esiste in {:?}", lazy, state.models_dir
        )));
    }
    let need_mib = std::fs::metadata(&path).map(|m| m.len() / 1024 / 1024).unwrap_or(0) + 1024;
    match nvidia_stats().await {
        Ok(gpu) => {
            let used = gpu["memory_used_mib"].as_f64().unwrap_or(0.0);
            let total = gpu["memory_total_mib"].as_f64().unwrap_or(0.0);
            let free = total - used;
            if total > 0.0 && free < need_mib as f64 {
                return Err((StatusCode::SERVICE_UNAVAILABLE, format!(
                    "GPU occupata: servono ~{} MiB per '{}', liberi {:.0} MiB. Nessun modello caricato.",
                    need_mib, lazy, free
                )));
            }
        }
        Err(e) => info!("⚠️  lazy load: GPU non leggibile ({}), provo comunque", e),
    }
    info!("🫧 lazy load su richiesta: '{}'", lazy);
    let payload = SwitchModelRequest {
        model: lazy,
        cache_k: None,
        cache_v: None,
        flash_attn: None,
        context_size: None,
        draft_model: None,
        slots: None,
    };
    do_switch(state, payload)
        .await
        .map(|_| ())
        .map_err(|(_, msg)| (StatusCode::SERVICE_UNAVAILABLE, format!("Caricamento on-demand fallito: {}", msg)))
}

/// Path upstream per il proxy. Separata dal handler per poterla testare:
/// la rotta e' un contratto, non un dettaglio da verificare a mano.
fn upstream_path(request_path: &str) -> &'static str {
    match request_path {
        "/v1/completions" => "/v1/completions",
        _ => "/v1/chat/completions",
    }
}

/// Modelli a cui spegnere il "pensiero" all'avvio dell'engine.
/// Il 4B SingleTurn spende ~400 token di reasoning per rispondere "ok":
/// con budget piccoli finisce in finish_reason=length e restituisce vuoto.
/// Spegnendolo alla fonte (--reasoning off) il budget torna a essere
/// quello che serve alla risposta, non al monologo interiore.
fn matches_any(model_name: &str, patterns: &str) -> bool {
    let l = model_name.to_lowercase();
    patterns
        .split(',')
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty())
        .any(|p| l.contains(&p))
}

fn reasoning_off_for(model_name: &str, patterns: &str) -> bool {
    matches_any(model_name, patterns)
}

/// Il modello richiede l'engine alternativo (llama.cpp upstream)?
fn usa_engine_alternativo(alt_bin: &str, alt_match: &str, model_name: &str) -> bool {
    !alt_bin.trim().is_empty()
        && std::path::Path::new(alt_bin).exists()
        && matches_any(model_name, alt_match)
}

/// Context per modello. gemma-4-E4B supporta 64k; qwen2.5-coder 32k;
/// gli altri (Qwen 3.5 4B/9B/35B, wizard) restano al default della config.
/// Un context troppo alto su 8GB VRAM impedisce il load (KV cache).
fn context_for_model(model_name: &str, default_ctx: u32) -> u32 {
    let lower = model_name.to_lowercase();
    if lower.contains("gemma") || lower.contains("e4b") || lower.contains("qwen3.8") || lower.contains("distill") || lower.contains("heretic") || lower.contains("ornith") || lower.contains("defiant") {
        65536
    } else if lower.contains("qwen2.5-coder") || lower.contains("coder-7b") {
        32768
    } else {
        default_ctx
    }
}

/// Nome del file di log del server interno (stdout+stderr del llama-server).
fn server_log_path(port: u16) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("beellama-server-{}.log", port))
}

/// Avvia llama-server e attende che ascolti. Se il processo muore durante
/// l'attesa lo "reapa" subito (niente zombie) e ritorna il motivo dell'errore.
#[allow(clippy::too_many_arguments)]
async fn spawn_and_wait(
    state: &AppState,
    proc_lock: &mut tokio::sync::MutexGuard<'_, Option<tokio::process::Child>>,
    target_path: &std::path::Path,
    model_name: &str,
    model_ctx: u32,
    flash_attn: &str,
    cache_k: &str,
    cache_v: &str,
    slots: u32,
    draft_model: Option<&str>,
) -> Result<(), String> {
    info!("🚀 Avvio '{}' (ctx: {}, KV: {}/{}, FA: {}, slots: {})",
          model_name, model_ctx, cache_k, cache_v, flash_attn, slots);

    // stdout/stderr del server su file: senza questo il motivo dei crash va perso.
    let log_path = server_log_path(state.internal_port);
    let log_file = std::fs::OpenOptions::new().create(true).append(true).open(&log_path)
        .map_err(|e| format!("log non apribile ({}): {}", log_path.display(), e))?;
    let log_file2 = log_file.try_clone().map_err(|e| format!("log non duplicabile: {}", e))?;

    // Il motore sovrano prende il posto di llama-server per i modelli che
    // non entrano nella VRAM: e' un engine come un altro, stesso contratto.
    let usa_motore = !state.siliceo_match.is_empty()
        && model_name.contains(&state.siliceo_match)
        && std::path::Path::new(&state.siliceo_bin).exists();

    // Terzo engine: llama.cpp upstream per le architetture che il build del
    // nodo non conosce (lfm3, spark2_5). Stesso contratto HTTP, stessi flag
    // base — ma NIENTE TurboQuant e niente --reasoning (non li ha).
    let usa_alt = !usa_motore
        && usa_engine_alternativo(&state.alt_bin, &state.alt_match, model_name);
    if usa_alt {
        info!(
            "🔧 Modello '{}': avvio l'engine ALTERNATIVO ({})",
            model_name, state.alt_bin
        );
    }

    let mut cmd = if usa_motore {
        info!("🧠 Modello '{}': avvio il MOTORE SOVRANO ({})", model_name, state.siliceo_bin);
        let mut c = tokio::process::Command::new(&state.siliceo_bin);
        c.arg("--model").arg(target_path)
            .arg("--port").arg(state.internal_port.to_string())
            .arg("--host").arg("127.0.0.1")
            .arg("--model-id").arg(model_name)
            .arg("--l1-slots")
            .arg(std::env::var("SILICEO_L1_SLOTS").unwrap_or_else(|_| "2750".to_string()))
            .arg("--max-seq")
            .arg(std::env::var("SILICEO_MAX_SEQ").unwrap_or_else(|_| "4096".to_string()));
        c
    } else if usa_alt {
        tokio::process::Command::new(&state.alt_bin)
    } else {
        tokio::process::Command::new(&state.beellama_bin)
    };
    if !usa_motore {
    cmd.arg("--model").arg(target_path)
        .arg("--port").arg(state.internal_port.to_string())
        .arg("--host").arg("127.0.0.1")
        .arg("-ngl").arg("99")
        .arg("-c").arg(model_ctx.to_string())
        .arg("-np").arg(slots.to_string())
        .arg("-fa").arg(flash_attn)
        .stdout(std::process::Stdio::from(log_file))
        .stderr(std::process::Stdio::from(log_file2));

    if !usa_alt {
        if !cache_k.is_empty() && cache_k != "f16" {
            cmd.arg("-ctk").arg(cache_k);
        }
        if !cache_v.is_empty() && cache_v != "f16" {
            cmd.arg("-ctv").arg(cache_v);
        }
    }

    // Pensiero spento per i modelli che lo sprecano (default: SingleTurn).
    // Vale per entrambi i llama.cpp: l'upstream ha --reasoning.
    let off_patterns = std::env::var("BEELLAMA_REASONING_OFF_MATCH")
        .unwrap_or_else(|_| "SingleTurn".to_string());
    if reasoning_off_for(model_name, &off_patterns) {
        info!("🧠 '{}': reasoning off (match '{}')", model_name, off_patterns);
        cmd.arg("--reasoning").arg("off");
    }

    if let Some(draft) = draft_model {
        let draft_path = state.models_dir.join(draft);
        if draft_path.exists() {
            cmd.arg("-md").arg(draft_path).arg("-ngld").arg("99");
        }
    }
    }

    let mut child = cmd.spawn().map_err(|e| format!("spawn fallito: {}", e))?;

    // Attesa con sorveglianza: pronto (health HTTP ok) O morto (reap, niente zombie).
    // NB: la porta TCP si apre PRIMA del load del modello: un check solo-TCP darebbe
    // falsi positivi (load fallito ma processo vivo e porta aperta -> "Loading model").
    let health_url = format!("http://127.0.0.1:{}/health", state.internal_port);
    for _ in 0..80 {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Err(format!("server terminato all'avvio ({}); vedi {}",
                                   status, log_path.display()));
            }
            Ok(None) => {}
            Err(e) => return Err(format!("try_wait: {}", e)),
        }
        if let Ok(resp) = state.client.get(&health_url).timeout(Duration::from_secs(2)).send().await {
            if resp.status().is_success() {
                if let Ok(body) = resp.text().await {
                    if body.contains("ok") {
                        **proc_lock = Some(child);
                        return Ok(());
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let _ = child.kill().await;
    let _ = child.wait().await;
    Err(format!("timeout: porta {} non pronta in 40s; vedi {}",
                state.internal_port, log_path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn il_proxy_conserva_la_rotta_completions() {
        assert_eq!(upstream_path("/v1/completions"), "/v1/completions");
    }

    #[test]
    fn il_proxy_manda_tutto_il_resto_su_chat() {
        assert_eq!(upstream_path("/v1/chat/completions"), "/v1/chat/completions");
        assert_eq!(upstream_path("/"), "/v1/chat/completions");
    }

    #[test]
    fn engine_alternativo_solo_se_configurato_e_esiste() {
        assert!(usa_engine_alternativo("/bin/sh", "LFM3,Spark", "LFM3-1.7B-Q4_K_M.gguf"));
        assert!(usa_engine_alternativo("/bin/sh", "LFM3,Spark", "Spark-X2.5-4B-Q8_0.gguf"));
        assert!(!usa_engine_alternativo("/bin/sh", "LFM3,Spark", "Qwen3.5-9B-Q4_K_M.gguf"));
        assert!(!usa_engine_alternativo("", "LFM3,Spark", "LFM3-1.7B-Q4_K_M.gguf"));
        assert!(!usa_engine_alternativo("/non/esiste", "LFM3", "LFM3-1.7B-Q4_K_M.gguf"));
    }

    #[test]
    fn reasoning_spento_solo_dove_deciso() {
        assert!(reasoning_off_for("Qwen3.5-4B-Instruct-SingleTurn.Q4_K_M.gguf", "SingleTurn"));
        assert!(reasoning_off_for("qwen3.5-4b-instruct-singleturn.gguf", "SingleTurn"));
        assert!(!reasoning_off_for("Qwen3.5-9B-Q4_K_M.gguf", "SingleTurn"));
        assert!(!reasoning_off_for("qualsiasi.gguf", ""));
        assert!(reasoning_off_for("Qwen3.5-9B-Heretic.gguf", "SingleTurn, Heretic"));
    }

    #[test]
    fn context_per_modello() {
        let d = 8192;
        assert_eq!(context_for_model("gemma-4-12B-it-IQ3_XS.gguf", d), 65536);
        assert_eq!(context_for_model("Qwen3.8-27B.gguf", d), 65536);
        assert_eq!(context_for_model("qwen2.5-coder-7b.gguf", d), 32768);
        assert_eq!(context_for_model("LFM2.5-2.6B-Q4_K_M.gguf", d), d);
        // il 35B va al motore sovrano: il ctx dichiarato e' SILICEO_MAX_SEQ,
        // ma questa funzione resta la base quando il motore non c'e'.
        assert_eq!(context_for_model("Qwen3.5-35B-A3B-Q4_K_M.gguf", d), d);
    }
}
