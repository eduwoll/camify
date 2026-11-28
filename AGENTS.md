# Camify — instruções para agentes

Webcam via Android: app Kotlin (Camera2 → MediaCodec) envia frames por USB
bulk no modo AOA ou por TCP direto no Wi-Fi; o daemon Rust `camifyd`
decodifica com `ffmpeg` (H.264, HEVC, MPEG-4) ou escreve NV12 raw direto no
`v4l2loopback`. O adb é usado apenas para instalar o APK em desenvolvimento,
nunca em runtime. Docs, logs e mensagens do repo são em português — mantenha
esse idioma.

## Comandos

```bash
./scripts/build-android.sh        # gradlew assembleDebug; APK em android/app/build/outputs/apk/debug/
./scripts/install-android.sh      # adb install -r do APK acima
./scripts/v4l2loopback.sh         # cria /dev/video10 (usa pkexec; nunca sudo)
./scripts/reset-v4l2loopback.sh   # recarrega o módulo quando o sink fica inconsistente
./scripts/dev.sh                  # daemon AOA; cai em --dry-run sem /dev/video10
./scripts/view.sh                 # ffplay no formato atual do sink
./scripts/run-mode.sh 640x480@30:raw
./scripts/init.sh                 # prepara v4l2loopback + USB/AOA + binários e abre a GUI

cd desktop
cargo test --workspace                    # testes unitários (Rust)
cargo test -p camify-core to_annexb       # um teste por filtro de nome
cargo run --release -p camify-cli -- --v4l2 /dev/video10
cargo run --release -p camify-cli -- --host 192.168.0.42 --v4l2 /dev/video10
cargo run --release -p camify-cli -- --probe --host 192.168.0.42
cargo build --release -p camify-gui       # depois execute ./target/release/camify-gui
```

- Não há CI, lint ou formatter configurados; a verificação é `cargo test --workspace` e compilar os dois binários.
- `camifyd` fala AOA (usbfs) e Wi-Fi (TCP): descobre USB com `--list-usb`, abre o link com `--control` (probe + controle persistente) e transmite com `--attach` em sessões locais. `--probe` é só diagnóstico avulso (reseta ao sair no AOA). No Wi-Fi use `--probe --host IP` e `--host IP`; `--control`/`--attach` são exclusivos do AOA. O handshake AOA expira em 60 s (a confirmação do acessório no celular pode demorar).
- `scripts/install-android.sh` é o único uso de adb no fluxo atual (instalação em desenvolvimento).

## Estrutura e limites

- `desktop/crates/camify-core`: header binário, AVCC→Annex B, métricas. **Sem dependências externas** (só `std`).
- `desktop/crates/camify-cli`: daemon `camifyd`, também **só `std`**. Não adicione crates externas aqui; a decisão do M1 é intencional.
- `desktop/crates/camify-gui`: eframe/egui 0.29 (`glow` + `x11`). **Não depende de `camify-core`**: inicia o `camifyd` e interpreta as linhas do stdout/stderr dele (`[stats]`, handshake, modos) em `parse.rs`. Mudar o formato dessas linhas quebra a GUI — atualize `parse.rs` e os testes junto.
- A GUI procura o daemon ao lado do próprio executável e depois em `desktop/target/release/camifyd`; para usar a GUI, compile também `camify-cli`.
- `android/`: Kotlin sem AndroidX/Compose (M1), `minSdk 30`, `compileSdk 35`, JDK 17. O caminho do SDK fica em `android/local.properties` (ignorado pelo git).
- `protocol/PROTOCOL.md` é o contrato: header fixo de 32 bytes, little-endian, handshake em texto. Qualquer mudança deve ser espelhada em `android/.../Protocol.kt`, `desktop/crates/camify-core/src/lib.rs` e no `PROTOCOL.md`.

## Gotchas de runtime

