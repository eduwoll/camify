# Camify

Transforma um Android em webcam USB com foco em baixa latência.

- **Android**: captura Camera2 → encoder H.264 por hardware → USB bulk (AOA).
- **Desktop Linux**: daemon Rust recebe os frames, decodifica e publica em
  `v4l2loopback`, que aparece como webcam para OBS, Chrome, Firefox, Zoom etc.

## Estado atual

Estado atual: **H.264/HEVC/MPEG-4/raw sobre USB 2.0 via AOA**, sem adb no
runtime (descoberta, probe, controle e vídeo pelo próprio USB). O adb é usado
apenas para instalar o APK durante o desenvolvimento.

## Requisitos

- Android 11+ com suporte a USB Accessory (testado em Galaxy S20 FE 5G, Android 13)
- Permissão de escrita no `/dev/bus/usb` (grupo `plugdev`/regra udev do Android)
- Linux com `v4l2loopback` (o módulo precisa ser carregado com `pkexec`)
- `adb` apenas para instalar o APK em desenvolvimento; o runtime não usa adb
- `ffmpeg` no host
- Rust stable e JDK 17 para compilar

## Uso rápido

```bash
# 1. câmera virtual
./scripts/v4l2loopback.sh          # usa pkexec; mostra o comando se necessário

# 2. app Android
./scripts/build-android.sh
./scripts/install-android.sh

# 3. daemon (AOA: o app é aberto pelo acessório USB)
cd desktop && cargo run -p camify-cli -- --v4l2 /dev/video10
```

O app Android é somente um painel de status/estatísticas: quem inicia, para,
escolhe a câmera e troca o modo é a GUI desktop (ou o `camifyd` com
`--camera`/`--mode` no serial do acessório).

Para escolher câmera/modo pelo desktop (o app é reiniciado com a escolha):

```bash
camifyd --camera 0 --mode 1920x1080@30:h264
camifyd --mode 640x480@30:raw      # menor latência / menor qualidade
camifyd --mode 1920x1080@30:h264   # padrão
```

## GUI desktop

Forma mais rápida — verifica o ambiente, cria o `v4l2loopback` se faltar,
confere o USB/AOA, compila o que faltar e abre a GUI:

```bash
./scripts/init.sh            # --no-build para não recompilar, --check só verifica
```

Manualmente:

```bash
cd desktop
cargo build --release -p camify-cli -p camify-gui
./target/release/camify-gui
```

A janela mostra os aparelhos USB que suportam AOA, caminho v4l2, modo,
botões Iniciar/Parar, Abrir viewer, cards de fps/bitrate/latência/drops e o
log do daemon.

Câmera e modo são apenas selecionáveis. Clique em **Sondar** para consultar
as câmeras e os formatos com `camifyd --probe` (pelo acessório, sem iniciar o
stream); o app abre no celular durante a sondagem, mas a câmera não é ligada.
Sem sondar, o primeiro **Iniciar** usa o modo padrão e a dropdown é preenchida
pelo handshake da sessão. Trocar a câmera ou o modo com a
transmissão ativa reinicia o streaming automaticamente: a câmera abre no modo
padrão dela e o modo escolhido é aplicado em seguida. Iniciar e Parar
controlam também o app no celular: parar na GUI encerra a transmissão lá, e se
o app encerrar sozinho (erro ou ação na notificação) o daemon também para.

Para depurar a sondagem sem abrir a GUI:

```bash
cd desktop
cargo run --release -p camify-cli -- --probe --device R58M123ABC
```

O probe abre o app no celular só para enumerar Camera2 + MediaCodec; nenhum
serviço de câmera é iniciado.

### Transporte AOA (único)

O transporte é o **AOA** (Android Open Accessory): o vídeo vai por bulk USB
direto, sem adb no caminho. O daemon encontra o aparelho no usbfs, envia as
strings do acessório, troca o USB para `18d1:2d00/2d01` e faz uma ponte local
para a sessão existente. A GUI não tem mais seletor de transporte.

```bash
cd desktop
cargo run --release -p camify-cli -- --list-usb
cargo run --release -p camify-cli -- --reset-usb
cargo run --release -p camify-cli -- --probe --device R58M123ABC
cargo run --release -p camify-cli -- --device R58M123ABC --dry-run
```

- Na primeira conexão o Samsung pede para abrir o app do acessório; marque
  **Sempre abrir o app Camify** para as próximas.
- Câmera e modo escolhidos na GUI vão no serial do acessório
  (`serial|camera|mode`), então funcionam sem adb.
- Trocar câmera/modo **durante** o AOA não é suportado; pare e inicie de novo.
- Em USB 2.0 a latência ficou igual à do ADB legado (p50 ~85 ms no S20 FE);
  veja `docs/benchmarks.md`. O RTT do PING/PONG fica em ~0,9 ms.
- Ao parar, a porta USB é resetada e o aparelho volta ao modo MTP normal.
- O `adb` só aparece em `scripts/install-android.sh` (instalação do APK em
  desenvolvimento).

