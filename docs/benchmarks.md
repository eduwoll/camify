# Benchmarks

Preenchido a cada fase. Host de referência: Linux Mint 22.3, kernel 6.8,
xHCI USB 3.0 5 Gbps (Ivy Bridge), GTX 1060.

## M0 — medições iniciais

| Item | Valor | Observação |
|---|---|---|
| Aparelho | SM-G781B (Galaxy S20 FE 5G) | Android 13, Snapdragon 865 |
| Link USB | 480 Mbps | `bcdUSB 2.10`, cabo/porta USB 2.0 |
| Throughput ADB | 24,4 MB/s | 400 MB via `adb exec-out` |
| 1080p no Camera2 | 30 fps | `minFrameDuration` 33,3 ms |
| 60 fps | inexistente | só high-speed 120/240 |
| Raw 1080p30 NV12 | 93 MB/s | não cabe em USB 2.0 |
| Raw 720p30 NV12 | 27,6 MB/s | acima do medido |
| Raw 640x480@30 NV12 | 13,8 MB/s | cabe |

## M1 — H.264 1080p30

Pipeline completo validado em 2026-11-26 (S20 FE → ADB → camifyd → decode).

| Métrica | 1080p30 | 720p30 |
|---|---|---|
| Bitrate medido | 8,0–8,9 Mbps | 4,3–4,4 Mbps |
| fps no host | 29–31 | 30 |
| Frames decodificados | 237–292 de 239–294 | 238 de 240 |
| Quedas | 0 | 0 |
| Latência sensor→host p50 | 43–59 ms | 54 ms |
| Latência sensor→host p95 | 49–66 ms | 58–60 ms |
| `enc_lat` no aparelho | 55–59 ms | 51–59 ms |
| Overhead USB+adb | ~3 ms | ~2 ms |
| CPU de decode (1 thread) | ~22–25 ms/frame | ~10 ms/frame |

Observações:

- O gargalo é o pipeline da câmera/encoder no aparelho (~52–59 ms a 30 fps).
  O USB 2.0 adiciona apenas ~3 ms; o bitrate de 8 Mbps usa ~4% do link.
- `enc_lat` mede `nanoTime() - pts` no momento em que o buffer sai do encoder.
- `-fflags nobuffer` no ffmpeg descartava quase todos os frames e foi removido.
- O encoder da Samsung emite Annex B; o host aceita Annex B e AVCC.
- O host descarta P-frames até o primeiro keyframe com CSD, permitindo conectar
  no meio de um GOP sem travar o decoder.

## Tuning testado (sem ganho)

| Tentativa | Resultado |
|---|---|
| `KEY_LATENCY=0` | ignorado (output format reporta -1) |
| Exposição manual 10 ms + ISO 800 | latência idêntica; imagem mais escura |
| `TEMPLATE_RECORD` em vez de `TEMPLATE_PREVIEW` | sem mudança |

Conclusão daquele ensaio: os ~55 ms pareciam buffering fixo do HAL/encoder.
A reavaliação instrumentada de 2026-11-28 mostrou que a exposição curta reduz
sim esse tempo; ver a seção específica abaixo.

## HEVC/MPEG-4 no A57 (2026-11-26)

| Codec | Encoder | Resolução | Bitrate | p50 | Decode host |
|---|---|---|---|---|---|
| H.264 | `c2.exynos.h264.encoder` | 1080p30 | 8 Mbps | ~110–127 ms | ~21 ms |
| HEVC | `c2.exynos.hevc.encoder` | 1080p30 | 5,2 Mbps | **~104 ms** | ~24 ms |
| MPEG-4 | `c2.android.mpeg4.encoder` | **176x144@30** | ~0,3 Mbps | ~102–129 ms | — |

