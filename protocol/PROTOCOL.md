# Protocolo Camify v1

Transporte: TCP sobre `adb forward tcp:5000 tcp:5000` (padrão) ou bulk USB
direto no modo Android Open Accessory (AOA). Nos dois casos o fluxo de bytes é
idêntico: handshake texto, framing binário e comandos TEXT. No AOA o host é
quem inicia o modo acessório e o app recebe o fd via `USB_ACCESSORY_ATTACHED`;
o `camifyd` faz uma ponte local para reaproveitar a mesma sessão.

## Handshake (texto)

Imediatamente após o accept, o dispositivo envia linhas UTF-8 terminadas em `\n`,
encerradas por uma linha vazia:

```
CAMIFY 1
device=SM-G781B
android=13
sdk=33
camera=1
facing=front
cameras=0:Traseira (0),1:Frontal (1)
width=1920
height=1080
fps=30
bitrate=8000000
codec=avc
mode=1920x1080@30:8000000:h264#qcom-hw
modes=1920x1080@30:8000000:h264,1280x720@30:4000000:h264,1920x1080@30:5000000:hevc,1920x1080@30:12000000:mpeg4,960x540@30:186624000:raw,640x480@30:110592000:raw
```

- `cameras` é a lista de câmeras do aparelho no formato `ID:RÓTULO`, separada
  por vírgulas (o rótulo pode conter espaços). Serve para a GUI montar o
  seletor de câmera; o campo `camera` indica a ativa.
- `modes` é uma lista `WxH@FPS:BITRATE:CODEC` separada por vírgulas (sem o
  sufixo `#encoder`; os encoders são escolha local do app).
- `CODEC` é `h264`, `hevc`, `mpeg4` ou `raw`.
- `mode` é o modo ativo no início do stream (mesmo formato da lista, pode
  incluir `#tag` do encoder no app, mas o token enviado ao host não inclui).
- `codec` é `avc`, `hevc`, `mpeg4` ou `raw` e descreve o modo ativo.
- No modo raw o payload é **NV12 compacto** (sem padding de linha), e o
  `bitrate` anunciado é a banda bruta (`W*H*3/2*FPS*8`).
- HEVC/MPEG-4 usam o mesmo framing de vídeo do H.264 (Annex B ou AVCC/ES);
  o host normaliza e prefixa o CSD em cada keyframe.

## Probe de capacidades (sem stream)

Para a GUI popular câmeras e modos antes de iniciar a transmissão, o daemon
roda `camifyd --probe`. Nesse modo o fluxo é invertido: o **host escuta** em
`127.0.0.1:PORTA+1` e o aparelho conecta, usando `adb reverse tcp:PORTA+1
tcp:PORTA+1`. A porta é derivada da porta do stream (5000 → 5001) para não
colidir com o `ServerSocket` do app.

O app recebe o extra `probePort` via `am start` e envia um handshake marcado
com `probe=1`, sem abrir câmera ou encoder e sem entrar no `StreamService`:

```
CAMIFY 1
probe=1
device=SM-G781B
android=13
sdk=33
camera=1
facing=front
modes=1280x720@30:4000000:h264,640x480@30:110592000:raw
cameras=0:Traseira (0),1:Frontal (1)
modes.0=1920x1080@30:8000000:h264#qcom-hw,640x480@30:110592000:raw
modes.1=1280x720@30:4000000:h264#qcom-hw,640x480@30:110592000:raw
```

- `probe=1` identifica o handshake; a conexão é fechada logo após a linha
  vazia e nenhum frame é transmitido.
- `camera`/`modes` descrevem a câmera padrão (a mesma que o app escolheria
  sem `camera` explícito); `facing` é `front`, `back` ou `external`.
- `modes.<id>` traz a lista completa da câmera `<id>`, com o sufixo
  `#encoder` do app (o host normaliza antes de exibir).
