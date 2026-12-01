# Inferenza Siliceo — servizi, motori, modelli

> **Stato misurato il 01/12/2026, 22:30.** Ogni riga di questo documento viene da una
> misura (porta in ascolto, API interrogata, `md5sum`, journal), non dalla memoria.
> Diagramma: [`diagramma-inferenza.svg`](diagramma-inferenza.svg) (anche PNG).

```mermaid
flowchart TB
    subgraph CLIENTI
        C1["Claude Code / Silvestro"]
        C2["Nova kernel<br/>cervelletto"]
        C3["Cockpit centro-controllo"]
        C4["LectureLens"]
        C5["Telegram · script · Sempre"]
    end

    NX["**Siliceo-Nexus :8082**<br/>unico gateway (P1)<br/>auth · intento · pin · cascata · PII · tools"]

    subgraph CLOUD["Cloud — 12 provider free (P0–P4)"]
        P0["P0 gemini-3.5-flash-lite"]
        P1["P1 mercury-3"]
        P2["P2 agnes · mistral · mimo · Hermes · ling · nvidia"]
        P3["P3 groq · openrouter · gemini"]
        P4["P4 groq-free-pool"]
        P6["P6 ollama-local-cpu (CPU del centro, :11434)"]
    end

    subgraph NODO["Nodo 2070 — 100.98.20.76 · RTX 2070 8 GB"]
        SW["**beellama-switcher :8080**<br/>lazy load · idle unload 300 s<br/>/status · /unload · /gpu · rollback"]
        LS["**llama-server :8086**<br/>build 10102 · 16 GGUF<br/>ctx 8192"]
        SOV["**Motore sovrano**<br/>solo 35B-A3B · L1 2900 · max-seq 4096"]
        BR["**gpu-broker** (flock)<br/>una GPU, un job"]
        MED["Fooocus Studio :7865<br/>ComfyUI :8188 (fermo)"]
        GPU["RTX 2070 · 8.192 MiB<br/>adesso: 6 MiB usati"]
    end

    C1 --> NX
    C2 --> NX
    C3 --> NX
    C4 --> NX
    C5 --> NX

    NX -->|"cascata P0→P4"| P0
    NX -->|"fallback"| P3
    NX -->|"P6"| P6
    NX -->|"P8 · locale"| SW

    SW --> LS
    SW --> SOV
    BR -.->|"/unload o stop+restore"| SW
    LS --> GPU
    SOV --> GPU
    MED --> GPU
    BR --> GPU
```

---

## 1. Servizi in ascolto (misurati con `ss -ltnp`)

### Nodo 2070 — `100.98.20.76`

| Porta | Servizio | Stato | Note |
|---:|---|---|---|
| 8080 | `beellama-switcher` | attivo | solo Tailscale. API pubblica del nodo |
| 8086 | `llama-server` | acceso solo se un modello è caricato | `127.0.0.1` del nodo |
| 7865 | `fooocus-studio` | attivo | generazione immagini |
| 7870 | `python` | attivo | **da identificare** (non dichiarato nel vecchio documento) |
| 8282 | `gpu_monitor` | attivo | VRAM, comandi Comfy |
| 8283 | `homelab-agent` | attivo | telemetria CPU/RAM/dischi |
| 8188 | ComfyUI | **fermo** | non in ascolto |
| 443 · 8443 · 8444 · 8445 | TLS | aperti | non identificati |

### Centro operativo

| Porta | Servizio | Note |
|---:|---|---|
| 8082 | `siliceo-nexus` | gateway unico |
| 11434 | `ollama` (system) | CPU, modelli `deepseek-r1:1.5b`, `emma-6` |
| 8091 | `pulse-rs` | **non** è llama-upstream: oggi quel motore non è disponibile |

---

## 2. Motori di inferenza

| Motore | Dove | Stato | Cosa può servire |
|---|---|---|---|
| **llama.cpp build 10102** (`llama-server`) | nodo :8086 | attivo on-demand | 14 dei 16 GGUF |
| **siliceo-infer-core** (motore sovrano) | nodo | attivo on-demand | solo 35B-A3B, esperti streammati, max-seq 4096 |
| **Ollama** | centro :11434 | attivo | CPU, modelli piccoli |
| **llama-upstream** (commit `71efc55`, 3/11) | nodo `~/llama-upstream` | **disponibile**, avviato dallo switcher | `lfm3` e `spark2_5` (niente TurboQuant: KV f16) |
| Provider cloud | remoto | 12 abilitati | free tier, in cascata |

> Il build 10102 del nodo **non conosce** le architetture `lfm3` e `spark2_5`. Lo switcher
> avvia per quei due modelli l'**engine alternativo** (`BEELLAMA_ALT_BIN`, `BEELLAMA_ALT_MATCH`),
> sempre uno alla volta. Entrambi **pensano**: con budget 128 restituiscono vuoto, con 1024
> rispondono (LFM3: 276 token di pensiero per dire `lfm`; Spark: 50 token).

---

## 3. Modelli sul nodo (16, taglie vere — i symlink sono risolti)