Se o daemon falhar com `VIDIOC_S_FMT ... Invalid argument`, a GUI recarrega o
v4l2loopback automaticamente via `pkexec` (autentique no diálogo) e reinicia o
daemon. O botão **Reset v4l2** faz o mesmo manualmente.

Ao trocar o aparelho USB (desconectar um e conectar outro), a GUI detecta a
mudança sozinha (consulta o USB a cada 2 s; **Atualizar** força na hora),
descarta os modos do aparelho anterior e consulta as capacidades do novo sem
iniciar o stream. Se já houver transmissão ativa, o daemon é reiniciado no
aparelho novo.

Depois selecione **Camify** como câmera no OBS/Chrome/Zoom. Para a imagem
sair na orientação correta, monte o celular na horizontal (a rotação automática
no host está no roadmap do M2).

## Estrutura

```
android/   app Android (Kotlin, Camera2 + MediaCodec, sem AndroidX no M1)
desktop/   workspace Rust (camify-core, camify-cli)
protocol/  especificação do protocolo de transporte
scripts/   setup, build, v4l2loopback
docs/      medições e decisões
```

## Problemas comuns

- **A câmera não aparece / erro `VIDIOC_S_FMT ... Invalid argument`**: o
  v4l2loopback ficou em estado inconsistente (geralmente após matar o daemon
  durante a escrita). Recarregue o módulo:

  ```bash
  ./scripts/reset-v4l2loopback.sh   # usa pkexec
  ```

- **Raw em qualquer resolução até 1080p**: a lista de modos da GUI mostra a
  banda prevista (MB/s) e o app exibe um aviso quando ela excede o link
  estimado. Em USB 2.0 o host informa ~25 MB/s; acima disso, frames podem ser
  perdidos.
- **Raw acima da banda do link**: o host limita o fps de envio (rate cap) e o
  app descarta o excedente de forma uniforme. Ex.: 720p30 vira ~28 fps,
  mantendo a latência estável sem pausas. Se ainda assim a idade passar de
  250 ms, o host pede uma pausa curta para drenar o backlog.
- **720p raw**: em USB 2.0 use **24 fps** (33,2 MB/s), que cabe no link e
  fica estável (~145 ms). O modo de 30 fps pede 41,5 MB/s, satura o link e a
  latência cresce; use USB 3.0 para 30/60 fps raw.
- **Modos de 60 fps**: aparecem na lista apenas se câmera, AE e encoder
  suportarem 60 fps no fluxo normal. O S20 FE expõe no máximo 1080p30, então
  não há 60 fps nele.
- **Modo e compressão**: a dropdown de Modo da GUI lista as combinações
  reais do aparelho (resolução, fps, codec e encoder). HEVC funciona em 1080p;
  MPEG-4 é experimental e limitado pelo aparelho: 640x480 no S20 FE e apenas
  176x144 no A57 (encoders de software).
- **Probe de capacidades falha com `Address already in use`**: a porta do
  probe é `--port + 1` (5001 por padrão). Feche outra instância do probe ou
  algo que esteja usando essa porta no PC.
- **Trocar de câmera**: a dropdown de Câmera lista as câmeras do aparelho
  (consultadas no probe, sem stream). Ao selecionar outra com a transmissão
  ativa, o streaming reinicia nela (com o modo padrão) e a lista de modos é
  recarregada, pois cada câmera tem modos próprios. Parado, a troca só
  atualiza a lista de modos, sem abrir a câmera.
- **Trocar o modo**: selecionar outro item na dropdown reinicia o streaming
  automaticamente. O `camifyd` é reiniciado com `--mode` e reabre o app no
  modo pedido; a GUI mostra o estado até reconectar.
- **Controle pelo celular**: a interface do app exibe apenas status,
  câmera/modo ativos e estatísticas. Iniciar, parar e trocar de modo são feitos
  pela GUI (a notificação do app ainda permite parar a transmissão).
- **A câmera virtual é sempre 1920x1080**: trocar a resolução no celular não
  muda o `/dev/video10`; o daemon escala 720p/raw no host. Por isso Chrome,
  ffplay e Cheese continuam funcionando durante a troca. O modo raw 4:3
  aparece com barras laterais (letterbox), sem distorção.

- **Imagem girada**: monte o celular na horizontal. A rotação automática no
  host ainda não está implementada (M2).
- **Cheese não lista a Camify**: feche e reabra o Cheese com o daemon já
  rodando; no Chrome, selecione a câmera "Camify" na página de teste.

## Limitações conhecidas

- S20 FE expõe no máximo 1080p30 no Camera2; 60 fps não existe nesse aparelho.
- Com USB 2.0 o raw só cabe em resoluções pequenas; 720p/1080p usam H.264.
- Latência glass-to-glass esperada em 1080p30: ~55–70 ms (o intervalo de frame
  de 33 ms domina). O daemon mede e reporta os valores reais.