O A57 (Android 17/Exynos) expôs H.264, HEVC e raw; o MPEG-4 só existe em
software e o encoder anuncia largura/altura máximas de 176x144 (QCIF). Testar
640x480 falha na configuração com `BAD_VALUE`, então a dropdown usa o maior
tamanho que o encoder aceita de fato — útil apenas para validar o caminho
MPEG-4, não para webcam. O fallback de tamanhos fica em `Capabilities.kt`.
HEVC ficou com latência ligeiramente menor e 35% menos bitrate que H.264.

## HEVC e MPEG-4 (2026-11-26)

S20 FE, front camera, sink fixo 1080p, viewer GStreamer `sync=false`.

| Codec | Encoder | Resolução | Bitrate | p50 | Decode host |
|---|---|---|---|---|---|
| H.264 | `qcom-hw` | 1920x1080@30 | 8 Mbps | ~65 ms | ~20 ms |
| HEVC | `qcom-hw` | 1920x1080@30 | 5 Mbps | ~89 ms | ~21 ms |
| MPEG-4 | `qcom-hw` (`mpeg4sw`) | **640x480@30** | 1–3 Mbps | ~117 ms | ~12 ms |

- MPEG-4 só expôs 640x480 no S20 FE (AOSP/Qualcomm); não há 1080p.
- O encoder MPEG-4 não marca keyframes de forma confiável; o daemon passou a
  enviar todos os frames após o VOL.
- O muxer rawvideo em modo CFR parava após 3 frames com MPEG-4; o daemon usa
  `-fps_mode passthrough` e remove probesize/analyzeduration no demuxer `m4v`.
- HEVC funciona bem; H.264 continua com a menor latência; HEVC reduz bitrate.
- MPEG-4 fica como modo experimental/compatibilidade, não recomendado.

## Encoders na dropdown (2026-11-26)

Cada modo H.264 aparece uma vez por encoder AVC compatível:

```
1920x1080@30 H.264 (8 Mbps) · qcom-hw
1920x1080@30 H.264 (8 Mbps) · aosp-sw
```

- `qcom-hw` = `OMX.qcom.video.encoder.avc` (hardware);
- `aosp-sw` = `c2.android.avc.encoder` (software).

No S20 FE, o software funcionou em 1080p30 mas com `enc_lat` ~95–106 ms,
contra ~60–75 ms do hardware. O hardware continua o padrão; o software serve
para comparação/diagnóstico. O handshake do protocolo continua enviando apenas
o token único de transporte, sem duplicar por encoder.

## Rate cap por link (2026-11-26)

O host calcula o fps máximo para raw a partir da banda do link e do tamanho do
frame:

```
cap = (40 MB/s / (W*H*3/2)) * 0,9
```

- 720p: 28 fps → 38,7 MB/s, abaixo do link;
- 1080p: 12 fps → 37,3 MB/s;
- 640x480: 30 fps (sem cap).

O app usa um token bucket e descarta o excedente uniformemente, sem encher
adb/TCP e **sem pausas**. Medição com 720p30 raw no A57:

| Cenário | p50 | Observação |
|---|---|---|
| app→host, sem viewer | ~108 ms | 28 fps, 0 quedas |
| com viewer (`-framedrop`, max_buffers=2) | ~160 ms | viewer adiciona ~50 ms |
| 720p24 raw | ~145 ms | sem cap, mais suave |

O `pause=500` continua como último recurso se a idade passar de 250 ms.

## Flow control de frames raw (2026-11-26)

Quando um frame chega com idade >250 ms, o host envia `pause=500` pelo canal de
controle. O app para de enviar vídeo por 500 ms e limpa o slot; o host lê e
descarta o backlog de adb/TCP. Depois o stream volta no ritmo do link.

Teste de 720p30 raw por 30 s (link ~40 MB/s, modo pede 41,5 MB/s):

- p50 ficou **180–208 ms**, em vez de crescer para 327 ms+;
- pausas a cada ~10 s (idade 250 ms), com fps caindo para 15–17 durante a
  drenagem e voltando a ~29;
