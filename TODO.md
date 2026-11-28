# Camify — TODO

Objetivo: transformar o Android em webcam USB com a menor latência possível.
Ambiente de referência: Linux Mint 22.3, Galaxy S20 FE 5G (1080p30 máx.), USB 2.0
(480 Mbps) por enquanto, `v4l2loopback` como câmera virtual.

Legenda: `[ ]` pendente · `[x]` concluído · `[~]` bloqueado/aguardando ação externa

---

## M0 — Base do monorepo

- [x] Criar `TODO.md`, `README.md`, `.gitignore` e `git init`
- [x] Estrutura de diretórios do monorepo (`android/`, `desktop/`, `protocol/`, `scripts/`, `docs/`)
- [x] Especificação do protocolo em `protocol/PROTOCOL.md`
- [x] Toolchain: rustup + Gradle wrapper + Android platform 35
- [x] `local.properties` e `scripts/dev-setup.sh`

## M1 — Fatia vertical H.264 1080p30 (USB 2.0)

### Android
- [x] Projeto Gradle (Kotlin, sem AndroidX/Compose no M1)
- [x] Manifesto: permissões, Activity, foreground service `camera`
- [x] `Protocol.kt`: header de 32 bytes, handshake texto, tipos de frame
- [x] `Capabilities.kt`: enumeração de câmeras e modos reais (Camera2 + MediaCodec)
- [x] `CameraStreamer.kt`: Camera2 → MediaCodec input surface
- [x] Encoder H.264 low-latency (CBR, GOP 1 s, sem B-frames, `KEY_LATENCY`)
- [x] `FrameSender.kt`: ServerSocket 127.0.0.1:5000, handshake, fila com descarte
- [x] Controle: `request_keyframe`, `ping/pong`
- [x] UI mínima: seleção de câmera/modo, iniciar/parar, estatísticas
- [x] Compilar APK e instalar no S20 FE

### Desktop (Rust, sem crates externas no M1)
- [x] Cargo workspace (`camify-core`, `camify-cli`)
- [x] `camify-core`: parse/serialize do header, AVCC→Annex B, métricas
- [x] `camify-cli`: adb forward, conexão, handshake, leitura de frames
- [x] Decode via `ffmpeg` low-delay (`-flags low_delay -threads 1`)
- [x] Sink `v4l2loopback` (ioctl `VIDIOC_S_FMT` + `write()`)
- [x] Medição de latência sensor→host (ping/pong) e fps/bitrate
- [x] Reconexão automática e `--dry-run`

### Validação
- [ ] Carregar `v4l2loopback` (`video_nr=10 exclusive_caps=1`)
- [x] Pipeline completo: app → adb → camifyd → `/dev/video10`
- [x] Abrir `/dev/video10` em ffmpeg e GStreamer e validar imagem (OBS não instalado)
- [x] Medir latência p50/p95 e throughput (dry-run: 30 fps, 0 quedas, p50 ~55 ms)
- [x] Registrar resultados em `docs/benchmarks.md`

## M2 — Adaptação ao ambiente e UI

- [ ] Handshake de capacidades completo + seleção automática de modo
- [ ] Probe de throughput ao conectar
- [ ] UI de modos com “Auto (recomendado)” e latência/banda estimadas
- [x] Listar 60 fps quando câmera/encoder/AE suportarem
- [x] App sem controles: a GUI inicia/para e troca o modo; o app só exibe status/estatísticas
- [x] Estado consistente GUI ↔ app: parar na GUI encerra o app e vice-versa
- [x] Fila de vídeo latest-frame-wins + descarte por idade (sem backlog)
- [x] Trocar de câmera em runtime sem derrubar o socket/encoder
- [x] Raw em todas as resoluções YUV até 1080p + aviso de banda
- [x] Raw 720p a 24 fps para caber no USB 2.0 (30 fps satura o link)
- [x] Flow control: host pede pausa e o app descarta frames para drenar o backlog
- [x] Encoders AVC suportados na dropdown (hardware/software)
- [x] HEVC e MPEG-4 + dropdown separada de compressão
- [x] Modo raw NV12 (640×480 no S20 FE; 960×540 não é exposto pela câmera frontal)
- [x] Troca de modo em runtime (reinício controlado do encoder)
- [x] Modo na GUI apenas selecionável; trocar reinicia o streaming automaticamente
- [ ] Rotação/orientação da imagem (host ou app)
- [x] Estatísticas na tela do celular e no daemon
- [x] Variantes H.264 `#ll10ms`/`#ll5ms` com exposição curta opt-in (−20/26 ms no S20 FE)
- [x] Reconexão/queda de cabo sem matar o daemon

