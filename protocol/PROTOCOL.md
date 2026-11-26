# Protocolo Camify v1

Transporte: TCP sobre `adb forward tcp:5000 tcp:5000` (M1). O app escuta em
`127.0.0.1:5000`; o host conecta. Em fases futuras o mesmo framing roda sobre
AOA bulk.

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
width=1920
height=1080
fps=30
bitrate=8000000
codec=avc
mode=1920x1080@30:8000000:h264
modes=1920x1080@30:8000000:h264,1280x720@30:4000000:h264,960x540@30:186624000:raw,640x480@30:110592000:raw
```

- `modes` é uma lista `WxH@FPS:BITRATE:CODEC` separada por vírgulas.
- `CODEC` é `h264` ou `raw`.
- `mode` é o modo ativo no início do stream (mesmo formato da lista).
- `codec` é `avc` ou `raw` e descreve o modo ativo.
- No modo raw o payload é **NV12 compacto** (sem padding de linha), e o
  `bitrate` anunciado é a banda bruta (`W*H*3/2*FPS*8`).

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
| 2 | VIDEO | device→host | access unit H.264 (Annex B ou AVCC) |
| 3 | CODEC_CONFIG | device→host | CSD H.264 (Annex B ou AVCC) |
| 4 | PING | host→device | 8 bytes: `host_ts_us` |
| 5 | PONG | device→host | 16 bytes: `host_ts_us`, `device_ts_us` |

Formatos: `0` = n/a, `1` = H.264 AVCC, `2` = NV12.

## Conversão para o decoder

O encoder do MediaCodec em alguns aparelhos (Qualcomm/Samsung) emite Annex B
(`00 00 00 01`), outros emitem AVCC (tamanho de 4 bytes). O host detecta e
normaliza para Annex B, e prefixa o CSD (SPS/PPS) em cada keyframe. Isso torna o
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