- `pause 500ms (drenando link)` no log do app;
- `[flow] frame com 250 ms; pausando 500 ms` no daemon;
- 24 fps raw continua sem pausas e com p50 ~145 ms (mais suave).

O mecanismo é só para raw (frames independentes); H.264 não pode descartar
P-frames.

## 720p raw: 30 fps x 24 fps (2026-11-26)

| Modo | Banda | fps | p50 | Comportamento |
|---|---|---|---|---|
| 1280x720@30 raw | 41,5 MB/s | ~29 | 327 ms e subindo | satura o USB 2.0; backlog em adb/TCP |
| 1280x720@24 raw | 33,2 MB/s | 24 | **145 ms estável** | cabe no link; fila 0 |

O link USB 2.0 do A57 entrega ~40 MB/s. Em 30 fps o modo pede 41,5 MB/s;
o excedente enche os buffers de adb/TCP e a latência cresce. O descarte no
host não drena esses buffers. Em 24 fps (33,2 MB/s) sobra margem, a latência
estabiliza e não há quedas. Em USB 3.0, 30/60 fps raw são viáveis.

## Raw em todas as resoluções (2026-11-26)

- O app lista **todos** os tamanhos `YUV_420_888` da câmera até 1920x1080
  (no A57: 1080p, 1920x886, 1440x1080, 1232x1008, 1088x1088, 720p, 960x720,
  720x480, 640x480, 640x360, 352x288, 320x240). Acima de 1080p fica de fora
  por segurança de memória/CPU.
- O host envia `link=<bytes/s> speed_mbps=<...>`; para USB 2.0 usamos uma
  estimativa conservadora de **25 MB/s**. A UI mostra um aviso quando a banda
  prevista do raw escolhido excede esse valor.
- Medição de 1080p raw no A57: **13,8 fps**, ~343 Mbps, p50 **270 ms** — o
  aviso se confirma na prática.
- 720p raw fica em ~29–30 fps e p50 ~124–176 ms (dependendo da fila).

## Troca de câmera em runtime (2026-11-26)

- H.264: a sessão Camera2 é trocada no mesmo encoder/socket (`cameraGen`
  invalida callbacks antigos; keyframe é pedido ao reconectar a sessão).
- Raw: apenas o source é recriado; `FrameSender`/socket permanecem.
- O host **não reconecta**; aparece um vale de ~4–6 fps por ~1 s e depois
  volta a 30 fps. O daemon recebe `TEXT camera=<id> facing=<...>`.
- Exige que a nova câmera suporte o modo ativo; caso contrário o serviço
  recusa e mantém a câmera atual.
- Testado no A57: 1→0→1 em 1080p30 H.264 e 1→0 em raw 640x480, 0 quedas,
  mesma sessão TCP.

## 720p raw no A57 (2026-11-26)

| Métrica | Valor |
|---|---|
| Modo | 1280x720@30 raw NV12 |
| Banda exigida | 41,5 MB/s (332 Mbps) |
| Banda medida | ~40 MB/s (320 Mbps) |
| fps no host | 30,5 |
| Banda medida | ~336 Mbps (~42 MB/s) |
| p50 sensor→host | **~124 ms** |
| p95 | ~126 ms |
| `send_lat` no aparelho | 86–90 ms |
| Fila no app | 0 |
| Quedas | 0 |

O app agora usa **slot único** (o frame mais novo sobrescreve o anterior) e
descarta vídeo que esperou mais de 1,5 intervalo de frame; CSD/PONG ficam numa
fila de controle separada. Antes, com fila FIFO, a latência crescia para
176–243 ms. Ainda assim o 720p raw (~124 ms) não bate o H.264 1080p no A57
(~106 ms + 15 ms de decode). 720p raw só compensa em USB 3.0.

## Enumeração de modos (2026-11-26)

Os modos agora são derivados de `StreamConfigurationMap.getOutputMinFrameDuration`
+ `CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES` + `VideoCapabilities`. A lista inclui
60 fps quando o aparelho expõe 60 fps no caminho normal do Camera2.