- O probe não exige a permissão de câmera; só enumera Camera2 + MediaCodec.
- O host remove o `adb reverse` ao final e imprime as capacidades em linhas
  ` chave : valor` que a GUI interpreta.

## Frame binário

Header fixo de **32 bytes**, little-endian:

| Offset | Tamanho | Campo |
|---|---|---|
| 0 | 4 | magic `CAMI` (0x43 0x41 0x4D 0x49) |
| 4 | 1 | versão = 1 |
| 5 | 1 | tipo |
| 6 | 1 | formato |
| 7 | 1 | flags (bit 0 = keyframe) |
| 8 | 4 | `frame_id` |
| 12 | 8 | `pts_us` (timestamp do sensor, µs) |
| 20 | 2 | largura |
| 22 | 2 | altura |
| 24 | 4 | tamanho do payload |
| 28 | 4 | reservado |

Tipos:

| Valor | Nome | Direção | Payload |
|---|---|---|---|
| 1 | TEXT | ambos | comando UTF-8, ex. `request_keyframe` |
| 2 | VIDEO | device→host | access unit H.264/HEVC/MPEG-4 |
| 3 | CODEC_CONFIG | device→host | CSD H.264/HEVC/MPEG-4 |
| 4 | PING | host→device | 8 bytes: `host_ts_us` |
| 5 | PONG | device→host | 16 bytes: `host_ts_us`, `device_ts_us` |

Formatos: `0` = n/a, `1` = H.264, `2` = NV12, `3` = HEVC, `4` = MPEG-4 Part 2.

CSD (`CODEC_CONFIG`) para HEVC inclui VPS/SPS/PPS (`csd-0`, `csd-1`,
`csd-2`); para MPEG-4 inclui o VOL. O host prefixa o CSD em cada keyframe.

## Comandos de controle (TEXT)

Frames `TEXT` transportam linhas UTF-8 nos dois sentidos:

| Direção | Comando | Efeito |
|---|---|---|
| host→device | `request_keyframe` | pede um IDR imediato |
| host→device | `rate=N` | limita o envio a N fps (0 = sem limite) |
| host→device | `pause=N` | descarta vídeo por N ms para drenar o link |
| host→device | `link=BYTES` | informa a banda estimada do link |
| host→device | `stop` | encerra a transmissão no app (GUI parou) |
| device→host | `stopped` | o app encerrou a transmissão; o daemon deve parar |

O `stop` é enviado quando o daemon encerra de forma deliberada (botão Parar,
Ctrl+C, reset do v4l2, troca de modo ou saída da GUI). Quedas de cabo não usam
`stop`: o app continua ativo e o daemon reconecta.

## Conversão para o decoder

O encoder do MediaCodec em alguns aparelhos (Qualcomm/Samsung) emite Annex B
(`00 00 00 01`), outros emitem AVCC (tamanho de 4 bytes). O host detecta e
normaliza para Annex B, e prefixa o CSD em cada keyframe. Para HEVC o host usa
`ffmpeg -f hevc`; para MPEG-4, `ffmpeg -f mpeg4`. Isso torna o
stream resiliente a reconexões e reinícios do decoder.

## Relógios e latência

`pts_us` está na base de `SystemClock.elapsedRealtimeNanos()` (CLOCK_BOOTTIME),
em µs. O app converte o PTS do MediaCodec (CLOCK_MONOTONIC) e o timestamp do
ImageReader para essa base. O PONG devolve `device_ts_us` na mesma base.
O host estima o offset com PING/PONG usando a amostra de menor RTT:

```
offset = host_recv_us - (device_ts_us + rtt_us/2)
latência = host_now_us - pts_us - offset
```

## Backpressure

O dispositivo usa fila limitada (64 frames) e descarta frames quando o socket
não acompanha. Vídeo nunca é retransmitido.

## Compatibilidade

O mesmo framing é usado no modo raw NV12 (formato 2) sem qualquer alteração de
header. O host decide o sink (decode ou escrita direta) pelo campo `format`.
