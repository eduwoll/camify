# Camify

Transforma um Android em webcam USB com foco em baixa latência.

- **Android**: captura Camera2 → encoder H.264 por hardware → socket local (ADB).
- **Desktop Linux**: daemon Rust recebe os frames, decodifica e publica em
  `v4l2loopback`, que aparece como webcam para OBS, Chrome, Firefox, Zoom etc.

## Estado atual

Fatia vertical M1: **H.264 1080p30 sobre USB 2.0 (ADB)**.
O modo raw NV12 e o transporte AOA vêm nas próximas fases (ver `TODO.md`).

## Requisitos

- Android 11+ (testado em Galaxy S20 FE 5G, Android 13)
- `adb` no host e depuração USB ativada
- Linux com `v4l2loopback` (o módulo precisa ser carregado com `pkexec`)
- `ffmpeg` no host
- Rust stable e JDK 17 para compilar

## Uso rápido

```bash
# 1. câmera virtual
./scripts/v4l2loopback.sh          # usa pkexec; mostra o comando se necessário

# 2. app Android
./scripts/build-android.sh
./scripts/install-android.sh
# abra o Camify no celular e toque em "Iniciar"

# 3. daemon
cd desktop && cargo run -p camify-cli -- --v4l2 /dev/video10
```

Para escolher o modo pelo desktop (o app é reiniciado no modo pedido):

```bash
camifyd --mode 640x480@30:raw      # menor latência / menor qualidade
camifyd --mode 1920x1080@30:h264   # padrão
```

## GUI desktop

Forma mais rápida — verifica o ambiente, cria o `v4l2loopback` se faltar,
confere o celular no `adb`, compila o que faltar e abre a GUI:

```bash
./scripts/init.sh            # --no-build para não recompilar, --check só verifica
```

Manualmente:

```bash
cd desktop
cargo build --release -p camify-cli -p camify-gui
./target/release/camify-gui
```

A janela mostra dispositivos ADB, caminho v4l2, modo, botões Iniciar/Parar,
Abrir viewer, cards de fps/bitrate/latência/drops e o log do daemon.

Se o daemon falhar com `VIDIOC_S_FMT ... Invalid argument`, a GUI recarrega o
v4l2loopback automaticamente via `pkexec` (autentique no diálogo) e reinicia o
daemon. O botão **Reset v4l2** faz o mesmo manualmente.

Ao trocar o aparelho ADB (desconectar um e conectar outro), a GUI detecta a
mudança sozinha (consulta o `adb` a cada 2 s; **Atualizar** força na hora),
descarta os modos do aparelho anterior e reinicia o daemon no novo aparelho,
para repopular a dropdown de Modo com o handshake correto. Se o daemon não
estiver rodando, os modos antigos apenas são limpos e voltam no próximo
**Iniciar**.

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

- **Raw em qualquer resolução até 1080p**: a lista mostra a banda prevista
  (MB/s) e um aviso quando ela excede o link estimado. Em USB 2.0 o host
  informa ~25 MB/s; acima disso, frames podem ser perdidos.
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
- **Dropdown de compressão separada**: H.264, HEVC, MPEG-4 e RAW para cada
  câmera; a dropdown de Modo mostra as resoluções/encoders do codec escolhido.
  HEVC funciona em 1080p; MPEG-4 é experimental e limitado pelo aparelho:
  640x480 no S20 FE e apenas 176x144 no A57 (encoders de software).
- **Dropdown de modos com encoders**: cada resolução H.264 mostra o encoder
  (`qcom-hw`, `exynos-hw`, `aosp-sw` etc.). O hardware é o padrão; o software
  aparece para comparação.
- **Trocar de câmera com a transmissão ativa**: o spinner de câmera fica
  habilitado; a troca mantém o socket e o encoder, com uma pausa curta de
  ~1 s. A nova câmera precisa suportar o modo ativo.
- **Selecionar um modo não inicia a transmissão**: a escolha só é aplicada ao
  tocar em **Iniciar**.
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