No S20 FE a lista continua:

```
1920x1080@30 H.264 (8 Mbps)
1280x720@30 H.264 (4 Mbps)
640x480@30 H.264 (2 Mbps)
640x480@30 raw (13.8 MB/s)
```

Não há 60 fps porque o Camera2 do aparelho limita o stream normal a 30 fps; os
modos 120/240 são sessões high-speed restritas e não entram na lista.

## Sink fixo 1920x1080 (2026-11-26)

O `/dev/video10` agora é sempre 1920x1080 NV12. Modos menores são escalados
pelo daemon (ffmpeg `scale` + letterbox para manter proporção).

| Origem | Caminho | Sensor→host p50 | Decode/escala |
|---|---|---|---|
| 1080p30 H.264 | decode | ~58 ms | ~22 ms |
| 720p30 H.264 | decode + scale | ~62 ms | ~27 ms |
| 640x480@30 raw | scale (letterbox) | ~75 ms | ~4 ms |

Trocar 1080p → raw 640x480 → 720p com o ffplay aberto manteve o mesmo processo
e o mesmo formato de sink, sem quebrar a imagem.

## Troca de modo em runtime (2026-11-26)

- `camifyd --mode 640x480@30:raw` com o app em H.264: troca em ~0,5 s
  (`set_mode ok`), fecha o socket, o daemon reconecta e recebe handshake raw.
- O inverso (`--mode 1920x1080@30:h264`) também funciona.
- A câmera frontal é preservada na troca (`camera=1`).
- `am start` precisa de `FLAG_ACTIVITY_SINGLE_TOP` (0x20000000) para cair em
  `onNewIntent`; sem isso o pedido de modo era ignorado.
- Reenviar o mesmo modo é idempotente (log `modo já ativo`), sem loop.

## Modo raw NV12 (2026-11-26)

S20 FE expõe raw 640×480 (960×540 não está na lista de `YUV_420_888`).

| Métrica | 640×480@30 raw | 1920×1080@30 H.264 |
|---|---|---|
| fps | 30 | 30 |
| Banda | 110–113 Mbps | 8–9 Mbps |
| `send_lat` no aparelho | 57–60 ms | 55–58 ms |
| p50 sensor→host | 72–74 ms | 56–59 ms |
| Decode no host | nenhum | ~22 ms |
| Glass-to-glass estimado | ~73 ms | ~80 ms |

O frame raw de 460.800 bytes leva ~15 ms para atravessar o ADB/USB 2.0
(24 MB/s). Por isso o ganho de latência sobre o H.264 é pequeno, com qualidade
muito menor. O H.264 1080p continua sendo o padrão; o raw fica como opção de
baixa latência e para links USB 3.0 no futuro.

## Sink v4l2loopback (2026-11-26)

- Módulo: `v4l2loopback video_nr=10 card_label=Camify exclusive_caps=1 max_buffers=2`.
- A GUI de fontes recarrega o módulo com `video_nr=10,11,…` e
  `card_label=Camify (nome),…` (um `/dev/videoN` por fonte salva); o caminho
  v4l2 deixou de ser configurável.
- Formato anunciado: `nv12 1920x1080` (confirmado por `ffmpeg -list_formats`).
- `ffmpeg` capturou 1 frame → PNG 1920x1080 válido (imagem real da câmera).
- GStreamer (`v4l2src num-buffers=30 ! fakesink`) consumiu 30 buffers sem erro.
- Após um kill do daemon durante a escrita, o loopback pode ficar sem CAPTURE;
  recarregar o módulo resolve. Evitar matar o daemon no meio de um capture.
- Bugs encontrados e corrigidos:
  * `struct v4l2_format` precisa da união no offset **8** (padding de 4 bytes);
    com offset 4 o kernel lia `1080x8192`.
  * `-fflags nobuffer` no ffmpeg descartava os frames.
  * Samsung emite Annex B; o host aceita Annex B e AVCC.
