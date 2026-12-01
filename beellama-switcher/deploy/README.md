# Deploy dello switcher sul nodo 2070

Unit reale in produzione: `siliceo-switcher.service` (systemd **user**, utente `alforiva`).
Copia di riferimento di questo file, per non doverla ricostruire a memoria.

## Variabili che contano

| Variabile | Valore in produzione | Perché |
|---|---|---|
| `LISTEN_ADDR` | `100.98.20.76:8080` | solo Tailscale, non LAN |
| `BEELLAMA_PORT` | `8086` | engine interno, solo 127.0.0.1 del nodo |
| `SILICEO_ENGINE_MATCH` | `35B-A3B` | sopra questa soglia si usa il motore sovrano |
| `SILICEO_MAX_SEQ` | `4096` | è il limite **vero** dell'engine: il ctx dichiarato lo segue |
| `BEELLAMA_LAZY_MODEL` | `Qwen3.5-4B-Instruct-SingleTurn.Q4_K_M.gguf` | caricamento **on-demand** alla prima richiesta, non all'avvio |
| `BEELLAMA_IDLE_UNLOAD_SEC` | `300` | dopo 5 min senza richieste il modello lascia la GPU (`0` = disattivo) |
| `BEELLAMA_ALT_BIN` | `/home/alforiva/llama-upstream/build/bin/llama-server` | engine per le architetture che il build del nodo non conosce |
| `BEELLAMA_ALT_MATCH` | `LFM3,Spark` | quali modelli vanno su quell'engine (match sul nome file) |
| `BEELLAMA_REASONING_OFF_MATCH` | `SingleTurn` | modelli a cui passare `--reasoning off` |

## Aggiornare il binario

Il binario è in esecuzione: `scp` diretto fallisce con *Text file busy*.
Copiare con un altro nome e sostituirlo con `mv`:

```bash
scp target/release/beellama-switcher nodo2070:/home/alforiva/bin/beellama-switcher.new
ssh nodo2070 'mv -f /home/alforiva/bin/beellama-switcher.new /home/alforiva/bin/beellama-switcher'
ssh nodo2070 'systemctl --user restart siliceo-switcher.service'
```

Verifica: `curl -s http://100.98.20.76:8080/health` e `/gpu`.

## Nota sui modelli che il build non conosce

`LFM3-1.7B` (`lfm3`) e `Spark-X2.5` (`spark2_5`) **non** si caricano con il build del nodo
(b10102): lo switcher li avvia con `llama-upstream`. Quell'engine non ha TurboQuant, quindi
la KV resta f16 (dichiarato nel responso di `/switch_model`). Entrambi pensano: **budget
≥1024**, altrimenti restituiscono contenuto vuoto con `finish_reason=length`.
