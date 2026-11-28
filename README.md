# Camify

Transforma um Android em webcam USB com foco em baixa latência.

- **Android**: captura Camera2 → encoder H.264 por hardware → USB bulk (AOA)
  ou TCP direto pela rede Wi-Fi.
- **Desktop Linux**: daemon Rust recebe os frames, decodifica e publica em
  `v4l2loopback`, que aparece como webcam para OBS, Chrome, Firefox, Zoom etc.

## Estado atual

Estado atual: **H.264/HEVC/MPEG-4/raw sobre USB 2.0 via AOA ou Wi-Fi TCP**,
sem adb no runtime (descoberta, probe, controle e vídeo pelo próprio USB ou
pela rede). O adb é usado apenas para instalar o APK durante o
desenvolvimento.

## Requisitos

- Android 11+ com suporte a USB Accessory (testado em Galaxy S20 FE 5G, Android 13)
- Permissão de escrita no `/dev/bus/usb` (grupo `plugdev`/regra udev do Android)
- Wi-Fi: celular e PC na mesma rede, com a porta 5000 liberada no firewall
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
# ou, com o app aberto e na mesma rede Wi-Fi:
cargo run -p camify-cli -- --host 192.168.0.42 --v4l2 /dev/video10
```

O app Android é um painel de status/estatísticas: quem inicia, para, escolhe a
câmera e troca o modo é a GUI desktop (ou o `camifyd` com
`--camera`/`--mode`). No modo Wi-Fi o app mostra o IP na tela; a GUI usa esse
IP para consultar câmeras/modos e abrir a sessão TCP.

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

A janela abre na lista **Fontes de vídeo**. Cada fonte é um aparelho já
conectado (USB/AOA ou Wi-Fi) lembrado em `~/.config/camify/gui.conf`
(`$XDG_CONFIG_HOME/camify/gui.conf`), com um nome escolhido por você. Dentro
da GUI a fonte aparece só por esse nome; para OBS/Chrome/Zoom ela aparece
como **`Camify (nome)`** e recebe um `/dev/videoN` automático (10, 11, …) —
não existe mais campo de caminho v4l2.

**+ Adicionar aparelho** abre a configuração em uma **janela separada**, em
modo de criação: nome, conexão (USB ou IP Wi-Fi), câmera, modo e
decodificador. **Salvar fonte** lembra a conexão e essas configurações;
**Abrir** reabre a mesma janela para a fonte e **Conectar e iniciar** (na
listagem) conecta ao aparelho e já começa a transmitir assim que ele fica
pronto. Cada fonte tem o seu próprio runtime: fechar a janela não para o
stream e **várias fontes podem transmitir ao mesmo tempo**, cada uma no seu
`/dev/videoN`. O cabeçalho da janela principal mostra quantas estão em
transmissão.

Na lista, **Mostrar previews** liga thumbnails de 160×90 a 5 fps de **cada
fonte que está transmitindo** (as demais mostram “sem transmissão” ou a última
imagem). Cada preview é um `ffmpeg` separado lendo o seu `/dev/videoN`; fica
desligado por padrão para não gastar CPU.

Cada fonte também tem o seu próprio **viewer** (`ffplay`) no `/dev/videoN`
dela: abrir o viewer de outra fonte não fecha o primeiro e o título da janela
mostra o nome da fonte. O botão fica na janela de edição da fonte.

O `camifyd` só decodifica enquanto alguém está lendo o `/dev/videoN`
(OBS/Chrome/Zoom, viewer ou preview da GUI). Sem consumidor, os frames
comprimidos são descartados e o `ffmpeg` fica ocioso; ao abrir a câmera, o
daemon pede um keyframe e retoma. A listagem e o status mostram
“• aguardando câmera” nesse estado. Para forçar o comportamento antigo
(decodificar sempre), use `camifyd --decode-always`.

Para o rótulo existir no kernel, a GUI recarrega o `v4l2loopback` via `pkexec`
quando necessário (um `/dev/videoN` com `card_label="Camify (nome)"` por fonte
salva). A primeira transmissão de uma fonte nova pode pedir autorização; o
botão **Recriar fontes** faz o mesmo manualmente. Nomes com vírgula são
recusados porque ela separa os rótulos do módulo.

No USB, ao abrir uma fonte a GUI apenas relista os aparelhos. Clique em
**Conectar** para subir um `camifyd --control` **persistente**: o probe de
capacidades roda uma única vez e o USB fica em modo acessório (`18d1`)
enquanto o controle estiver aberto. Cada fonte AOA usa a sua própria porta
local de ponte (5000, 5001, … conforme o `video_nr`), então vários controles
podem coexistir. Câmeras e modos vêm desse controle; não existe mais o botão
**Sondar**. Nada conecta sozinho ao abrir a tela.

No Wi-Fi, escolha o transporte, informe o IP mostrado no app (ou use um
aparelho já lembrado) e clique em **Conectar**: a GUI roda
`camifyd --probe --host IP` para carregar câmeras e modos. **Iniciar** abre um
`camifyd --host IP` que conecta direto no app e transmite pela rede; **Parar**
encerra só essa sessão. Não há controle persistente nem reset de USB nesse
modo.

No USB, **Iniciar** abre uma sessão `camifyd --attach` sobre o mesmo link AOA
e **Parar** encerra só a sessão — o controle continua, então não há
reenumeração USB nem popup de MTP entre iniciar/parar. Trocar a câmera, o
modo ou o **Decodificador** (CPU ou NVDEC/Nvidia) com a transmissão ativa
reinicia apenas a sessão **daquela fonte**.
**Desconectar** (ou fechar a GUI) encerra as sessões e controles da fonte,
reseta a porta USB e devolve o aparelho ao MTP; as outras fontes continuam.

Iniciar e Parar controlam também o app no celular. Se o app encerrar a
transmissão sozinho (erro ou ação na notificação), a sessão termina e a GUI
volta a **Pronto**, com o controle vivo.

Para depurar o controle/probe sem abrir a GUI:

```bash
cd desktop
cargo run --release -p camify-cli -- --control --device R58M123ABC
# em outro terminal, com o controle ativo:
cargo run --release -p camify-cli -- --attach --device R58M123ABC --dry-run
```

O `--control` mantém o acessório aberto e aceita sessões `--attach` em
`127.0.0.1:5000`; `--probe` continua disponível para um diagnóstico avulso
(enumera Camera2 + MediaCodec e reseta o USB ao sair).

### Transportes: AOA e Wi-Fi

O transporte **AOA** (Android Open Accessory) leva o vídeo por bulk USB
direto, sem adb no caminho. O daemon encontra o aparelho no usbfs, envia as
strings do acessório, troca o USB para `18d1:2d00/2d01` e faz uma ponte local
para a sessão existente.

O transporte **Wi-Fi** é TCP direto: com o app aberto, ele escuta em
`0.0.0.0:5000` e mostra o IP na tela. O host conecta sem USB:

```bash
cd desktop
cargo run --release -p camify-cli -- --probe --host 192.168.0.42
cargo run --release -p camify-cli -- --host 192.168.0.42 --v4l2 /dev/video10
```

- `--probe --host`: consulta câmeras e modos (o app não abre a câmera).
- `--host`: abre a sessão, envia `start camera=… mode=…` e recebe o vídeo na
  mesma conexão TCP.
- O app continua escutando quando a sessão termina; um attach USB/AOA tem
  prioridade e desliga o servidor Wi-Fi.
- Sem `--control`/`--attach` no Wi-Fi; esses modos são exclusivos do AOA.

```bash
cd desktop
cargo run --release -p camify-cli -- --list-usb
cargo run --release -p camify-cli -- --reset-usb
cargo run --release -p camify-cli -- --probe --device R58M123ABC
cargo run --release -p camify-cli -- --device R58M123ABC --dry-run
cargo run --release -p camify-cli -- --device R58M123ABC --decoder nvdec
```

- Na primeira conexão o Samsung pede para abrir o app do acessório; marque
  **Sempre abrir o app Camify** para as próximas.
- Com o controle ativo, câmera e modo vão no comando `start camera=… mode=…`
  enviado pelo mesmo acessório; não é preciso reanexar nem reiniciar o USB.
  A sessão `--attach` usa o mesmo link para o vídeo.
- Trocar câmera/modo **durante** a sessão reinicia só ela; o link AOA fica
  aberto.
- Em USB 2.0 a latência ficou igual à do ADB legado (p50 ~85 ms no S20 FE);
  veja `docs/benchmarks.md`. O RTT do PING/PONG fica em ~0,9 ms.
- `--decoder nvdec` (ou **Decodificador → NVDEC** na GUI) usa os decoders
  `*_cuvid` do ffmpeg (requer GPU/driver Nvidia e ffmpeg com NVDEC). A
  latência sensor→host é a mesma do decode em CPU; o ganho é no CPU do host
  (~2x menos tempo de ffmpeg por frame). O padrão continua `cpu`.
- Parar a sessão não reseta a porta: o aparelho continua em AOA (`18d1`).
  Só **Desconectar**/fechar a GUI encerra o controle, reseta o USB e devolve
  o aparelho ao MTP.
- O `adb` só aparece em `scripts/install-android.sh` (instalação do APK em
  desenvolvimento).

Se o daemon falhar com `VIDIOC_S_FMT ... Invalid argument`, a GUI recarrega o
v4l2loopback automaticamente via `pkexec` (autentique no diálogo) e reinicia o
daemon. O botão **Recriar fontes** faz o mesmo manualmente.

A GUI não faz polling do USB. Ao trocar o aparelho, clique em **Atualizar**
(com o controle desconectado) para relistar. O seletor de dispositivo fica
bloqueado enquanto o controle estiver aberto; use **Desconectar** antes de
trocar de aparelho.

Depois selecione **`Camify (nome)`** (o nome da fonte) como câmera no
OBS/Chrome/Zoom. Cada fonte salva tem o seu próprio `/dev/videoN`, então é
possível manter várias câmeras virtuais cadastradas e escolher qual iniciar.
Para a imagem sair na orientação correta, monte o celular na horizontal (a
rotação automática no host está no roadmap do M2).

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
- **Trocar de câmera**: a dropdown de Câmera lista as câmeras do aparelho
  (vindas do controle AOA). Ao selecionar outra com a transmissão ativa, a
  sessão reinicia nela (com o modo padrão) e a lista de modos é recarregada,
  pois cada câmera tem modos próprios. Parado, a troca só atualiza a lista de
  modos, sem abrir a câmera.
- **Trocar o modo**: selecionar outro item na dropdown reinicia a sessão
  automaticamente. O `camifyd --attach` envia o novo `start` pelo controle e
  reabre o app no modo pedido; o link AOA não é derrubado.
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
- **Wi-Fi não conecta**: confirme que o IP exibido no app é o da mesma rede do
  PC, que o app está aberto (o servidor escuta na porta 5000) e que o firewall
  do PC não bloqueia a saída. O app não usa `adb` no Wi-Fi.
- **Wi-Fi e USB ao mesmo tempo**: não há sessão dupla. Conectar o cabo/AOA
  encerra o servidor Wi-Fi; ao desconectar o USB, o app volta a mostrar o IP e
  escutar.

## Limitações conhecidas

- O modo Wi-Fi não tem autenticação: qualquer host na mesma rede pode pedir
  `probe`/`start` enquanto o app estiver aberto. Use em rede confiável.
- S20 FE expõe no máximo 1080p30 no Camera2; 60 fps não existe nesse aparelho.
- Com USB 2.0 o raw só cabe em resoluções pequenas; 720p/1080p usam H.264.
- Latência glass-to-glass esperada em 1080p30: ~55–70 ms (o intervalo de frame
  de 33 ms domina). O daemon mede e reporta os valores reais.