- A imagem sai girada 90° quando o celular está em pé. Montar na horizontal
  resolve; rotação no host/app fica para o M2.

## Faixa de cores: H.264 vs raw (2026-11-27)

Sintoma no S20 FE: o raw parecia mais saturado/contrastado que o H.264.

- Causa: o raw entrega `YUV_420_888` do Camera2 em faixa completa (JFIF,
  0–255) direto no sink, que anuncia `V4L2_COLORSPACE_SRGB` (full range). O
  encoder do S20 FE emite H.264 em faixa limitada (VUI `color_range=tv`,
  BT.709) e o `ffmpeg` decodificava para NV12 sem expandir.
- Medição do stream: raw Y 5–207; H.264 decodificado Y 15–200. O croma do
  H.264 ficava em ~224/255 do raw (3,9 vs 4,4 de raio médio), exatamente a
  compressão de faixa limitada.
- Correção: `lutyuv` no decode (`desktop/crates/camify-cli/src/ffmpeg.rs`)
  expande Y (16–235) e croma (16–240) para 0–255 antes do sink. `scale`
  custava ~11 ms/frame e `colorspace` (matriz BT.709→601) ~70 ms/frame em
  1080p; o LUT custa ~4 ms.
- Resultado no sink: H.264 agora Y 0–255 e croma 10,0, igual ao raw
  (10,0–10,8). Decode ficou em ~20 ms/frame e p50 ~70 ms, sem regressão.
- A matriz BT.709 do H.264 não é convertida para BT.601 (diferença média de
  ~1/255 em RGB); o problema visível era a faixa. O LUT assume faixa
  limitada — se algum encoder emitir full range, os extremos saturam.

## AOA vs ADB (2026-11-27)

Transporte AOA (hoje o único) implementado no `camifyd` usando usbfs do Linux
direto (`USBDEVFS_*`, sem libusb/crates). A medição com ADB é histórica; o
caminho ADB foi removido do runtime. O host envia as strings do
acessório (`SEND_STRING`, 52), inicia com `ACCESSORY_START` (53) e bombeia os
endpoints bulk 0x81/0x01 para a mesma sessão de `127.0.0.1:5000`.

Medição no S20 FE, USB 2.0, mesmo modo (1080p30 H.264 8 Mbps, câmera frontal),
`--dry-run` (decode + descarte), amostras de `[stats]`:

| Transporte | fps | Mbps | p50 | p95 | decode | rtt |
|---|---|---|---|---|---|---|
| AOA | 30,0 | 8,0 | 85,0 ms | 90,6 ms | 18,4 ms | 0,9 ms |
| ADB | 30,1 | 8,1 | 84,1 ms | 91,0 ms | 18,4 ms | 1,8 ms |

- A latência sensor→host é **equivalente** (diferença < 1 ms, dentro do
  ruído): o gargalo é o pipeline do celular (captura + encoder) e o decode
  no ffmpeg, não o transporte.
- O RTT do PING/PONG cai pela metade (~1,8 → 0,9 ms), como esperado por não
  passar pelo `adb forward`.
- O AOA não mudou fps, bitrate ou quedas.
- Observações de campo:
  * O Samsung pede confirmação para abrir o app do acessório na primeira
    conexão; marcar "Sempre abrir" evita o diálogo nas seguintes.
  * O PID `18d1:2d01` mantém o adb disponível para depuração; o runtime não
    depende dele. `2d00` é só acessório. O reset da porta no fim da sessão
    devolve o MTP.
  * Câmera e modo vão no serial do descritor (`serial|camera|mode`), então o
    host escolhe o modo sem adb; trocar modo/câmera durante o AOA ainda não é
    suportado (pare e inicie de novo).
  * A interface 0 precisa ser reclamada (`USBDEVFS_CLAIMINTERFACE`) antes do
    bulk; sem isso o kernel avisa e o OUT pode fechar a sessão.