- Wi-Fi: o app escuta em `0.0.0.0:5000` e mostra o IPv4 na tela. Cada conexão começa com `probe` (handshake de capacidades e fecha) ou `start camera=… mode=…` (sessão no mesmo socket). O AOA tem prioridade e desliga o listener Wi-Fi; ao fim da sessão Wi-Fi o app volta a aceitar conexões. A GUI usa `--host IP` apenas em `/dev/video10` normal, sem `--control`/`--attach`.
- O sink é **sempre 1920x1080 NV12**; modos menores são escalados/letterboxed pelo daemon. Não fixe `-video_size` do modo do celular ao abrir o `/dev/video10` (use `scripts/view.sh`).
- O `camifyd` só decodifica/entrega vídeo enquanto algum processo (fora ele) tem o `/dev/videoN` aberto: `consumer.rs` usa `inotify` (`IN_OPEN`/`IN_CLOSE`) e confirma no `/proc/*/fd` após 1 s sem leitor; sem consumidor, descarta os frames comprimidos e deixa o ffmpeg ocioso. Ao aparecer um leitor, pede `request_keyframe` e retoma no próximo IDR. O sink escreve um frame NV12 preto ao abrir para adquirir o token de OUTPUT e anunciar CAPTURE aos leitores com `exclusive_caps=1`. Preview/viewer da GUI contam como consumidores; `--decode-always` desliga o gate e `--dry-run` fica sempre ativo. Em MPEG-4 a retomada é best-effort (o flag de keyframe do MediaCodec não é confiável).
- Se o daemon falhar com `VIDIOC_S_FMT ... Invalid argument`, o loopback ficou inconsistente (normal após matar o daemon no meio da escrita): rode `./scripts/reset-v4l2loopback.sh`.
- Raw usa slot único (latest-frame-wins) e flow control por idade/pausa; H.264/HEVC **não** podem descartar P-frames.
- `--decoder cpu|nvdec` escolhe o decode do ffmpeg (GUI: **Decodificador**). `nvdec` mapeia para `<codec>_cuvid` e exige GPU/driver Nvidia + ffmpeg com NVDEC; o frame volta em NV12 para o filtro/sink. O `decode` do `[stats]` é CPU do ffmpeg (`utime+stime`), não tempo de GPU — com NVDEC ele cai para ~9 ms mas a latência p50 não muda (ver `docs/benchmarks.md`). Padrão: `cpu`.
- Sem controle, `--camera`/`--mode` vão no serial do acessório (`serial|camera|mode`) e o app resolve o modo ao receber o attach. Com `--control`, câmera/modo vão na linha `start camera=… mode=…` pelo mesmo fd. `--launch`/`--transport` não existem mais.
- Latências e limites de fps em `docs/benchmarks.md` são medições por aparelho/link (S20 FE, A57, USB 2.0). Não generalize para outro hardware; atualize o doc ao mudar o pipeline.
- O daemon publica o modo ativo em `${XDG_RUNTIME_DIR:-/tmp}/camify.mode`, que o `scripts/view.sh` usa para abrir o ffplay no tamanho certo.
- A GUI lista aparelhos com `camifyd --list-usb` e, ao clicar em **Conectar**, sobe um `camifyd --control` **persistente**: o host troca para AOA com o serial `...|||probe`, o app envia o handshake de capacidades e mantém o acessório aberto lendo comandos `start …`/`stop`. Câmeras/modos vêm desse controle; não há botão Sondar nem `--probe` automático, e abrir a tela de uma fonte não conecta sozinho.
- **Iniciar** sobe um `camifyd --attach` (sessão sobre o controle, sem novo attach USB); **Parar** encerra só a sessão e o controle continua. Só **Desconectar**/fechar a GUI encerra o controle, reseta o USB e gera o popup de MTP. O `StreamService` Android usa `dup()` do fd para o stream, então o controle sobrevive ao stop.
- A GUI mantém **um runtime por fonte** (`HashMap<id, SourceRuntime>`): controle/sessão/probe/stats/preview/viewer independentes, permitindo várias fontes transmitindo ao mesmo tempo. O botão **Conectar e iniciar** da listagem abre a fonte, sobe o controle/probe e inicia a sessão quando `control_ready` fica verdadeiro (`start_after_connect` no runtime); ele usa `config_for_source`, não os campos da fonte aberta. Cada fonte AOA usa a porta de ponte `5000 + (video_nr - 10)` (5000, 5001, …); as sessões Wi-Fi usam a porta 5000 do aparelho. Linhas de daemon/controle chegam tagueadas com `source` + `generation` para descartar saídas de processos antigos; o log prefixa `[nome]` (o nome da fonte, sem `Camify`). Abrir outra fonte não para as sessões em andamento; o cabeçalho principal mostra “N em transmissão”. O viewer (`ffplay`) também é por fonte: abrir o de uma não bloqueia/derruba o de outra, e o título da janela é o nome da fonte (via `CAMIFY_VIEWER_TITLE` no `view.sh`).
- `--reset-usb` libera um aparelho preso em AOA; a GUI faz isso no Atualizar/inicialização e no Desconectar. **Não há poll periódico de USB**; o seletor de dispositivo fica bloqueado enquanto o controle estiver aberto. O banner do daemon não pode ir no stdout de `--list-usb` (a GUI o confundiria com um aparelho).
- A GUI gerencia **fontes persistentes** em `~/.config/camify/gui.conf`: cada fonte guarda nome, transporte, serial/IP, câmera, modo e decodificador. Cada fonte vira uma câmera virtual `Camify (nome)` com `/dev/videoN` automático (10, 11, …); o caminho v4l2 não é configurável. O rótulo `Camify (nome)` existe **somente no kernel/OS** (OBS, Chrome, Zoom): dentro da GUI (lista, cabeçalho, janelas, logs) use `Source::display_name()`, que mostra só o nome. Ao iniciar, se o rótulo/dispositivo não existir no kernel, a GUI recarrega o módulo via pkexec com todas as fontes (`card_label=Camify (nome),…`). Nomes com vírgula são recusados (separador do módulo). A lista fica na janela principal e a configuração/status/log de cada fonte abre em uma **viewport nativa separada** (`show_viewport_immediate`); fechar essa janela não derruba um stream ativo.
- O botão **Mostrar previews** da lista sobe um `ffmpeg` opcional (320×180 a 5 fps, RGBA) lendo o `/dev/videoN` da fonte conectada e atualiza texturas egui; desligado por padrão. O processo é encerrado ao parar a sessão, trocar de fonte ou sair.
- AOA via usbfs direto (sem libusb): strings via `SEND_STRING` (52, terminadas em NUL), `ACCESSORY_START` (53), e a interface 0 precisa de `USBDEVFS_CLAIMINTERFACE` antes do bulk. O serial do descritor carrega `serial|camera|mode`.
- O `StreamService` é quem abre o `UsbAccessory` (a Activity só repassa o objeto Parcelable): o fd AOA é exclusivo e o serviço fecha o stream anterior antes de reabrir. O `FrameSender` encerra o serviço se o host ficar inativo por >6 s, para não deixar fd zumbi. O Samsung pede confirmação do acessório na primeira conexão.
- A `MainActivity` precisa de `launchMode="singleTop"`: após um stream direto, um novo attach AOA pode reutilizar a task existente; sem isso o Android só traz a Activity à frente, não chama `onNewIntent` e o probe da GUI expira sem o app executar.
- Não edite `desktop/target/` nem `android/.gradle/` (artefatos ignorados pelo git).

## Convenções

- Commits seguem o padrão do histórico: `M2: ...`, `docs: ...`, `fix: ...`, `chore: ...`, `test: ...`, `protocol: ...`.
- **Sempre crie um commit ao concluir uma nova funcionalidade ou correção**, com uma mensagem no padrão acima. Não faça push nem outras ações no GitHub sem confirmação explícita do usuário.
- Ao concluir itens, atualize os checkboxes de `TODO.md`; ao mudar o pipeline, registre medições em `docs/benchmarks.md`.