| Modello | Taglia | Motore | Stato |
|---|---:|---|---|
| `Qwen3.5-4B-Instruct-SingleTurn.Q4_K_M.gguf` | 2,71 GB | llama-server | **produzione locale (P8)** |
| `Qwen_Qwen3.5-35B-A3B-Q4_K_M.gguf` | 22,29 GB | motore sovrano | caricabile, lento |
| `Qwen3.5-9B-Q4_K_M.gguf` | 6,17 GB | llama-server | caricabile |
| `Qwen3.5-9B-...Heretic-NEO-MAX-MTP-Q4_K_M.gguf` | 6,98 GB | llama-server | caricabile |
| `Spark-X2.5-4B-Q8_0.gguf` | 4,38 GB | **upstream** | caricabile (serve budget ≥1024) |
| `LFM3-1.7B-Q4_K_M.gguf` | 1,10 GB | **upstream** | caricabile (serve budget ≥1024) |
| `LFM2.5-2.6B-Q4_K_M.gguf` | 1,67 GB | llama-server | caricabile (fallback f16) |
| `gemma-4-12B-it-IQ3_XS.gguf` | 5,53 GB | llama-server | caricabile (symlink) |
| `gemma-4-26B-A4B-it-UD-Q4_K_M.gguf` | 16,95 GB | llama-server | non entra in 8 GB (symlink) |
| `gemma-faro-q4_k_m.gguf` | 1,50 GB | llama-server | caricabile |
| `lfm-faro-q4_k_m.gguf` | 1,50 GB | llama-server | caricabile |
| `mini-faro-q4_k_m.gguf` | 1,28 GB | llama-server | caricabile |
| `qwen2.5-0.5b-instruct-q4_k_m.gguf` | 0,49 GB | llama-server | caricabile |
| `merged-v10-s42-q4_k_m.gguf` | 1,50 GB | llama-server | **fuori** (decisione 23/11) |
| `merged-v13-s42-q4_k_m.gguf` | 1,50 GB | llama-server | **fuori** (decisione 23/11) |

---

## 4. Provider del Nexus abilitati (14)

| Priorità | Provider | Modello | Tipo |
|---:|---|---|---|
| P0 | `gemini-free-tier` | gemini-3.5-flash-lite | free |
| P1 | `fireworks-inception` | mercury-3 | free |
| P2 | `agnes-ai-singapore` · `agnes` | agnes-2.5-flash | free |
| P2 | `mistral-ai-cloud` | mistral-code-latest | free |
| P2 | `opencode` | mimo-v2.6-flash-free | free |
| P2 | `uncloseai` | Hermes-3-Llama-3.1-8B | free |
| P2 | `openrouter-free-pool` | ling-3.2-flash:free | free |
| P2 | `nvidia-nim-cloud` | mistral-large-4-1t-a52b | free |
| P3 | `groq` | qwen/qwen3.8-27b | free |
| P3 | `openrouter` | ling-3.2-flash:free | free |
| P3 | `gemini` | gemini-3.5-flash-lite | free |
| P4 | `groq-free-pool` | qwen/qwen3.8-27b | free |
| P6 | `ollama-local-cpu` | deepseek-r1:1.5b | locale (CPU) |
| P8 | `beellama-tailscale-2070` | 4B SingleTurn | locale (GPU) |

`max_ctx` del provider locale: **8192** (il valore vero dichiarato dallo switcher).
Fino al 01/12 era forzato a 4096 da una migrazione, e i prompt oltre ~4k token venivano
**scartati** dal router prima ancora di provare. Corretto in `src/db.rs`.

---

## 5. Come si opera

```bash
# stato del nodo (carico? idle? VRAM?)
curl -s http://100.98.20.76:8080/status

# caricare un modello a mano
curl -s -X POST http://100.98.20.76:8080/v1/switch_model \
  -H 'Content-Type: application/json' \
  -d '{"model":"Qwen3.5-9B-Q4_K_M.gguf"}'

# liberare la VRAM senza fermare lo switcher
curl -s -X POST http://100.98.20.76:8080/unload

# un job che vuole la GPU (immagini, test): passa dal broker
ssh nodo2070 '~/bin/gpu-broker run --name fooocus --need 6000 -- ~/fooocus-studio/...'

# stato del broker
ssh nodo2070 '~/bin/gpu-broker status --json'
```

`/v1/models` dichiara per ogni modello **quale engine lo serve** (`llama`, `upstream`, `sovrano`).

**Comportamento automatico:** prima richiesta → carica (~4 s). 300 s senza richieste →
scarica. Se la VRAM libera non basta (Fooocus al lavoro) → **503** con i MiB richiesti e
quelli disponibili, senza rubare la GPU.

---

## 6. Decisioni che reggono l'impianto

| Data | Decisione |
|---|---|
| 19/10 | «Una sola GPU, al compito primario del momento; fermare i collaterali è legittimo; si ripristina.» |
| 30/11 | `gpu-broker`: lock, un job per volta, ripristino. «Il motore non resta residente per abitudine» (misura: 7.665/8.192 MiB con utilizzo 0%). |
| 30/11 | Accordo con Nova: `/status` + `/unload` nello switcher, idle-unload 180–300 s. |
| 01/12 | Implementati `/status`, `/unload`, idle-unload 300 s, lazy load. Nodo lasciato **freddo**. |
| 01/12 | `--reasoning off` per i modelli `SingleTurn`: spendevano ~400 token di pensiero per rispondere «ok». |
| 01/12 | `max_ctx` locale 4096 → 8192 (era una migrazione a riportarlo giù a ogni avvio). |
| 23/11 | Le varianti `merged` sono fuori dalle misure del banco. |