## NVDEC (GPU Nvidia) vs CPU (2026-11-27)

Decode opcional via NVDEC (`--decoder nvdec`, GUI em **Decodificador**),
usando os decoders `<codec>_cuvid` do ffmpeg. O frame é baixado para NV12 na
memória do sistema porque o filtro de faixa e o `v4l2loopback` rodam em CPU.

Host: GTX 1060 3GB (Pascal), driver 580.178.04, ffmpeg 6.1.1, S20 FE por AOA
USB 2.0, câmera frontal, `--dry-run` (decode + descarte), 16 s por amostra.
Valores estáveis das linhas `[stats]` (média das últimas amostras):

| Codec / modo | Decoder | fps | Mbps | p50 | p95 | CPU do ffmpeg |
|---|---|---|---|---|---|---|
| H.264 1080p30 | CPU | 30,0 | 8,9 | 85,7 ms | 92,0 ms | **19,2 ms** |
| H.264 1080p30 | NVDEC | 30,0 | 9,0 | 86,6 ms | 91,7 ms | **9,2 ms** |
| HEVC 1080p30 | CPU | 30,0 | 5,2 | 85,9 ms | 90,6 ms | **24,6 ms** |
| HEVC 1080p30 | NVDEC | 30,0 | 5,2 | 86,2 ms | 91,0 ms | **9,1 ms** |
| raw 640x480@30 | — (sem decode) | 30,0 | 110,6 | 93,0 ms | 96,4 ms | — |
| MPEG-4 640x480@30 | NVDEC | 30,0 | 1,9 | ~114 ms | 164–214 ms | 10,5 ms |

- **A latência sensor→host não melhora** (p50 +0,3–0,9 ms, dentro do ruído).
  O gargalo continua sendo captura+encoder no celular (~55 ms) e o intervalo
  de frame de 33 ms; o decode já estava fora do caminho crítico.
- O **CPU do host por frame cai ~2x** (19,2 → 9,2 ms em H.264; 24,6 → 9,1 ms
  em HEVC). O valor restante é o download do frame + `lutyuv` + saída raw;
  o decode em si roda na GPU.
- `decode` no `[stats]`/GUI é o tempo de CPU do processo ffmpeg
  (`utime+stime`), não o tempo na GPU. Com NVDEC ele mede só o trabalho de
  CPU ao redor do decode; não use essa coluna como latência.
- O NVDEC abre `/dev/nvidia0` e `/dev/nvidia-uvm` (confirmado por
  `/proc/<ffmpeg>/fd`), então o decode é de fato na GPU. O `nvidia-smi` desta
  GTX 1060 não expõe utilização do engine NVDEC (`utilization.gpu` fica em
  ~3%, limitado pelo resto do pipeline).
- No início da sessão o NVDEC tem picos de p95 (100–159 ms) para alocar as
  superfícies CUDA; em ~1 s estabiliza nos valores da tabela.
- MPEG-4 usa o encoder de software do celular (640x480), então a latência é
  dominada pelo aparelho; o `mpeg4_cuvid` funciona, mas o modo não serve para
  webcam.
- O `cuvid` entrega DTS fora de ordem (os frames saem na ordem certa) e o
  muxer rawvideo imprime um aviso por frame. O daemon filtra só essa mensagem
  e resume no fim da sessão (`N aviso(s) de DTS fora de ordem suprimido(s)`),
  para não inundar o log da GUI.
- Recomendação: manter **CPU** como padrão (menos dependências e mesma
  latência). Usar `nvdec` quando o host estiver com a CPU ocupada (jogos,
  várias instâncias, notebooks) ou para reduzir consumo; em máquinas sem
  Nvidia/ffmpeg com cuvid a sessão falha com erro do ffmpeg.

## Instrumentação por estágio (2026-11-27)

O daemon passou a medir a latência em quatro pontos e imprime uma linha
`[lat]` a cada 2 s, separada do `[stats]` para não quebrar o parser da GUI:

