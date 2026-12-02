<p align="center">
  <img src="assets/logo-kalango-cast.png" alt="Kalango Cast" width="200">
</p>

# Kalango Cast

> **Prévia técnica: o motor nunca rodou em uma sessão real.** Compila, passa nos testes de unidade e o NVENC foi
> exercitado numa RTX 3090 com quadros sintéticos; a captura do niri, o som, a sincronia e uma gravação de ponta a
> ponta **nunca foram executados**. Veja "Estado real" abaixo antes de confiar em qualquer coisa daqui. Licença:
> GPL-3.0-or-later (`LICENSE`); terceiros em `NOTICE`.

O estúdio de gravação e transmissão do [KalangoOS](https://github.com/kalangoos/kalangoos): nativo, em Rust, feito
para gastar o mínimo da máquina — a captura, a composição e a codificação ficam na GPU, sem cópias pela CPU.

Este repositório tem o **motor**: grava um monitor, uma janela, uma área da tela, uma câmera ou uma **cena** (várias
fontes compostas na GPU, com efeitos, em 16:9 e também 9:16 e 1:1, cada formato no seu arquivo), com o som do
computador e o microfone, num MP4 que sobrevive a quedas, e **transmite a gravação ao vivo** (RTMP/RTMPS, até 8
destinos); e a **janela** (`kalango-cast-app`, GTK4) que fala com o serviço: o **Estúdio** (as cenas da coleção, a
Prévia e o Programa ao vivo, as transições, os marcadores, as fontes, o mixer e a saúde da saída), o **editor de cena**
(camadas, grupos, efeitos e o lugar de cada camada em cada formato), a Transmissão, as **Legendas ao vivo** (o modelo de
voz local, LFM3-Audio, também queimadas no vídeo) e o **Diretor IA** (capítulos pelo assunto, com o modelo local). É o
estúdio desenhado no Design System do KalangoOS (página "34 · Kalango Cast"); o que as cenas fazem, e os limites delas,
está em "Cenas" abaixo.

## Estado real (leia primeiro)

O código compila e passa no `clippy -D warnings` e nos testes de unidade. Pouco mais que isso foi **executado**:

| O quê | Estado |
|---|---|
| `cargo check`, `clippy --all-targets -D warnings`, `fmt` | passam |
| Testes de unidade (relógio, tipos, MP4, conversão, OpenH264 sem rede, serviço) | passam, no disco local |
| NVENC H.264 e HEVC numa RTX 3090, sem tela (teste `#[ignore]`, `KALANGO_CAST_GPU=1`) | **rodou**, com quadros sintéticos de memória compartilhada (não DMA-BUF): 1080p, ~130–150 quadros/s no total (esse total **inclui o tempo de CPU que o teste gasta preenchendo os quadros sintéticos**, e o envio de cada quadro da CPU para a GPU; não é o desempenho de uma gravação real), `encode()` p50 5–6 ms; as saídas foram conferidas só por estrutura (quadros não vazios, IDR, IDR forçado), **não decodificadas** |
| Captura do niri (ScreenCast, DMA-BUF), PipeWire, som, MP4 gravado de ponta a ponta | **nunca executado** (precisa do niri com o patch de `tests/niri/` e de uma tela) |
| Sincronia de áudio e vídeo, latência de ponta a ponta, uso de CPU/GPU em gravação real | **nunca medidos**; [`docs/DESEMPENHO.md`](docs/DESEMPENHO.md) descreve o método e traz só o que foi medido |
| VA-API (AMD, Intel), OpenH264 | só a detecção do VA-API existe; o OpenH264 não foi rodado (o download conferido tem teste `#[ignore]`, `KALANGO_CAST_OPENH264_NET=1`) |

| **Janela `kalango-cast-app`** (GTK4) | **abre e funciona numa sessão niri aninhada do KalangoOS** (capturas em [`docs/capturas/`](docs/capturas/)); **sem captura**: o niri aninhado em que foi aberta não oferece o ScreenCast (`org.gnome.Mutter.DisplayConfig` ausente no barramento dele), então a janela mostrou, de verdade, "A captura não está disponível nesta sessão" e o botão Gravar ficou desligado. **Nenhuma gravação foi feita pela janela**, nem com o niri com o patch de `tests/niri/` |
| Consentimento pela janela | testado com o código do serviço de verdade (testes de unidade e de integração: o código chega só à janela autenticada, um cliente falso que se registra antes não recebe nada e não aprova, segredo errado, o segredo não está no `cmdline`/`environ` do filho, pedido de outro programa rotulado como tal, pedido trocado vira `consent_superseded`, negar derruba o pedido; o aperto de mão por socketpair (segredo só depois do "pronto"; um daemon que nunca diz "pronto" não recebe segredo e a janela cai no terminal) foi testado com um substituto em bash e com o `kalango-castd` de verdade na sessão aninhada); na sessão aninhada o diálogo apareceu para um pedido feito por `kalango-cast rpc record.start`, mas **ninguém clicou Permitir/Negar nessa sessão** (sem ferramenta de clique) |

Testes que dependem de máquina, rede ou compositor são `#[ignore]` e dizem a variável de ambiente que os liga:
`KALANGO_CAST_GPU` (NVENC), `KALANGO_CAST_OPENH264_NET` (download), `KALANGO_CAST_NIRI` (sessão completa) e `KALANGO_CASTD` (a janela iniciando o `kalango-castd` de verdade como processo filho).
**Tentativa de gravação ponta a ponta (2026-11-27)**: o niri com o patch 0012 foi compilado e o teste `niri_session` foi
rodado num Xvfb (`:99`). Duas coisas do próprio teste foram corrigidas (a configuração KDL não era aceita pelo niri 26.04, e
faltava `debug { dbus-interfaces-in-non-session-instances }` para o niri aninhado servir `org.gnome.Mutter.*`); a sessão
sobe e o ScreenCast é encontrado. **Bloqueio**: o Xvfb não tem DRI3 nem nó de renderização, o niri responde
"error starting screencast: no GBM device available" e a gravação falha com "O compositor não entregou o fluxo.". Falta
uma sessão com GPU de verdade (display real ou DRM headless), então o motor continua **prévia**.

A lista abaixo ("O que já faz") é o que o código **foi escrito para fazer**, não o que foi verificado.

## O que o código foi escrito para fazer

- **Captura pela API de ScreenCast do niri** (`org.gnome.Mutter.ScreenCast`, como o shell do KalangoOS faz): monitor,
  janela ou área. Os quadros chegam por **DMA-BUF com modificadores explícitos** (ficam na memória da GPU; o fd é
  importado como textura, nunca copiado), com memória compartilhada como reserva.
- **Codificação por hardware**: **NVENC** (NVIDIA, H.264 e HEVC), aberto em tempo de execução, lendo a textura da GPU.
  A VA-API (AMD, Intel) já é detectada; a codificação por ela vem na fase 2. O **OpenH264** da Cisco é a última
  reserva, só em software: é baixado da Cisco quando você pede (`kalango-cast openh264 download`) e conferido por
  SHA-256 — nunca vem junto do Kalango Cast.
- **Som**: o do computador e o do microfone, cada um numa faixa **Opus** dentro do mesmo MP4.
- **Um relógio só**: vídeo e som são marcados no mesmo relógio monotônico; o som corrige deriva e falhas sozinho.
  A sincronia é medida com uma claquete (um clarão e um bipe) — veja `docs/DESEMPENHO.md`.
- **MP4 fragmentado e seguro contra quedas**: um fragmento a cada ~2 s; se o computador desligar no meio, o arquivo
  toca até o último fragmento completo.
- **Serviço `kalango-castd`**: JSON-RPC num socket Unix privado (`$XDG_RUNTIME_DIR/kalango/cast.sock`, 0600, e só
  aceita processos da mesma pessoa), para o shell, o Kalango Audio e o `kalangod`. **Ser da mesma pessoa não é consentimento**: por padrão
  (`consent = "ask"`), `record.start` responde `consent_required` até que a pessoa aprove, no terminal onde o
  `kalango-castd` roda, com `kalango-cast approve CÓDIGO` (veja "Privacidade e consentimento").

## Privacidade e consentimento

- **Como a captura acontece**: pela API `org.gnome.Mutter.ScreenCast` do niri (D-Bus da sessão) e pelo PipeWire (som
  do computador e microfone). O Kalango Cast não usa o portal do xdg-desktop-portal.
- **Consentimento (feito)**: `consent = "ask"` (padrão) ou `"allow"` em `$XDG_CONFIG_HOME/kalango/cast.toml`. Com `ask`,
  um cliente do socket não começa a gravar sozinho: recebe `consent_required` (erro -32001); o código de uso único
  (válido 120 s, cancelado após 5 erros, só para aquele pedido) aparece **apenas** no terminal do `kalango-castd`
  (o `Hook` do daemon), e a pessoa roda `kalango-cast approve CÓDIGO`; o mesmo `record.start` passa uma vez. O
  `kalango-cast record` na linha de comando é a própria pessoa pedindo e não passa por isso.
- **Consentimento pela janela (feito, com autenticação por segredo)**: a `kalango-cast-app` se registra como **quem
  trata o consentimento** (`consent.handler.register`). Enquanto ela está registrada, o código e a descrição do
  pedido (a origem, o som, o microfone, a pasta e o arquivo, escapados pelo motor) vão **só para ela**, como
  notificações JSON-RPC (`method` "event"); **não são mais impressos no terminal**, e só a conexão registrada aprova
  (`consent.approve`) ou nega (`consent.deny`); outro cliente, mesmo com o código, recebe -32003.
  - **Só quem prova o segredo é tratador.** Quando a janela inicia o `kalango-castd`, os dois ficam com as pontas de
    um **socketpair** (`--secret-fd 3`; não é o ambiente, nem os argumentos, nem um arquivo). O daemon faz
    `prctl(PR_SET_DUMPABLE, 0)` como **a primeira coisa do `main`** (antes de ler argumentos), escreve um byte
    "pronto" no socketpair e **só depois de a janela ler esse byte** ela gera o segredo (256 bits) e o envia; o
    daemon o lê, zera os buffers e fecha o descritor. A janela também faz `PR_SET_DUMPABLE=0` no início, antes de o
    segredo existir na memória dela, e o guarda só na memória. Se o daemon não diz "pronto" em 5 s, nenhum segredo é
    criado nem enviado e a janela segue sem tratador (consentimento no terminal). O registro precisa apresentar o
    segredo (comparação em tempo constante); ausente ou errado: -32003. Nada (código, descrição, silêncio do terminal)
    é entregue antes disso.
  - **Sem segredo, não há tratador.** Um daemon que **não** foi iniciado por uma janela que lhe deu o segredo
    (systemd, ou à mão) não aceita tratador nenhum: o consentimento fica no terminal (ou no diário), com
    `kalango-cast approve CÓDIGO`, como antes. (Um desenho com socketpair para um daemon iniciado pelo systemd fica
    para depois.)
  - **O executável de quem conecta não é credencial** (conectar e depois dar `exec`, ou compartilhar o descritor,
    não se resolve conferindo o pid) e **não é olhado**; não há modo de desenvolvimento que enfraqueça nada.
  - **Risco que resta:** um processo da mesma pessoa que consiga **ptrace/injetar código na janela depois de ela
    ter o segredo, ou ler a memória dela** (`ptrace_scope` frouxo, mesmo usuário, ou root) ainda vence: passa a ser a
    janela. `PR_SET_DUMPABLE=0` fecha o `/proc/<pid>/environ` e a memória a outros processos comuns, mas não a quem
    já injeta na janela por outros meios (`LD_PRELOAD` no ambiente dela, por exemplo, antes de ela abrir). Um
    programa da mesma pessoa também pode tentar se registrar antes da janela, mas sem o segredo é recusado.
- **Cada pedido tem um nome (`request_id`)**: o erro `consent_required` de quem pediu traz o mesmo `request_id` do
  evento enviado à janela; a janela só rotula um pedido como **seu** se o id for o que o `record.start` dela
  recebeu, e mostra os outros como "Pedido de outro programa", com as linhas exatas do motor. Um pedido novo e
  diferente que troca um pedido sem resposta **não é silencioso**: o tratador recebe `consent_superseded` (e o
  terminal, se não há tratador).
- **Indicador**: o daemon avisa início, fim e falha da gravação ao `Hook` (impresso no terminal do `kalango-castd`)
  e à janela registrada. A falha é avisada **no momento em que o escritor a vê** (disco cheio, por exemplo), sem
  esperar um `record.stop`, e a captura de vídeo e de som é parada ali; descartar uma gravação falha no `record.start`
  seguinte não repete o aviso. A **janela tem um indicador sempre visível** (ponto vermelho e cronômetro no alto, fora de
  qualquer rolagem). **Não há indicador do sistema (ilha da barra) nem sinal D-Bus ainda.**
- **`sources.list` e títulos de janela**: o título e o `app_id` das janelas dizem o que a pessoa está fazendo; só
  quem apresenta o segredo do serviço (a janela que o iniciou) os recebe. Qualquer outro programa da mesma pessoa vê
  monitores e ids de janela, com título e `app_id` vazios (a menos que o serviço rode com consentimento `allow`).
  Decisão: não pedir aprovação a cada listagem, porque a janela lista ao abrir e ao atualizar.
- **Panic na captura**: os callbacks do PipeWire (vídeo e som) rodam dentro de funções C; um panic ali abortaria o
  processo inteiro. Cada callback passa por `catch_unwind` (`cast_capture::guard`): o panic vira falha da gravação
  (`recording_failed` na hora, captura parada, o arquivo fica como a última fração completa) e o serviço continua de pé;
  o mesmo vale para o corpo das threads de vídeo, som e escritor e para cada conexão do serviço. O que isto não cobre:
  um `abort` do próprio driver ou da biblioteca em C (fora do Rust), e `panic = "abort"` se alguém o ligar no perfil.
- **Encerramento**: `kalango-castd` ao receber SIGTERM/SIGINT para a gravação em curso; um início em andamento é
  cancelado e **esperado por até 12 s** (`SHUTDOWN_WAIT`) antes de o serviço sair, e depois do encerramento nenhum
  `record.start` é aceito. Se o início passar de 12 s, o serviço sai assim mesmo.
- **Teste de `sources.list`**: a decisão sobre os títulos passa por `filter_sources` e é testada ponta a ponta pelo
  `handle` com uma lista injetada (`Daemon::with_sources`); o que **não** tem teste automático é a chamada real ao
  ScreenCast do compositor (precisa de D-Bus e de uma sessão), que só roda no teste `niri_session` (`#[ignore]`).
- **Aprovação e erro do ambiente**: se o início falha por causa do ambiente (codificador, compositor, o tempo de 10 s),
  a aprovação já dada volta (vale o mesmo prazo), para a pessoa não ser perguntada de novo pelo mesmo pedido.
- **Arquivo de saída** (a pasta precisa ser **sua**: `/tmp`, que é do root, é recusado, com o motivo na resposta;
  use por exemplo `~/Videos`): criado com `O_EXCL|O_NOFOLLOW` (modo 0600) numa pasta que seja sua e não seja um link; só
  termina em `.mp4`, sem `..`; `overwrite` só troca uma gravação nossa anterior (arquivo comum seu, com um só nome,
  vazio ou começando com `ftyp`) — nunca `.bashrc` nem o destino de um link.
- **O que NÃO está feito**: nada impede um programa **hostil da mesma pessoa** que leia o terminal ou a memória do
  daemon (ou edite o `cast.toml` para `allow`); não há diálogo do compositor por janela, nem registro de auditoria,
  nem limite de tempo ocioso nas conexões, nem aviso de que o microfone está aberto fora do daemon; as pastas
  *acima* da pasta de saída podem ser links; o conteúdo gravado não é cifrado.

## A janela (`kalango-cast-app`)

- **O que mostra** (o Estúdio): no alto, o indicador (ponto, estado, cronômetro quando grava), Gravar/Parar, a
  Transmissão, pausa e marcador, e o estado do serviço; à esquerda, as **cenas** da coleção (uma coleção por perfil:
  Gamer, Trabalho, Podcast) com atalhos Alt+1…, e a transição padrão; no meio, a **Prévia** (a cena que vai ao ar a
  seguir) com Corte/Fundir/Deslizar e **Trocar**, os **Marcadores**, e o **Programa** (o que vai para o arquivo); embaixo,
  as **Fontes** (monitores, janelas e câmeras que o compositor e o PipeWire oferecem), o **Mixer** (o som do computador
  e o microfone, com medidores e chaves; o volume se ajusta no Kalango Audio) e a **Saúde da saída** (quadros/s,
  perdidos, codificador, taxa de bits, tamanho, CPU, GPU, cada formato, e a pasta, `~/Vídeos` por padrão, que precisa
  ser sua). Os avisos (fonte perdida, "Salvo em…", arquivo das cenas ilegível) aparecem no alto e cabem sem empurrar a
  última linha para fora. Abaixo de 1600 px os painéis estreitam, abaixo de 1280 as cenas viram uma faixa, abaixo de
  1100 a primeira linha empilha e rola, abaixo de 1024 a segunda vira abas.
- **A imagem ao vivo**: a Prévia e o Programa mostram a imagem de verdade, escalada na GPU para uma região de memória
  compartilhada (até 20 imagens/s, só enquanto a janela olha); durante a gravação, o Programa é o que vai para o
  arquivo, e com vários formatos eles aparecem lado a lado. Sem serviço ou sem captura, a área diz o motivo real.
- **Serviço**: se o `kalango-castd` não responde no socket da pessoa, a janela o inicia como processo filho (sem
  shell, o socket é o do `$XDG_RUNTIME_DIR`, a saída vai para `castd.log` na mesma pasta) e o encerra ao sair, só se
  ela mesma o iniciou. Fechar a janela durante uma gravação a termina antes.
- **Movimento**: molas simples implementadas no aplicativo (`motion.rs`, sem depender de outro repositório); o relógio
  de quadros só roda enquanto algo se mexe.
- **Textos**: `tr()` do `cast-core` com o catálogo pt_BR (`locales/pt_BR/app.json`); as outras 7 línguas do KalangoOS
  virão depois. Só o tema escuro por enquanto; o claro virá.
- **Ver agora**: `cargo run -p kalango-cast-app` no desktop do computador, ou `scripts/ver-no-niri.sh` para abrir
  na sessão niri aninhada do KalangoOS que já está rodando (descobre o socket Wayland e o barramento D-Bus dela; não
  reinicia nada). `.desktop` e ícone: `crates/kalango-cast-app/dist/` e `assets/logo-kalango-cast.png`.
- **O que não faz**: o "Modo estúdio" e a faixa do Diretor no Estúdio ainda não funcionam (estão desligados e dizem
  isso); não manda a legenda como faixa da transmissão (ela vai queimada na imagem); não escolhe codificador nem
  codec (H.264 e o melhor disponível); a área da tela está no serviço, não na janela; só o tema escuro.

## Cenas

Uma **cena** é uma lista de camadas desenhadas de baixo para cima na GPU (o compositor do motor, `scene.rs`), num
canvas de 1920 × 1080; uma **coleção** é o conjunto de cenas entre as quais a gravação troca (`scene.switch`).

- **Fontes de uma camada**: um monitor, uma janela (presa ao app aprovado), uma área de um monitor (pelo serviço; no
  mínimo 16 × 16 px e inteira no monitor, senão é recusada, nunca gravada como o monitor inteiro), uma câmera (o nó
  exato que a pessoa aprovou), uma **imagem** (PNG, JPEG…, até 7680 × 4320; o tamanho é lido do cabeçalho e a imagem é
  decodificada fora da janela), um **rodapé com nome** desenhado pelo app e as **legendas ao vivo** queimadas.
- **Efeitos** (inspetor do editor): lugar, tamanho e rotação; recorte e aparar; opacidade; máscara (retângulo com
  raio e esfumado, elipse, degradê); chroma key; cor (temperatura e contraste); **desfoque do fundo** (o modelo de
  segmentação local, na CPU, acha a pessoa: 15 a 30 máscaras/s divididas entre as fontes desfocadas; até a primeira
  máscara a camada sai toda desfocada, nunca o fundo nítido; fora do ar o modelo fica carregado e parado).
- **Lugar**: uma camada pode passar de qualquer borda do canvas do mesmo jeito — da esquerda e de cima como da direita
  e de baixo (o canto pode ser negativo) —, sempre com pelo menos um quarto dela na tela; o canvas corta o resto na
  GPU, sem dar a volta. Um `cenas.json` antigo (lugares sem sinal) é lido igual.
- **Grupos**: camadas vizinhas que se movem, escalam, escondem e reordenam juntas (Ctrl+G).
- **Formatos**: 16:9 sempre; 9:16 e 1:1 quando a coleção pede, cada um no seu arquivo, das mesmas capturas, no mesmo
  instante; cada camada tem o seu lugar em cada formato. **Arranjo automático** (padrão num formato que ninguém
  arrumou): a tela ou câmera que cobre o 16:9 vai no alto, da largura do canvas, nas suas proporções; fundo que cobre
  o 16:9 cobre o canvas; as outras telas e câmeras vão, no 9:16, embaixo dela, empilhadas e centradas, e no 1:1, no
  canto inferior direito, com 40 % da largura, lado a lado, a 40 px das bordas; o rodapé com nome fica à esquerda,
  acima da faixa das legendas; as legendas têm a sua faixa; outra imagem, o 16:9 encaixado. A primeira mudança no
  formato grava esse arranjo; no menu da cena, "Copiar o layout do 16:9" (o 16:9 encaixado e centrado) e "Arrumar o
  … automaticamente" (o arranjo de novo).
- **Trocar de cena** (Corte, Fundir, Deslizar, até 5 s): as fontes de **todas** as cenas da coleção são capturadas
  desde o começo da gravação, no ar ou não (como num estúdio): uma troca nunca reabre uma câmera nem pede o
  screencast de novo, e a cena que entra aparece inteira desde o primeiro quadro. Quadros que o compositor não
  desenhou a tempo contam como perdidos (`dropped`), nunca como salto calado.
- **Fonte perdida** (janela fechada, câmera desligada, nó do PipeWire sumido): a gravação continua sem ela e a janela
  avisa. Quando a mesma fonte volta (o mesmo monitor, a mesma janela do mesmo app) ela volta sozinha à gravação em até
  ~2 s, ou na hora pelo botão **Religar** (`scene.relink`); uma câmera ligada de novo é outro dispositivo e precisa de
  nova aprovação (a janela diz isso).
- **Legendas queimadas**: o texto vai para a tela e para o vídeo pouco depois de dito — com o modelo respondendo em até
  ~1 s, a cada 1 ou 2 s o app olha os últimos 4 s de fala, e o atraso fica no passo mais o tempo do modelo (o editor
  diz o atraso de agora na camada); com o modelo mais lento, a cada pedaço de 4 s. O `.vtt` guarda cada fala no seu
  momento.
- **Limites**: até 8 camadas desenhadas por formato, 16 cenas por coleção, 16 fontes diferentes por gravação; uma
  camada tem no mínimo 16 px de lado e no máximo 4 canvases; o arquivo das cenas (`cenas.json`, privado) até 4 MiB.

## Transmissão, legendas e Diretor

- **Transmissão** (página Transmissão, `live.*` no serviço): a gravação vai também para os destinos ligados (YouTube,
  Twitch e outros por RTMPS, ou um servidor RTMP), sem codificar de novo; acaba com a gravação. Começar a transmitir é
  decisão da pessoa: sob `consent = "ask"` só a janela registrada pode (`live.start`). A janela pergunta pela
  transmissão a cada segundo; se ela para de perguntar por 15 s (travou) ou fecha, o serviço encerra a transmissão e
  diz por quê (`live.status` traz `ended`, o terminal do `kalango-castd` e a janela mostram). A chave nunca vai para
  registros nem mensagens.
- **Legendas ao vivo** (página Legendas): só com a chave ligada o microfone é lido; cada 4 s de fala vira uma legenda
  (na tela e queimada no vídeo antes disso, quando o modelo acompanha: veja "Cenas") e, durante uma gravação, uma
  deixa de `<arquivo>.vtt` ao lado dela (nunca troca um `.vtt` de outro programa;
  se não puder salvar, a página diz por quê). Antes do modelo, o pedaço passa por um portão de voz no próprio sinal
  (`voice.rs`): ruído, música e sons de jogo não viram legenda. Precisa do `kalango-agente` do KalangoOS com o modelo
  de voz (`kalango-agente transcrever`); nada sai do computador.
- **Diretor IA** (página Diretor): lê as legendas da gravação e pergunta ao modelo local se começou um assunto novo;
  propõe o capítulo, ou o marca sozinho se a pessoa deixou (`record.mark`), e desfaz pela própria gravação
  (`record.unmark`). Precisa do comando `kalango-agente diretor`, que vem com a integração do Kalango Cast no KalangoOS
  (ramo `cast-integracao`); com um `kalango-agente` sem ele a página diz isso em vez de errar calada.
- **Testado**: testes de unidade e de integração com o serviço de verdade num socket (inclusive pelo caminho real da
  janela: registro, `live.start` pela conexão registrada, perguntas pelo `call()`); os testes `#[ignore]` das legendas
  usam o modelo de voz real (`KALANGO_AGENTE=… KALANGO_CAST_FALA=… KALANGO_CAST_RUNAWAY=… KALANGO_CAST_CORPUS=… cargo
  test -p kalango-cast-app captions -- --ignored`). De ponta a ponta, com os binários de verdade num Xvfb (a janela
  iniciando o próprio `kalango-castd`, um ScreenCast de teste num barramento privado, gravação pedida pelo RPC com
  som desligado, "Ir ao ar" clicado na janela, um `ffmpeg -listen` local como plataforma): a transmissão ficou no ar
  enquanto a janela respondia (o `ffmpeg` recebeu 64,8 s) e, com a janela congelada (SIGSTOP), acabou 16 s depois
  com o motivo no `live.status` e na página.

## Usar

```sh
cargo build --release
target/release/kalango-cast sources                         # monitores e janelas
target/release/kalango-cast record --seconds 30 --out gravacao.mp4
target/release/kalango-cast record --window 12 --no-mic --out janela.mp4   # --overwrite troca uma gravação anterior
target/release/kalango-cast record --area DP-1:100,100,1280x720 --codec hevc --out area.mp4
target/release/kalango-cast caps                            # codificadores desta máquina

target/release/kalango-castd &                              # o serviço
target/release/kalango-cast rpc record.start '{"source":{"kind":"monitor","connector":"DP-1"},"path":"'"$HOME"'/Videos/a.mp4"}'   # consent_required: o código aparece no terminal do kalango-castd
target/release/kalango-cast approve CÓDIGO                  # a pessoa aprova; repita o record.start
target/release/kalango-cast rpc record.status
target/release/kalango-cast rpc record.stop
```

Métodos do serviço: `capabilities`, `sources.list`, `record.start` (`source` ou `scene`, `path`, e opcionais
`collection` — as cenas para onde a gravação pode trocar —, `formats`, `encoder`, `codec`, `fps`, `bitrate_kbps`,
`desktop_audio`, `mic`, `cursor`, `overwrite`, `iso_audio`, `replay_s`; um campo de tipo errado é recusado),
`scene.switch` (`index`, `transition`) e `scene.relink` (só a janela registrada, sob `ask`), `scene.picture` (uma
imagem da cena mudou: as legendas), `preview.start`/`preview.status`/`preview.stop` (a imagem ao vivo antes de gravar,
só para a janela), `record.status` (durante um início lento responde `starting: true`, e `record.stop` cancela esse
início; fora isso: quadros por segundo, perdidos, codificador, latência, taxa de bits, CPU, GPU, marcadores, `paused`,
`origin_ns` — o começo desta gravação, um por gravação — e `running_since_ns` — desde quando grava sem pausa),
`record.stop`, `record.pause` e `record.resume` (retomar só pela janela registrada, sob `ask`), `record.mark` (`label`,
opcional `at_s`) e `record.unmark` (`at_s`, `label`), os dois com `path` e `origin_ns` opcionais que recusam a marca
feita para outra gravação, `record.replay` (salva o replay em memória), a transmissão: `live.start` (`destinations`:
lista de `{name, url, key}`), `live.stop` e `live.status` (`live`: o estado de cada destino; `ended`: por que o
serviço encerrou a última), e o consentimento: `consent.approve` e `consent.deny` (`token`) e
`consent.handler.register` (para a janela; veja "Privacidade e consentimento").

## Peças

| Crate | O quê |
|---|---|
| `cast-core` | O relógio de mídia, os tipos comuns, as traduções (`tr`) |
| `cast-capture` | ScreenCast do niri por D-Bus, fluxos de vídeo e som do PipeWire |
| `cast-encode` | NVENC (OpenGL ↔ NVENC), sonda da VA-API, OpenH264 (download conferido), Opus |
| `cast-mux` | O gravador de MP4 fragmentado, e um leitor para conferir arquivos |
| `cast-engine` | O motor, o serviço `kalango-castd` e a linha de comando `kalango-cast` |
| `kalango-cast-app` | A janela GTK4 (`kalango-cast-app`): máquina de estados pura (`model.rs`), cliente do socket, ciclo de vida do daemon, molas |
| `cast-testkit` | Sessão niri aninhada, claquete, análise de sincronia, benchmark (só para testes) |

## Desenvolver

Precisa de `libpipewire-0.3-dev`, `libclang-dev`, `libgtk-4-dev` (a janela) e `pkg-config` para compilar; `ffmpeg` para alguns testes. As regras
são as do KalangoOS (veja `AGENTS.md`). O teste de ponta a ponta com um niri de verdade está em
`crates/cast-testkit/tests/niri_session.rs` e o patch do niri que ele usa em `tests/niri/`.

## Licença

GPL-3.0-or-later (`LICENSE`). Avisos de terceiros em `NOTICE`. O logo é marca do KalangoOS.