## M3 — Produto no Linux

- [x] Transporte AOA (usbfs direto) para o vídeo, sem depender de `adb`
- [x] GUI descobre aparelho, faz probe e transmite só por AOA (sem adb)
- [x] Comparação de latência AOA vs ADB legado (p50 equivalente; RTT menor)
- [x] Instrumentação por estágio (`[lat]`: chegada, ffmpeg, escrita, total) e clock monotônico
- [ ] Instalador: `.deb`/AppImage, `systemd --user`, udev, polkit
- [ ] Auto-carregar `v4l2loopback` com `exclusive_caps=1`
- [x] GUI desktop (eframe/egui) com status, bitrate, start/stop e viewer
- [x] Seletor de câmera na GUI; trocar reinicia o streaming na câmera escolhida
- [x] GUI consulta câmeras/modos ao conectar (`camifyd --control`, sem iniciar o stream)
- [x] Transporte Wi-Fi (TCP direto na porta 5000, sem adb/AOA)
- [x] Seletor USB/Wi-Fi na GUI; IP digitado no Wi-Fi e exibido na tela do app
- [x] Probe Wi-Fi (`--probe --host`) e sessão direta (`--host`) no camifyd
- [x] App volta a escutar no Wi-Fi ao fim da sessão; AOA tem prioridade
- [x] Controle AOA persistente: Iniciar/Parar usam `--attach` sem reenumerar o USB nem abrir o popup de MTP
- [x] Desconectar/fechar a GUI encerra o controle, reseta o USB e relista o aparelho
- [x] Reset automático/manual do v4l2 via pkexec na GUI
- [x] GUI com múltiplas fontes salvas: aparelhos USB/Wi-Fi lembrados, nome livre e
      câmera virtual `Camify (nome)` com `/dev/videoN` automático (`~/.config/camify/gui.conf`)
- [x] Tela inicial com a lista de fontes; a tela de configuração abre ao selecionar/criar
- [x] Configuração de caminho v4l2 removida (sempre automático por fonte)
- [x] Troca de aparelho ADB limpa os modos e reinicia o daemon na GUI
- [x] Preview opcional (thumbnail 320×180 a 5 fps) de cada fonte na listagem, com botão Mostrar/ocultar
- [x] Várias fontes transmitindo ao mesmo tempo (runtime/controle/sessão/preview por fonte e portas AOA independentes)
- [x] Um viewer (`ffplay`) por fonte, sem bloquear o viewer das outras
- [x] Botão **Conectar e iniciar** na listagem: abre a fonte, conecta e transmite assim que o aparelho fica pronto
- [x] Decode sob demanda: só decodifica enquanto algum processo lê o `/dev/videoN` (`--decode-always` desativa)
- [ ] Tray/autostart
- [ ] Documentação de uso e solução de problemas
- [ ] Matriz de testes: OBS, Chrome, Firefox, Zoom, Teams

## M4 — Futuro

- [ ] Raw 1080p30 quando o link USB 3.0 for confirmado
- [x] NVDEC (`h264_cuvid`/`hevc_cuvid`) opcional na GUI/CLI; latência igual, CPU do host ~2x menor (ver `docs/benchmarks.md`)
- [ ] Áudio (UAC ou fonte virtual no PipeWire)
- [~] High-speed 60/120/240 implementado, mas desabilitado: HAL do S20 FE entrega imagem preta
- [ ] Testar high-speed em outro aparelho/firmware (`HIGH_SPEED_ENABLED=true`)
- [ ] Windows (Media Foundation virtual camera) e macOS
- [ ] Modo UVC nativo via root/configfs (opcional, fora do produto)

---

## Decisões registradas

- Sem root; UVC nativo fica fora do escopo.
- AOA é o transporte principal em USB; o Wi-Fi (TCP direto) cobre o uso sem
  cabo. O adb fica restrito à instalação do APK em desenvolvimento.
- H.264 é o caminho principal em USB 2.0; raw só em resoluções pequenas.
- Teto do S20 FE no Camera2: **1080p30** (120/240 fps só em sessão high-speed restrita).
- v4l2loopback exige root (`pkexec`); script e `modprobe.d`.
- Cada fonte salva na GUI vira uma câmera virtual `Camify (nome)` com `/dev/videoN`
  automático; o módulo é recarregado com todos os rótulos ao iniciar uma fonte
  cujo dispositivo ainda não existe no kernel.
- Rust sem dependências externas no M1 para não depender de crates.io.