```
[lat] chegada p50  ... | ffmpeg p50 ... | escrita p50 ... | total p50 ...
```

- `chegada`: imediatamente depois de ler o frame do USB/TCP, **antes** de
  converter para Annex B ou entregar ao ffmpeg/sink. É o `lat` do `[stats]`,
  agora sem o custo de handoff do processamento.
- `ffmpeg`: do `write()` no stdin do ffmpeg até a leitura do NV12 no stdout
  (decode + filtros + pipe). Fica `--` no raw direto, que não usa ffmpeg.
- `escrita`: duração do `write()` no `v4l2loopback` (≈0 no `--dry-run`).
- `total`: do PTS do sensor até o frame escrito no sink. É a melhor
  aproximação de glass-to-glass disponível sem câmera externa.

A correlação entrada/saída do ffmpeg usa uma fila de marcas (capacidade 240);
se a saída deixar de acompanhar a entrada, as marcas antigas são descartadas.

O relógio do host passou a ser `CLOCK_MONOTONIC` (via `Instant`), imune a
ajustes de NTP, e o offset PING/PONG usa a amostra de menor RTT dos últimos
30 PONGs (~60 s), em vez do mínimo histórico. Isso acompanha o drift entre o
`CLOCK_BOOTTIME` do celular e o host em sessões longas; antes o offset podia
ficar congelado e distorcer o `p50` em dezenas de ms.

A medição anterior (p50 de chegada) era registrada **depois** de escrever no
ffmpeg/sink; os números deste documento podem incluir esse handoff. Refaça as
comparações com a linha `[lat]` antes de concluir qual etapa otimizar.

## High-speed (2026-11-27) — bloqueado no S20 FE

O app implementa o caminho constrained high-speed (60/120/240, H.264/HEVC)
e o host aceita fps > 60, mas neste S20 FE (SM-G781B, Android 13) o HAL
entrega **frames pretos** em todos os modos high-speed testados
(60/120/240, frontal e traseira, com e sem encoder).

Diagnóstico:

- A sessão configura e entrega 120/240 fps; o encoder recebe frames, mas o
  payload fica em 144–272 B/frame (imagem preta/constante).
- O capture result mostra exposição/ISO manuais aplicados
  (ex.: 4,16 ms/ISO 800) e o log do ISP repete
  `CamX ... ComputeNeutralPoint() Input WB gain is 0`.
- Testes com exposição/ISO manuais, `CONTROL_AWB_MODE_OFF` +
  `COLOR_CORRECTION_GAINS`, preview-only (`SurfaceTexture`), ponte GL
  câmera→surface do encoder e 60 fps deram o mesmo resultado.
- O log do HAL também mostra `Camera3-OutputStream ... frame dropped ...
  buffer error` e `FpsStats ... invalid=N`.
- O modo high-speed responde (callbacks de captura a 120 fps), mas a
  imagem continua preta: a falha está no caminho ISP/high-speed do HAL,
  não na surface do encoder.

Conclusão: não é exposição nem surface; é limitação do HAL/firmware. Os
modos high-speed ficaram **desabilitados por padrão**
(`HIGH_SPEED_ENABLED=false` em `Capabilities.kt`). O código (sessão
constrained + ponte GL + ajuste do host para fps > 60) fica para testar em
outro aparelho/firmware.

As medições de latência obtidas nesses testes (chegada ~30 ms, total
~52 ms em 720p120) foram medidas sobre frames pretos e **não valem** como
benchmark de imagem; não use esses números para comparar com 30 fps.

## Exposição curta e divisão captura/encoder (2026-11-28)

S20 FE, câmera frontal, 1080p30 H.264 `OMX.qcom.video.encoder.avc`, AOA,
`--dry-run`. Novos logs do app separam o resultado do Camera2 (`cap_done`) da
saída do encoder (`enc_lat`). Todas as sessões ficaram em 30 fps, sem quedas e
com o slot de envio vazio. As medições foram feitas na mesma cena, em execuções
consecutivas; pequenas variações entre rodadas continuam existindo.

