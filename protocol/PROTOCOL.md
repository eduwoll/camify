# Protocolo Camify v1

Transporte: bulk USB direto no modo Android Open Accessory (AOA) **ou** TCP
direto pela rede Wi-Fi. No AOA o host inicia o modo acessório, o app recebe o
fd via `USB_ACCESSORY_ATTACHED` e o `camifyd` faz uma ponte local para a
sessão. No Wi-Fi o app escuta na porta 5000 e o host conecta direto. O fluxo
de bytes é o mesmo nos dois casos: handshake texto, framing binário e
comandos TEXT. Não há adb no runtime.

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
- `modes` é uma lista `WxH@FPS:BITRATE:CODEC` separada por vírgulas. O sufixo
  `#encoder` é escolha local do app; as variantes `#ll10ms`/`#ll5ms` são
  preservadas para a GUI poder manter a seleção de exposição curta.
- `CODEC` é `h264`, `hevc`, `mpeg4` ou `raw`.
- `mode` é o modo ativo no início do stream (mesmo formato da lista e pode
  incluir `#tag` do encoder ou da variante de exposição).
- `codec` é `avc`, `hevc`, `mpeg4` ou `raw` e descreve o modo ativo.
- No modo raw o payload é **NV12 compacto** (sem padding de linha), e o
  `bitrate` anunciado é a banda bruta (`W*H*3/2*FPS*8`).
- HEVC/MPEG-4 usam o mesmo framing de vídeo do H.264 (Annex B ou AVCC/ES);
  o host normaliza e prefixa o CSD em cada keyframe.

## Controle persistente (probe + sessões)

No USB a GUI mantém um `camifyd --control` aberto. O host troca o USB para AOA
com o serial `SERIAL|||probe`; o app lê o marcador, envia o handshake de
capacidades com `probe=1` e **não fecha o fd**: ele fica lendo comandos em
texto puro (uma linha UTF-8 por comando) no mesmo acessório. No Wi-Fi não há
controle persistente: cada `probe`/`start` é uma conexão TCP própria.

```
start camera=1 mode=1920x1080@30:h264
stop
```

- `start …`: sai do modo ocioso e inicia Camera2/MediaCodec na câmera/modo
  pedidos (campo vazio = padrão do app), reutilizando o fd do acessório.
- `stop`: encerra o stream e volta a ler comandos; o acessório e o USB
  continuam em AOA (o app não volta ao MTP).
- Cada sessão começa com um handshake normal (`CAMIFY 1 …`) enviado pelo app
  pelo mesmo fd; a partir daí vale o framing binário deste documento.
- `camifyd --attach` conecta em `127.0.0.1:5000`, envia o `start` e lê o
  handshake/frames pela ponte local do controle. Ele nunca reseta o USB.
- O controle reseta a porta e volta ao MTP só quando ele próprio termina
  (Desconectar ou fim da GUI).

Handshake de capacidades enviado no início do controle (mesmo formato do
probe avulso):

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

- `probe=1` identifica o handshake de capacidades; nenhum frame é transmitido
  antes do primeiro `start`.
- `camera`/`modes` descrevem a câmera padrão (a mesma que o app escolheria
  sem `camera` explícito); `facing` é `front`, `back` ou `external`.
- `modes.<id>` traz a lista completa da câmera `<id>`, com sufixos opcionais
  do app: `#encoder` (removido pelo host ao exibir) ou `#ll10ms`/`#ll5ms`
  (variantes H.264 com exposição manual de 10/5 ms, preservadas na seleção).
- O probe não exige a permissão de câmera; só enumera Camera2 + MediaCodec.
- O `--probe` avulso usa o mesmo handshake e o mesmo serial `...|||probe`,
  mas fecha o fd e reseta a porta ao terminar; serve para diagnóstico.

## Transporte Wi-Fi (TCP direto)

Com o app aberto, o `StreamService` mantém um `ServerSocket` em
`0.0.0.0:5000` enquanto não há AOA. O IP do aparelho aparece na tela do app.
Cada conexão TCP é independente e começa com uma linha de comando UTF-8:

```
probe
start camera=1 mode=1920x1080@30:h264
```

- `probe`: o app envia o handshake de capacidades (mesmo formato da seção
  anterior, com `probe=1`) e fecha a conexão. É o que a GUI usa para montar as
  dropdowns sem abrir a câmera.
- `start …`: o app inicia a captura no modo pedido e envia o handshake normal
  da sessão seguido do framing binário **na mesma conexão**. Campos vazios
  usam o padrão do app.
- Quando o host encerra a sessão (comando TEXT `stop` ou simplesmente fecha a
  conexão), o app para a captura e volta a aceitar novas conexões. Um comando
  novo pode escolher outra câmera/modo.
- O USB tem prioridade: um attach AOA encerra o servidor Wi-Fi. Quando o
  controle/stream USB termina, o app volta a escutar no Wi-Fi.
- O host não usa `--control`/`--attach` no Wi-Fi: `camifyd --probe --host IP`
  consulta as capacidades e `camifyd --host IP` abre uma sessão direta.

Não há PING/PONG obrigatório antes do handshake; depois dele valem os mesmos
frames TEXT/VIDEO/CODEC_CONFIG e o mesmo watchdog de atividade do host.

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
| host→device | `start camera=… mode=…` | comando cru do controle (fora do framing `TEXT`) |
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
O host usa um relógio monotônico (CLOCK_MONOTONIC) para `host_ts_us` e estima o
offset com PING/PONG usando a amostra de menor RTT dos últimos ~60 s (janela
de 30 PONGs), o que acompanha o drift dos relógios:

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