| Exposição / ISO | `cap_done` | `enc_lat` | Chegada p50 no host |
|---|---:|---:|---:|
| AE, 29,99 ms / ISO 5237 | 68–73 ms | 76–82 ms | ~80 ms |
| Manual, 10 ms / ISO 3200 | 48–52 ms | 56–59 ms | **58,6–60,5 ms** |
| Manual, 5 ms / ISO 3200 | 43–47 ms | 51–55 ms | **53,8 ms** |

- Na baseline, o resultado do Camera2 já carrega quase todo o atraso: o encoder
  acrescenta apenas ~9 ms. O USB, o writer e a cópia do access unit não são o
  gargalo.
- 10 ms removeu aproximadamente **20–22 ms** e 5 ms aproximadamente **26 ms**
  da latência de chegada. O ganho é real no timestamp do sensor, não uma mudança
  de relógio ou de ponto de medição.
- O custo é fotográfico: AE e ISO ficam manuais. Conforme a iluminação, a imagem
  pode ficar sub/superexposta e com mais ruído. O AE automático continua sendo
  o padrão.
- O app oferece as variantes opt-in `1920x1080@30:h264#ll10ms` e `#ll5ms` no
  probe/GUI e pelo `camifyd --mode`. `ll10ms` é o compromisso recomendado;
  `ll5ms` é o modo mais agressivo. As variantes usam ISO 12.800 e 32.000,
  respectivamente, para não deixar a cena de teste subexposta; isso aumenta o
  ruído e pode superexpor ambientes claros. Na validação final pelos
  identificadores selecionáveis, o modo automático ficou em ~81 ms, `ll10ms`
  em ~60–61 ms e `ll5ms` em ~55–56 ms; o AE do modo padrão permaneceu em
  29,99 ms.

Testes que **não** reduziram a latência nessa mesma rodada:

| Tentativa | Resultado |
|---|---|
| `vendor.qti-ext-enc-low-latency.enable=1` | chave chegou ao input format; p50 ~79,7 ms |
| `operating-rate=60` (captura/encode a 30) | p50 ~79,5 ms |
| `NOISE_REDUCTION_MODE_OFF` + `EDGE_MODE_OFF` | p50 ~79,4 ms; não compensa perder qualidade |
| 1280x720 com AE | p50 ~76 ms; ganho pequeno frente à perda de resolução |
| 640x480 com AE | p50 ~82 ms; pior que 1080p nessa condição |

O stream use case `VIDEO_CALL` (API 33) poderia otimizar o pipeline em outros
aparelhos, mas este HAL não anuncia `REQUEST_AVAILABLE_CAPABILITIES_STREAM_USE_CASE`.
Ele não é uma opção no S20 FE atual.

## Wi-Fi (TCP direto)

O transporte Wi-Fi foi implementado, mas **ainda não há medições** de
latência/throughput nesta máquina. O caminho é o mesmo depois da chegada do
frame (ffmpeg/sink); a diferença fica no link (Wi-Fi do roteador, retransmissão
e jitter). O host assume 100 Mbps (~12,5 MB/s) para o rate cap do raw e para o
aviso no app. Registre aqui os valores ao medir com o S20 FE.

## Pendente

- Sink `v4l2loopback` (carregado com `pkexec`).
- Glass-to-glass físico (câmera de 240 fps ou LED + fotodiodo).
- Comparação de tuning do encoder (`latency=0`, `TEMPLATE_RECORD`, operating rate).
- Medir `[lat]` no S20 FE em `--dry-run` e com sink real; reavaliar NVDEC
  pela latência de **saída** (`total`), não só pela chegada.
- Testar high-speed em outro aparelho/firmware (no S20 FE o HAL entrega
  imagem preta; modos desabilitados por padrão).

