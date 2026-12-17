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
Prévia e o Programa ao vivo, as transições, os marcadores, as fontes, o mixer e a saúde da saída; perfis Gamer,
Trabalho e Podcast, gravação ISO — um arquivo por som —, replay, pausa e atalhos), o **editor de cena** (camadas,
grupos, efeitos e o lugar de cada camada em cada formato), a Transmissão, as **Legendas ao vivo** (o modelo de voz
local, LFM3-Audio, também queimadas no vídeo) e o **Diretor IA** (capítulos pelo assunto, com o modelo local). É o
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
| Consentimento pela janela | testado com o código do serviço de verdade (testes de unidade e de integração: o código chega só à janela autenticada, um cliente falso que se registra antes não recebe nada e não aprova, segredo errado, o segredo não está no `cmdline`/`environ` do filho, pedido de outro programa rotulado como tal, pedido trocado vira `consent_superseded`, negar derruba o pedido; com o `kalango-castd` de verdade, um pedido feito no instante em que o daemon responde espera a janela se registrar e chega só a ela, e um leitor do `castd.log` em laço nunca acha um código; o aperto de mão por socketpair (segredo só depois do "pronto"; um daemon que nunca diz "pronto" não recebe segredo e a janela cai no terminal) foi testado com um substituto em bash e com o `kalango-castd` de verdade na sessão aninhada); na sessão aninhada o diálogo apareceu para um pedido feito por `kalango-cast rpc record.start`, mas **ninguém clicou Permitir/Negar nessa sessão** (sem ferramenta de clique) |

Testes que dependem de máquina, rede ou compositor são `#[ignore]` e dizem a variável de ambiente que os liga:
`KALANGO_CAST_GPU` (NVENC), `KALANGO_CAST_OPENH264_NET` (download), `KALANGO_CAST_NIRI` (sessão completa) e `KALANGO_CASTD` (a janela iniciando o `kalango-castd` de verdade como processo filho).
**Tentativa de gravação ponta a ponta (2026-11-27)**: o niri com o patch 0012 foi compilado e o teste `niri_session` foi
rodado num Xvfb (`:99`). Duas coisas do próprio teste foram corrigidas (a configuração KDL não era aceita pelo niri 26.04, e
faltava `debug { dbus-interfaces-in-non-session-instances }` para o niri aninhado servir `org.gnome.Mutter.*`); a sessão
sobe e o ScreenCast é encontrado. **Bloqueio**: o Xvfb não tem DRI3 nem nó de renderização, o niri responde
"error starting screencast: no GBM device available" e a gravação falha com "O compositor não entregou o fluxo.". Falta
uma sessão com GPU de verdade (display real ou DRM headless), então o motor continua **prévia**.

**Limite conhecido do Diretor (F20): uma troca de assunto a menos de 45 s do capítulo anterior não vira capítulo.**
Depois de um capítulo o Diretor não pergunta ao modelo por 45 s (um assunto anunciado numa fala e começado na outra é
um capítulo só). Decisão do mantenedor (2026-12-17): fica em 45 s. Duas tentativas de encurtar foram medidas com o
LFM3 1.7B real, no corpus de 8 trocas (`tests-data/assuntos-diretor.tsv`) e nas legendas do laboratório do F20 (troca
perdida aos 51,6 s, 20 s depois do primeiro capítulo), e ficaram de fora:

| Variante (2026-12-17, LFM3 na CPU) | Corpus: trocas marcadas · capítulos fora do lugar · perguntas | Laboratório: pega a troca? · fora do lugar |
|---|---|---|
| 45 s (o que está aqui) | 6/8 · 1 · 45 (na GPU em 10/12: 7/8 · 0 · 48) | não · 0 |
| sem intervalo, comparando só com o que veio desde o capítulo (e785a9b, 10/12, GPU) | 7/8 · 0 · 84 | sim · 3 |
| 15 s, toda frase | 7/8 · 2 · 77 | sim · 0 |
| 15 s, uma pergunta entre 15 e 45 s | 5/8 · 2 · 50 | sim · 0 |
| o mesmo, comparando só com o que veio desde o capítulo | 7/8 · 2 · 43 | sim · 1 |
| 15 s, pulando frases ou duas frases por pergunta | 1–6/8 · 1–3 · 36–54 | às vezes · 0–1 |

Com 15 s o capítulo novo volta a ser "achado" logo depois (o contexto ainda é o assunto anterior); comparar só com o
que veio desde o capítulo faz uma fala estranha (a injeção do laboratório) virar capítulo; e perguntar menos faz o
modelo perder trocas.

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
  toca até o último fragmento completo, e **nenhuma faixa (a imagem, cada som) perde mais que uns 3 s**, enquanto o
  disco acompanha (uma tela parada também: a imagem vai para o disco e a duração dela lá acompanha o tempo, e o som vai
  a cada fragmento). O modelo de tempo do gravador (o "agora", o que se estica e como se desfaz, quando se corta um
  fragmento, a taxa de quadros) está em `docs/GRAVADOR-TEMPO.md`. Enquanto grava, o que já foi escrito só muda em 4
  bytes: a duração do último quadro no disco (num só `pwrite`: uma queda do programa não os rasga; numa queda de energia
  bem no meio deles, o pior caso é o fragmento seguinte não conferir o tempo e ficar inteiro na `.cauda`) e o tipo do
  índice de cada fragmento quando ele é publicado; no fim, a duração do filme no cabeçalho e o índice de busca (`mfra`).
  Um arquivo cortado é terminado pela página Gravação (na pasta das gravações) ou por `kalango-cast recover -- ARQUIVO`,
  com esta regra:
  - **Uma gravação nossa que um player consegue tocar é sempre recuperada inteira**: nunca é recusada nem cortada por
    quanto duram os quadros (tela parada, primeiro quadro atrasado, taxa de quadros variável, pausas). Só se confere o
    que o gravador garante com certeza: o cabeçalho exato do gravador, as caixas e a ordem delas, a sequência dos
    pedaços, os ids das faixas, cada faixa começando onde terminou (o som exatamente; o vídeo pode seguir mais tarde,
    nunca antes), com mídia em mais de uma faixa, cada uma começando no início da gravação (o gravador mostra a primeira imagem
    desde o início e põe silêncio antes de um som que começa tarde), tempos que um player consegue ler (até 2^62 ns),
    os offsets e tamanhos dos dados, amostras de pelo menos 1 byte e 1 tique; num pedaço ainda não
    publicado (o processo parou entre os dados e o índice), também os dados: cada quadro inteiro, cada pacote Opus
    válido. O que toca para no primeiro pedaço que não segue isso.
  - **Entrada forjada ou corrompida**: nunca trava nem fica girando (limites de tempo e memória), nunca escreve num
    arquivo que não seja provadamente nosso, nunca perde dados (tudo o que é cortado fica inteiro em
    `.recuperação/NOME.cauda`, por 7 dias contados de quando foi para lá; nada sai por idade em vfat/exFAT nem num
    disco cujo tipo de sistema de arquivos não dá para saber (o `statfs` falha): ali fica até ser apagado à mão; nem
    com o relógio ainda não sincronizado ou com o relógio da pasta (o do servidor, num compartilhamento de rede) a mais
    de 1 h do nosso: o que foi para lá assim leva `.sem-hora` no nome, e a idade dele começa quando os dois estão
    certos; a página diz o que a limpeza faz, pela mesma decisão) e nunca apaga: um arquivo nosso em que nada foi gravado ou nada toca (só o
    cabeçalho, ou o primeiro pedaço rasgado) é movido para `.recuperação/NOME.vazio`, dizendo para onde; um vazio (0
    bytes) é apontado pela página e movido para lá pelo `recover`. Uma gravação nossa que não é terminada aparece na
    página com o motivo; um arquivo que não dá para ler aparece à parte, abaixo das nossas (sob "Não deu para ler"), sem
    dizer que é nosso, e o cartão não fala de gravação por ele (com só arquivos assim, diz que não deu para lê-los); ele
    é um motivo pendente como os outros: o cartão diz a hora em que é olhado de novo (a cada 10 s), e quando dá para
    lê-lo, é julgado.
  - **A duração dita é a que o índice do arquivo terminado diz, que é a que os players leem** (até 2 ms: num arquivo com
    vídeo toda trilha começa em 0, o som no múltiplo de 2,5 ms mais perto do seu tempo, a no máximo 1,25 ms dele; um
    arquivo ISO, de um som só, começa no seu próprio tempo, que os players também leem certo; numa gravação de antes
    disso, com o som começando até 20 ms depois, um player que veja esse começo lê até 20 ms a mais). Um arquivo forjado que
    seja coerente consigo mesmo pode dizer que toca muito tempo (um quadro pode durar até 13 h no índice): isso não é
    mentira, os players leem o mesmo; não se promete limitar quanto um arquivo forjado pode dizer.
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
  (o `Hook` do daemon), e a pessoa roda `kalango-cast approve CÓDIGO`; o mesmo `record.start` passa uma vez, para o
  programa que pediu: o mesmo processo (pid e início), ou quem manda no pedido o `"request_id"` que veio no erro, **pelo
  socket, nunca digitado** (um argumento fica em `/proc/<pid>/cmdline`, que qualquer processo lê, e no histórico do
  shell). O `kalango-cast rpc record.start` faz isso sozinho: espera no próprio processo e pede de novo a cada segundo,
  com o id guardado na memória, até a pessoa responder ou o pedido acabar; o `approve` não mostra o id. Um pedido que
  traz um `request_id` nunca vira um pedido novo (não troca o que outro programa pediu enquanto isso). O
  `kalango-cast record` na linha de comando também passa por isso: não grava no próprio processo, pede ao
  `kalango-castd` (o do app, ou um iniciado à mão; `--socket` escolhe qual) e espera a resposta da pessoa no mesmo
  diálogo do app (ou o `approve` no terminal do serviço). Sem o serviço, não grava nada e diz por quê. Ctrl+C enquanto a
  pessoa decide retira o pedido (o diálogo some); negado, expirado, trocado ou retirado, o terminal diz qual, em
  palavras, e sai com código 1. Nenhum programa entregue capta tela, microfone ou som sem passar pelo diálogo.
- **Consentimento pela janela (feito, com autenticação por segredo)**: a `kalango-cast-app` se registra como **quem
  trata o consentimento** (`consent.handler.register`). Enquanto ela está registrada, o código e a descrição do
  pedido (a origem, o som, o microfone, a pasta e o arquivo, escapados pelo motor) vão **só para ela**, como
  notificações JSON-RPC (`method` "event"); **não são mais impressos no terminal**, e só a conexão registrada aprova
  (`consent.approve`) ou nega (`consent.deny`); outro cliente, mesmo com o código, recebe -32003.
  - **Só quem prova o segredo é tratador.** Quando a janela inicia o `kalango-castd`, os dois ficam com as pontas de
    um **socketpair**: a ponta do daemon é a entrada padrão dele (`--secret-fd 0`; não é o ambiente, nem os
    argumentos, nem um arquivo), posta ali pelo próprio `posix_spawn`, sem `fork` (um `fork` roda os tratadores que as
    bibliotecas registraram para ele, e um deles derrubou a janela; nenhum código nosso roda entre o início do processo
    e o `exec`). O daemon faz `prctl(PR_SET_DUMPABLE, 0)` como **a primeira coisa do `main`** (antes de ler
    argumentos), escreve um byte "pronto" no socketpair e **só depois de a janela ler esse byte** ela gera o segredo
    (256 bits) e o envia; o daemon o lê, zera os buffers e guarda o descritor como a ponta do dono (veja "Serviço"). A
    janela também faz `PR_SET_DUMPABLE=0` no início, antes de o segredo existir na memória dela, e o guarda só na
    memória. Se o daemon não diz "pronto" em 5 s, nenhum segredo é
    criado nem enviado e a janela segue sem tratador (consentimento no terminal). O registro precisa apresentar o
    segredo (comparação em tempo constante); ausente ou errado: -32003. Nada (código, descrição, silêncio do terminal)
    é entregue antes disso.
  - **Um daemon iniciado pela janela nunca escreve um código.** A janela manda o terminal do daemon para
    `castd.log`, que qualquer programa da pessoa pode ler; por isso, num daemon com segredo, o código e a descrição vão
    **só** para a janela registrada, nunca ao terminal/log. Um pedido novo que chega antes de a janela se registrar
    (ela ainda está iniciando, ou a conexão dela caiu) **espera por ela** (até 5 s) e, se ela não vem, é recusado (erro
    -32004), sem código em lugar nenhum; enquanto não há janela registrada, ninguém aprova nem nega. A janela se
    registra assim que sabe qual daemon iniciou, numa tentativa só e já com o segredo (a conexão de eventos espera por
    isso: não há tentativa sem segredo nem a pausa de 700 ms antes de tentar de novo).
  - **Sem segredo, não há tratador.** Um daemon que **não** foi iniciado por uma janela que lhe deu o segredo
    (systemd, ou à mão) não aceita tratador nenhum: o consentimento fica no terminal (ou no diário), com
    `kalango-cast approve CÓDIGO`, como antes. A janela, com um daemon assim, diz que a aprovação está no terminal
    do serviço, espera o pedido dela pelo tempo que o daemon diz (`ttl_s` no erro `consent_required`, 120 s num
    pedido novo; não mais "expirou" depois de 5 s) e pede de novo a cada 2 s, com o `request_id` pelo socket,
    começando a gravar quando a pessoa aprova lá. Uma **segunda janela** do Kalango Cast ligada ao serviço de outra
    janela (que já é o tratador) ouve -32007 ao tentar se registrar e diz a verdade: a aprovação é no diálogo daquela
    outra janela, não num terminal. (Um desenho com socketpair para um daemon iniciado pelo systemd fica
    para depois.)
  - **O executável de quem conecta não é credencial** (conectar e depois dar `exec`, ou compartilhar o descritor,
    não se resolve conferindo o pid): serve só para dizer à pessoa quem pede (veja o diálogo abaixo); não há modo de
    desenvolvimento que enfraqueça nada.
  - **Risco que resta:** um processo da mesma pessoa que consiga **ptrace/injetar código na janela depois de ela
    ter o segredo, ou ler a memória dela** (`ptrace_scope` frouxo, mesmo usuário, ou root) ainda vence: passa a ser a
    janela. `PR_SET_DUMPABLE=0` fecha o `/proc/<pid>/environ` e a memória a outros processos comuns, mas não a quem
    já injeta na janela por outros meios (`LD_PRELOAD` no ambiente dela, por exemplo, antes de ela abrir). Um
    programa da mesma pessoa também pode tentar se registrar antes da janela, mas sem o segredo é recusado.
    **Acessibilidade (AT-SPI)**: o "Permitir agora" e o "Negar e não perguntar de novo" não são botões: não têm a
    ação "clicar" que qualquer programa da pessoa aperta pelo barramento de acessibilidade, e só respondem a entrada de
    verdade entregue pelo sistema de janelas (um clique, ou Espaço/Enter com o foco neles), e só depois de armados (o
    bloqueio arma junto com o Permitir). O "Negar" simples continua um botão comum, que outro programa pode apertar
    pela acessibilidade: nega aquele pedido só (o programa que pediu espera 10 s e pode perguntar de novo), nunca
    grava nada nem silencia ninguém pela sessão. A ordem do Tab é "Negar" (onde o foco começa), "Permitir agora",
    "Negar e não perguntar de novo" por último; enquanto os dois últimos armam, um Tab e Espaço rápidos não caem em
    nenhum deles. Leitores de tela o leem e o alcançam com Tab; quem depende de
    uma ferramenta que aperta botões pela acessibilidade (controle por voz, acionador) não consegue permitir pela
    janela: use um serviço iniciado à mão e permita no terminal dele (`kalango-cast approve CÓDIGO`). Em X11 (não no
    Wayland), qualquer programa da pessoa pode **fingir teclas e cliques** (XTest, `xdotool`), e isso nenhuma janela
    distingue de uma pessoa.
- **Cada pedido tem um nome (`request_id`)**: o erro `consent_required` de quem pediu traz o mesmo `request_id` do
  evento enviado à janela; a janela só rotula um pedido como **seu** se o id for o que o `record.start` dela
  recebeu, e mostra os outros como "Pedido de outro programa", com as linhas exatas do motor. Um pedido novo que
  troca um pedido sem resposta **não é silencioso**: o tratador recebe `consent_superseded` (e o terminal, se não há
  tratador). O mesmo pedido vindo de outro programa é um pedido novo dele (código e id próprios), sem nada que
  confirme o que estava retido. Um pedido **já aprovado** não é trocado por nenhum outro programa: quem chega recebe
  "outro pedido de gravação foi permitido e vai começar" (a mesma resposta qualquer que seja o pedido), até o
  programa que pediu começar ou a aprovação vencer; só o próprio programa que pediu pode trocá-lo, com
  `consent_superseded`.
- **Por quanto tempo (feito)**: o diálogo mostra só as opções que valem para quem pede, nunca um botão que não faz
  nada. O serviço diz quais em `facts.scopes` e, se nenhuma além de "Só agora", por quê (`facts.grant_note`):
  - **"Sempre para este app"** só existe para a **própria janela do Kalango Cast**, reconhecida como o serviço já a
    reconhece (o app que o iniciou pelo par de sockets com o segredo, ou o tratador registrado com ele), nunca por
    caminho ou hash de executável; e vale **só para gravações que a pessoa começa à mão na janela** (um clique ou
    tecla de verdade no Gravar, ou o atalho: o `record.start` dela leva `by_hand: true`, levado por aquele início e
    nenhum outro). O que a janela repassa de outro lugar (obs-websocket, um script, um agente, um pedido feito de
    novo) pergunta sempre. Fica em `$XDG_CONFIG_HOME/kalango/cast-grants` (0600, pasta 0700, formato v2, só a linha
    exata da janela; outra linha, tipo desconhecido, chave a mais, outro formato, arquivo aberto a outros ou link
    não concedem nada). **O que isso protege e o que não**: um programa da pessoa pode escrever esse arquivo (é dela);
    o máximo que ganha é pular o diálogo de um clique que a própria pessoa deu no Gravar.
  - **"Esta sessão"**: para a janela (só para gravações começadas à mão nela, até o serviço parar), e para outro
    programa **só o processo que pediu** (pid e início, conferidos pelo pidfd): acaba quando esse processo acaba (some
    da lista) ou quando o serviço acaba; outra execução do mesmo programa pergunta de novo. E só onde o sistema não
    deixa outro programa da pessoa mudar aquele processo: Yama `ptrace_scope` 2 ou 3. Com 1 (o padrão do Ubuntu), o
    programa que o iniciou (ou qualquer ancestral dele) ainda pode rastreá-lo ou escrever na memória dele
    (`/proc/<pid>/mem`), e esse pode ser justamente quem quer gravar; com 0, ou sem Yama, qualquer programa da pessoa
    pode. Então, **num Ubuntu padrão, outro programa só recebe "Só agora"**. Um processo que se esconde (não
    "dumpable") estaria a salvo disso, mas o serviço também não vê o executável dele, e não dá para dizer à pessoa
    quem é: só agora também.
  - **Defesa em profundidade** (não é o que dá a segurança; nenhuma lista fica completa): mesmo com `ptrace_scope` 2,
    quem roda código de outros (shells, intérpretes, awk, editores, depuradores, o carregador rodado à mão, gjs, mono,
    wine…), apps de Electron/Chromium, um processo iniciado com variáveis que põem código (`LD_*`, `GCONV_PATH`,
    `NODE_*`, `PYTHON*`, plugins de GTK/Qt/GStreamer/ALSA/LADSPA/LV2/PipeWire…) ou com opções que carregam código
    (`--gtk-module`, `-platformpluginpath`, `--load-extension`, `--inspect`…), e um processo rastreado (`TracerPid`)
    só recebem "Só agora"; isso é conferido também a cada vez que a permissão seria usada.
  - O que é permitido assim começa **exatamente como pedido** (fonte, microfone, som do computador), cobre **no máximo
    o que foi permitido** (um pedido que acrescenta o microfone ou o som pergunta), mostra o indicador como qualquer
    gravação, e é avisado: `consent_auto_approved` (quem e o escopo, nunca um segredo) à janela, que diz "Gravação
    permitida sem perguntar", e uma linha no terminal do serviço.
  - **Remover**: a página Controle lista em "Permitidos a gravar sem perguntar" o que existe (a janela, sempre ou
    nesta sessão; cada processo nesta sessão) com "Remover", que vale na hora (`consent.grants`, `consent.revoke`; só
    quem pode decidir). Remover não para uma gravação que já começou.
  - **O que nenhuma permissão protege**: um programa da pessoa que já pode rastrear ou escrever na memória de um
    processo permitido (por exemplo, como root, ou onde o `ptrace_scope` deixa) faz esse processo gravar; e um
    programa que fale com o serviço com o segredo da janela é a janela.
- **Indicador**: o daemon avisa início, fim e falha da gravação ao `Hook` (impresso no terminal do `kalango-castd`)
  e à janela registrada. O motivo de uma falha do sistema é dito em palavras ("o disco está cheio", "o disco falhou ao ler ou gravar…"),
  nunca como "os error N": no que o serviço responde e avisa, no `kalango-cast` e na janela (as menos comuns, nas
  palavras do próprio sistema, em português quando ele as tem). A falha é avisada **no momento em que o escritor a vê** (disco cheio, por exemplo), sem
  esperar um `record.stop`, e a captura de vídeo e de som é parada ali; descartar uma gravação falha no `record.start`
  seguinte não repete o aviso. **Nenhuma chamada espera o disco** (docs/GRAVADOR-TEMPO.md, item 6): o `record.stop` para a
  captura e responde o que o arquivo tem se ele termina em até 5 s, ou que está terminando no disco (`finishing: true`);
  o lugar fica livre na hora (grava-se de novo, noutro disco ou no mesmo, até o limite de cada disco), e
  `recording_stopped` (com a duração) ou `recording_failed` diz quando o arquivo acabou de verdade. Com a trava do
  serviço só se decide qual gravação, pela memória: nada com ela segura chama a gravação nem toca no sistema de
  arquivos (os testes vigiam cada chamada de arquivos feita com ela, por seccomp); status, marcador, pausa e a cópia
  do replay são pedidos depois, à parte viva da gravação, que é só memória. O buffer de replay é copiado da memória
  (nunca pelo mux, que um disco preso segura); o clipe ganha o nome pela memória e é criado, exclusivo ("(2)", "(3)"…
  no mesmo segundo), e escrito num fio próprio (resposta em até 5 s, ou `finishing: true`, e `replay_saved` /
  `replay_failed` quando acaba, com o id que a resposta deu (também na resposta de erro) e o caminho onde ficou: a
  janela segue o clipe pelo id, que praticamente nunca se repete entre um serviço e o seguinte (33 bits aleatórios no
  começo de cada serviço: uma vez em uns 8,6 bilhões), e ela esquece os clipes de um serviço que foi embora; o clipe conta no limite do disco); o marcador é salvo por um fio próprio
  (resposta em até 1 s). A **janela tem um indicador sempre visível** (ponto vermelho, o estado e o cronômetro na
  barra do alto da janela, em **todas as páginas**, a primeira vez e Áudio incluídas, fora de qualquer rolagem), que segue **o que o próprio serviço diz** na conexão registrada (`recording_started`/`stopped`/
  `failed`): uma gravação que o serviço diz estar rodando aparece ("REC · o serviço está gravando") e pode ser parada
  ali, também a de outro programa ou a nossa depois de uma resposta em que não dá para confiar. Durante uma gravação,
  o **Mixer do Estúdio mostra o que essa gravação de fato capta** ("Nesta gravação: LIGADO/desligado" no lugar dos
  interruptores, que são a escolha da próxima gravação), e a página Áudio diz o mesmo numa linha: vem do
  `record.status` do serviço (`captures_desktop`, `captures_mic`), também para a gravação de outro programa. **Não há
  indicador do sistema (ilha da barra) nem sinal D-Bus ainda.**
- **Inundação e conexões presas**: cada programa (que não a janela) põe no máximo **uma** pergunta nova à pessoa a cada
  2 s (a vez é de cada programa: um que peça o tempo todo não tira a vez dos outros; o excesso ouve -32005 na hora, antes
  de o compositor ser consultado). **Uma pergunta na tela não é trocada por baixo do clique**: nem por outro programa nem
  pelo próprio programa que a fez, antes de a pessoa ter 10 s para lê-la (quem chega ouve -32006; o `kalango-cast rpc
  record.start` pede de novo sozinho). Um programa que muda de ideia retira a pergunta (`consent.cancel` com o
  `request_id`: o diálogo fecha) e só pergunta de novo quando a pessoa já teve os 10 s da que retirou. Toda pergunta nova
  é um diálogo novo; o que chega onde outro foi retirado, trocado ou expirou há menos de 30 s vem marcado **"PEDIDO
  NOVO"** no alto, e o seu Permitir só arma depois de 3 s (o comum é 1 s). As linhas fixas do diálogo dizem o
  **destino inteiro** (pasta e arquivo, cortado no meio quando longo) e, quando pedidos, os arquivos ISO de som e o
  buffer de replay; o mesmo nome de arquivo em outra pasta nunca parece o mesmo pedido. **Depois de um "Negar"** o
  programa que pediu (pelo executável, como o diálogo o nomeia) espera para perguntar de novo: 10 s, o dobro a cada
  "não" seguido, até 10 min (quem pergunta antes ouve -32005 com os segundos que faltam); um "Permitir" zera a conta. No
  pedido de outro programa há também **"Negar e não perguntar de novo"**: esse programa não é perguntado de novo
  enquanto o serviço roda (-32008). O pedido da própria janela nunca espera.
  O pedido da própria janela (a pessoa apertou Gravar) não espera vez nenhuma, troca a pergunta de outro programa e não é
  trocado por ninguém. Um `request_id` inventado (ou de um pedido que já não está retido) é recusado na hora, antes do
  compositor, e nunca vira pergunta nova; pedir de novo o pedido retido não consulta o compositor de novo. A janela junta as mensagens que chegam e desenha uma vez por lote, e guarda
  no máximo 4 pedidos (nunca larga o seu). **Lugares guardados para a janela**: das 16 conexões, os programas que não
  são a janela (o aplicativo que iniciou o daemon, conhecido desde o começo pela ponta do socketpair do segredo) usam
  juntos no máximo 12, por mais processos que abram (um `fork` não dobra nada), e cada um (pid) no máximo 8; a janela
  usa as que sobram, até 16. Cada pedido tem de chegar **inteiro** em até 30 s do anterior (ou da conexão): quem manda um
  byte de vez em quando sem terminar a linha é fechado do mesmo jeito (a conexão registrada da janela não tem prazo), e
  quem manda pedidos sem ler as respostas também: uma resposta que não sai em 5 s derruba a conexão. **Uma pasta que não
  responde não trava ninguém**: o serviço pergunta ao sistema de arquivos se o arquivo pedido existe numa thread à parte,
  fora de toda trava, por no máximo 2 s; se a pasta (de rede, FUSE) não responde, o pedido é recusado ("A pasta de … não
  responde"), e os pedidos dos outros seguem na hora. Os programas que não são a janela têm no máximo 4 dessas perguntas
  esperando ao mesmo tempo.
- **A janela só fala com o serviço que ela encontrou ou iniciou.** Quem está do outro lado de cada conexão é
  conferido (`SO_PEERCRED` e o início do processo em `/proc`) contra o processo do serviço: o filho que ela iniciou (que
  ela não colhe enquanto vive, então o pid dele nunca é de outro), ou o daemon que respondeu quando ela abriu.
  "Conferido" quer dizer só isto: é **o mesmo processo** (pid e início) com que a janela começou a falar. Não prova que
  é o `kalango-castd` de verdade: um serviço achado já rodando na primeira abertura é aceito como está (sem segredo:
  ele nunca recebe os códigos de aprovação nem o papel de tratador com segredo). Por isso esse "achado rodando" só vale
  na **primeira** procura da janela; depois que o serviço dela (ou o que ela usava) some, o que responder no socket
  **nunca** é adotado: a janela inicia o seu próprio (com o par do segredo) quando o lugar fica livre, e enquanto outro
  programa ocupa o lugar diz isso e não fala com ele. Um
  programa da mesma pessoa que renomeie o `cast.sock` e escute no lugar dele **não recebe nada** (nenhum pedido é
  escrito, nenhuma resposta dele é lida, a conexão de eventos não se registra com ele): a janela mostra "Outro programa
  está no socket do serviço de gravação…" e nunca rotula como seu um pedido que não veio do serviço. **Sem um serviço
  em que confie, a janela não fala com ninguém**: se o daemon que ela iniciou não sobe (outro programa ficou no caminho
  do socket e ele não conseguiu se ligar), ou se quem responde no lugar dele é outro processo (a esse ela nem escreve),
  ela diz "O Kalango Cast não tem um serviço de gravação em que possa confiar…" e não registra, não pede, não nega
  nada com quem estiver lá. Parar vai pela
  conexão registrada, feita com o serviço de verdade, então chega a ele mesmo com outro programa no caminho do socket.
- **`sources.list` e títulos de janela**: o título e o `app_id` das janelas dizem o que a pessoa está fazendo; só
  quem apresenta o segredo do serviço (a janela que o iniciou) os recebe. Qualquer outro programa da mesma pessoa vê
  monitores e ids de janela, com título e `app_id` vazios (a menos que o serviço rode com consentimento `allow`).
  Decisão: não pedir aprovação a cada listagem, porque a janela lista ao abrir e ao atualizar. Um `record.start` de
  janela só vale para uma janela **aberta** (que o compositor lista): uma janela que ainda não existe (os ids vêm em
  ordem, então um programa poderia pedir a próxima que a pessoa abrir) é recusada (-32602) antes de perguntar a alguém,
  e a pessoa sempre vê o app e o título da janela pedida. No diálogo, **quem pede e o que é capturado ficam sempre à
  vista**: o programa (o pid e o executável que o kernel diz, `/proc/<pid>/exe`, **lido quando o serviço aceita a
  conexão**; a identidade fica presa à conexão: o pidfd do processo que conectou (`SO_PEERPIDFD`) e, em **todo
  pedido**, o remetente de cada pedaço de dados dito pelo kernel (`SO_PASSCRED` no socket que escuta, antes de qualquer
  conexão, e `SCM_CREDENTIALS`): só é servido o que diz vir do processo que conectou; um pedido mandado por outro
  processo que segura o mesmo socket (um filho, um descritor passado), ou sem remetente, ou com descritores anexados
  (`SCM_RIGHTS`, fechados na hora), é recusado e a conexão fechada; um
  processo que conectou e terminou não pede nem usa nada ("o programa que conectou terminou"); quem deu `exec` em outro
  arquivo (dispositivo e inode) depois de conectar ouve "o programa mudou" e ninguém é perguntado; a aprovação só serve
  a um processo que roda o mesmo executável; sem pidfd (Linux antes do 6.5) a linha diz "(não verificado)"; nunca um
  nome que o programa escolheu; "Kalango Cast" para a janela; quem esconde o executável (`PR_SET_DUMPABLE`) aparece como
  "um programa que não deixa ver o seu executável"; cortado no meio quando longo, e inteiro na primeira linha do texto
  do serviço), o microfone, o som do computador, a fonte e o arquivo vêm em linhas próprias
  no alto (o serviço os manda à parte, em
  `facts`), cada uma numa linha só, cortada com "…" quando longa, fora da caixa que rola; o texto inteiro do serviço
  fica abaixo, numa caixa com barra de rolagem sempre visível (até 12 000 caracteres, a pasta por último e inteira).
  Um serviço que não diga esses fatos à parte faz o diálogo avisar para ler tudo antes de permitir. **Se um som é
  capturado é uma palavra fixa do serviço**, nunca algo que o pedido soletre: "desligado", ou "LIGADO — o dispositivo
  padrão", ou "LIGADO — dispositivo "X"" (um dispositivo que um programa chame de "desligado" aparece como `LIGADO —
  dispositivo "desligado"`). Um som pedido por nome só vale para um dispositivo que existe agora (uma saída para o som
  do computador, uma entrada para o microfone): nome vazio, parecido ou inexistente é recusado (-32602) antes de alguém
  ser perguntado. A captura fixa o dispositivo pelo `object.serial` (resolvido de novo na hora de começar) com
  `node.dont-reconnect`/`node.dont-fallback`: se ele some, o som fica sem ligação, **nunca cai no dispositivo padrão**
  (testado num PipeWire próprio, com um WirePlumber próprio e só dispositivos de laboratório).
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
  daemon (ou edite o `cast.toml` para `allow`); a linha "Programa" não é prova: um processo pode dar `exec` entre
  conectar e o serviço aceitar a conexão (microssegundos; aparece então, e é ele que fala, o executável novo), qualquer
  programa da pessoa pode iniciar o programa mostrado, e outro processo do **mesmo executável** pode usar a aprovação
  com o `request_id` (o id é a credencial, que só quem perguntou recebeu); **"Microfone: desligado" não garante que
  nenhum microfone seja ouvido**: o som do computador é o que sai numa saída de som, e uma saída pode levar o microfone
  (uma mistura, um loopback, um app de chamada com retorno); quando a saída pedida por nome não é de uma placa de som,
  a linha do som do computador diz isso ("virtual: pode levar um microfone"). "De uma placa" só pelo que o servidor
  PipeWire diz, nunca pelo `media.class` que o criador do nó escolhe: o nó e o dispositivo ALSA/Bluetooth que ele
  nomeia foram feitos pelo mesmo cliente, e esse cliente é o gerenciador de sessão (o `/usr/bin/wireplumber` ou
  `pipewire-media-session` do sistema, arquivo de root, processo desta pessoa, um só; outro cliente que faça placas
  anula a confiança e tudo é avisado). Isso detém um app em sandbox e um programa que finja ser o gerenciador com uma
  cópia; **não** detém um programa da mesma pessoa que rode o próprio `/usr/bin/wireplumber` do sistema com uma
  configuração sua (é o binário do sistema, desta pessoa: indistinguível do de verdade); a saída
  padrão não é conferida; não há diálogo do compositor por janela, nem registro de auditoria,
  nem aviso de que o microfone está aberto fora do daemon; as pastas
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
- **Outras páginas**: Gravação (a gravação ao vivo e a recuperação: o cartão diz que está procurando enquanto uma
  procura roda ou há outra na fila depois dela; cada procura diz também o que não julgou — o serviço gravando,
  começando, parando, terminando um arquivo ou sem responder; a pasta que não se lê; arquivos que ela lista mas não
  deixa olhar; um arquivo inacabado mudado há menos de 10 s; um com data depois de agora, observado pelo relógio
  contínuo da máquina até ficar 10 s sem mudar — e só diz "nenhuma gravação interrompida" quando julgou tudo),
  Pós-gravação, Áudio (medidores, mudo, ISO), Desempenho (replay), Controle (atalhos, programas permitidos e o arquivo
  de configuração). O indicador de gravação (ponto, estado, cronômetro) fica no cabeçalho de toda página.
- **Serviço que some**: se o processo do serviço que a janela iniciou acaba (morto, travou), a janela vê isso na hora
  (meio segundo), deixa de dizer que algo grava, diz que a gravação parou com o serviço e onde está o arquivo (a
  página Gravação o termina) e inicia o serviço de novo: em 1 s e, enquanto falhar (ou cair logo de novo), com espera
  dobrando até 30 s; volta a 1 s só depois de 30 s de serviço de pé. Um serviço que a janela não iniciou e que some
  também: a janela inicia o seu (nunca adota o que responder no lugar, veja acima). A status do serviço manda sobre os
  eventos: uma gravação anunciada por evento que o `record.status` pedido depois não confirma sai do indicador.
- **Serviço que não responde** (congelado, travado em disco ou memória): não é gravação parada. O REC fica, marcado
  "o serviço não responde…", o Parar fica, o status é perguntado de novo a cada 1, 2, 4 e 8 s, e tudo volta quando ele
  responde; o selo do serviço diz "Serviço sem resposta". Depois de 20 s, num serviço que a janela iniciou, o aviso
  oferece "Parar o serviço": aquele processo sai do lugar do serviço da janela e recebe SIGTERM e SIGCONT (ele termina
  a gravação) e, se em 5 s ainda estiver lá, SIGKILL pelo próprio `Child` dele (nunca outro processo); só depois que ele
  saiu a janela inicia outro. O tempo em que o serviço ficou parado não entra na duração do arquivo.
- **Serviço**: se o `kalango-castd` não responde no socket da pessoa, a janela o inicia como processo filho (sem
  shell, o socket é o do `$XDG_RUNTIME_DIR`, a saída vai para `castd.log` na mesma pasta) e o encerra ao sair, só se
  ela mesma o iniciou. Ele roda num grupo de processos próprio: o terminal de onde a janela foi aberta fechando (SIGHUP
  ao grupo dela) ou um Ctrl+C ali chegam à janela, que termina a gravação e então para o serviço, nunca ao serviço
  sozinho no meio da gravação. Fechar a janela durante uma gravação a termina antes: a janela some na hora e, fora
  da linha da interface, o serviço que ela iniciou recebe SIGTERM e SIGCONT (mesmo congelado, termina o arquivo),
  com espera limitada (35 s; depois, SIGKILL e o arquivo fica para a recuperação); um serviço que ela não iniciou
  recebe `record.stop` (15 s no máximo). **O daemon que a janela iniciou
  é dela**: a janela mantém aberta a sua ponta do socketpair do segredo enquanto vive, e se ela some sem fechar (trava,
  é morta com SIGKILL) o daemon vê a ponta fechar e para sozinho, como num SIGTERM (que ele sempre espera, mesmo
  herdado como ignorado): tira o socket do lugar (só o seu), recusa
  inícios novos, termina e guarda a gravação em andamento e sai; a próxima janela inicia o seu próprio daemon. Sem
  isso, o daemon órfão recusaria todo pedido (sem tratador) e uma janela nova não poderia se registrar (sem o
  segredo). Não é `PR_SET_PDEATHSIG`: esse segue a thread que criou o daemon, que na janela acaba logo depois.
- **Movimento**: molas simples implementadas no aplicativo (`motion.rs`, sem depender de outro repositório); o relógio
  de quadros só roda enquanto algo se mexe.
- **Textos**: `tr()` do `cast-core` com o catálogo pt_BR (`locales/pt_BR/app.json`); as outras 7 línguas do KalangoOS
  virão depois. Tema escuro e claro: o claro segue o tema GTK claro do sistema, ou `KALANGO_CAST_TEMA=claro`
  (`escuro` força o escuro).
- **Ver agora**: `cargo run -p kalango-cast-app` no desktop do computador, ou `scripts/ver-no-niri.sh` para abrir
  na sessão niri aninhada do KalangoOS que já está rodando (descobre o socket Wayland e o barramento D-Bus dela; não
  reinicia nada). `.desktop` e ícone: `crates/kalango-cast-app/dist/` e `assets/logo-kalango-cast.png`.
- **Atalhos** (página Controle): Ctrl+Shift+R grava/para, Alt+1…3 escolhem o perfil, M marca o momento, P pausa e
  retoma, F9 salva o replay (o mesmo que o botão "Salvar replay": diz no cartão e no aviso do alto o que o serviço
  disse do clipe, salvo ou por que não, nunca o que o arquivo parece), Ctrl+Shift+M liga/desliga o microfone antes de gravar, Ctrl+Shift+L
  entra ao vivo ou encerra, Ctrl+Shift+P é o pânico, Ctrl+Shift+H esconde todas as telas no que é gravado (de novo:
  mostra) e Ctrl+K busca ou pede ao Diretor.
- **O que não faz**: não manda a legenda como faixa da transmissão (ela vai queimada na imagem); não escolhe codificador nem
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
  Twitch e outros por RTMPS, ou um servidor RTMP) — com o encoder próprio da live sob o governador de qualidade, ou,
  com ele desligado, o próprio vídeo da gravação, sem codificar de novo; acaba com a gravação. Começar a transmitir é
  decisão da pessoa: sob `consent = "ask"` só a janela registrada pode (`live.start`). A janela pergunta pela
  transmissão que ela começou a cada segundo; se para de perguntar por 15 s (travou) ou fecha, o serviço encerra essa
  transmissão e diz por quê (`live.status` traz `ended`, o terminal do `kalango-castd` e a janela mostram). Uma
  transmissão que um script começou (sob `consent = "allow"`) é do script: segue com a janela aberta ou travada, e com
  ela fechada quando o serviço roda à parte (o `kalango-castd` iniciado no terminal ou pelo sistema). Se foi a janela
  que iniciou o serviço, fechá-la encerra o serviço, e com ele a gravação e a transmissão, de quem quer que sejam. A
  chave nunca vai para registros nem mensagens.
- **Teste de banda** ("Testar banda" na página Transmissão, `live.test` no serviço): mede quanto a conexão leva até
  cada destino ligado, todos ao mesmo tempo (é assim que a live os divide), por 6 s, sem gravação e sem a tela: cada
  destino recebe uma publicação curta de uma imagem de teste sintética (macroblocos `I_PCM` de H.264, que qualquer
  decodificador lê e cujo tamanho é fixo; nenhum encoder é aberto), sem som. O que conta é o que o servidor confirmou
  ter recebido (`tcpi_bytes_acked` do `TCP_INFO` do kernel), não o que foi escrito no socket, descontado o começo do
  TCP (o primeiro quarto, no mínimo 1 s); "estável" quando a taxa de cada meio segundo varia menos de um quinto em
  torno da média; "pelo menos" quando o teste chegou ao teto dele (60 Mbit/s). A Twitch tem um modo de teste
  (`?bandwidthtest=true` na chave: nada é mostrado); as outras plataformas recebem a publicação de teste, e a página
  diz isso, pelo nome, antes do resultado — uma transmissão configurada para entrar no ar sozinha ao receber sinal a
  mostra. A sugestão é ¾ da parte de cada destino menos o som e o protocolo (160 kbit/s), em passos de 100 kbit/s;
  "Usar … na live" a guarda como taxa máxima do governador. Nunca roda com uma live no ar (dividiria a conexão), um
  teste por vez, e só a janela da pessoa pede (qualquer conexão do próprio processo dela, verificada pelo kernel: o
  teste leva segundos e não ocupa a conexão por onde chegam as perguntas de consentimento). Fechar o serviço encerra
  um teste na hora (um envio preso numa conexão lenta é cortado).
- **Governador de qualidade** (chave "Automático", ligada por padrão; a escolha fica em `transmissao-ajustes.json`,
  privado como os destinos): com ele a live tem um encoder próprio — NVENC (ou o da gravação, ou o OpenH264) numa
  thread própria, com um contexto de GL que compartilha as texturas da captura. A thread da captura só faz uma cópia
  na GPU (blit) do quadro que a gravação acabou de codificar para uma textura livre de um anel de três, e uma cerca
  (fence); sem textura livre, a cópia não é feita: nada na captura espera pela live. O encoder da live codifica a
  degrau escolhido e entrega ao hub da live. A escada começa na imagem da gravação (até 1920 × 1080) à taxa pedida
  ("Usar … na live") ou à da gravação (até 6 Mbit/s): primeiro 70 % e 50 % da taxa, depois menos quadros por segundo
  (no perfil Gamer, menos linhas primeiro), depois os dois, depois uma imagem menor ainda e, por último, 360p a 15
  quadros com um décimo da taxa; no último degrau com a conexão ainda curta, a página avisa que a live perde quadros
  (e a gravação não). Quem decide olha os
  destinos 4 vezes por segundo: o que espera para sair (a mídia na fila do destino mais os bytes não enviados do
  socket, que fica pequeno com `TCP_NOTSENT_LOWAT` de um quarto de segundo da taxa, entre 16 e 128 KiB), quadros
  perdidos e o que saiu por segundo. Desce
  quando a espera passa de 600 ms (ou de 300 ms crescendo), ou se perdeu quadro: direto para o degrau que cabe em
  85 % do que a conexão levou, e a mídia já na fila é descartada (o próximo quadro é chave: a latência volta na hora).
  Sobe um degrau por vez depois de 10 s de conexão boa; um degrau que não se segurou espera o dobro na próxima vez
  (até 2 min; esquecido depois de 3 min). A taxa, os quadros por segundo e o tamanho mudam no mesmo
  encoder (`nvEncReconfigureEncoder`), e um tamanho novo manda o cabeçalho AVC novo no meio da conexão, como o FLV
  prevê (o `ffmpeg` recebe e decodifica as duas resoluções; nenhuma plataforma de verdade foi testada). Se o encoder da live não pode rodar
  (sem GPU, sem sessão), a live segue com o vídeo da própria gravação e a página diz por quê. A gravação nunca é
  tocada: tem o encoder e o arquivo dela. Desligado, a live leva o vídeo da gravação (um encoder só), como antes.
  Medido (`cargo test -p cast-engine --test bandwidth --test governor`, um `ffmpeg -listen` local atrás de um proxy
  que limita a banda): o teste de banda mede 3974 kbit/s num enlace de 4000; com o enlace caindo de 10 para
  1,5 Mbit/s o governador desce em cerca de 1 s sem reconectar, e sobe um degrau a cada 10 s de conexão boa; na GPU (uma
  cena 1920 × 1080 com NVENC) o enlace a 700 kbit/s leva a live a uma imagem menor em 2 a 3 s e o `ffmpeg` decodifica as duas
  resoluções sem erro. O que a live custa à gravação (`cargo test -p cast-engine --test governor -- --ignored measure`:
  1080p60, a máquina carregada, cada caso em turnos com a gravação sozinha): quadros que passam do tempo de um quadro,
  1,7 % sem live, 1,7 % com ela no ar, 1,5 % enquanto muda de tamanho. **Começar a live atrasa uns 3 quadros da
  gravação, uma vez**: abrir um encoder segura o driver da GPU para todos, mesmo em outra thread; por isso ele é aberto
  só ali (reabri-lo a cada mudança de tamanho, como era antes, atrasava uns 2 quadros por mudança).
- **Legendas ao vivo** (página Legendas): só com a chave ligada o microfone é lido; cada 4 s de fala vira uma legenda
  na tela (e queimada no vídeo antes disso, quando o modelo acompanha: veja "Cenas") e, durante uma gravação, uma deixa de `<arquivo>.vtt` ao lado dela (nunca troca um `.vtt` de outro programa;
  se não puder salvar, a página diz por quê). O começo e o fim da gravação também: o pedaço que cruza o começo, uma
  pausa, a volta dela ou o fim entra pela parte de dentro da gravação, e desligar as legendas entrega o pedaço que
  estava enchendo; o que se diz antes da gravação, numa pausa ou depois do fim nunca entra. Antes do modelo de voz, um detector de fala treinado (Silero VAD, MIT,
  embutido no binário e rodado na CPU com o tract: `crates/cast-vad`, detalhes e medidas em `docs/MODELO-VAD.md`)
  decide se alguém falou: ruído, música, sons do sistema e de jogos não vão ao modelo; uma resposta curta só vira
  legenda quando o detector teve certeza da fala; um "Obrigado."/"Thank you."/"Gracias." sozinho (em qualquer forma,
  também repetido em qualquer língua: "Obrigadas!", "Muito obrigado, muito obrigado.", "THANK YOU", "Thank you, thank
  you.", "Gracias, gracias, gracias.") só quando dito com clareza — uma voz que cabe nas palavras ditas (de 130 ms
  a sílaba, na fala rápida, a 250 ms a sílaba ou 550 ms a palavra, devagar, mais as pausas) e de que o detector
  teve certeza toda, menos a rampa do começo e do fim (o modelo os escreve a partir de sons: um carregador, fala através
  da parede, uma multidão) —; uma palavra só não vira legenda de segundos de fala ("Okay." de 3 s de fala em outra
  língua); e respostas só de hesitações ("So uhm, uh,") ou de códigos ("RKA4JL –") nunca viram. Um
  pedaço que não é claramente fala (menos de 3 s de fala de que o detector teve certeza, ou levantado pelo ganho) é
  transcrito duas vezes, a segunda a partir de 250 ms depois (o pedaço curto do começo ou do fim da gravação, de uma
  pausa ou de desligar as legendas também, a partir de um quarto dele), e só vira legenda se as duas respostas dizem o mesmo (o
  que o modelo inventa de um som que ninguém entende muda de uma vez para a outra). Uma resposta em outro idioma que o
  escolhido, quando outra veio nele, é tradução e não conta (vale uma terceira tentativa; o idioma vem das palavras
  pequenas e das grafias de cada língua, e a tradução se vê comparando as respostas); uma de 4 palavras ou mais de
  que o modelo teve 0,85 de confiança fica quando as outras quase nada dizem (nada, uma dessas frases, uma ou duas
  palavras, uma tradução, uma forma inventada como "[Música]"). Com um `kalango-agente` que diz quão seguro estava (`confianca` no `--json transcrever`,
  declarado pela marca ou por `capacidades`), uma resposta abaixo de 0,60, ou que bateu no teto de tokens (`cortada`),
  nunca vira legenda. Números e limites em `docs/MODELO-VAD.md`. Escolha o "Idioma falado" (Português, English;
  Español só com um `kalango-agente` que diz transcrever em espanhol em `capacidades` — o publicado pedia inglês ao
  modelo —, e a página diz por que quando não pode; se `capacidades` não respondeu, ele é perguntado de novo depois, e
  a página olha de novo a cada 20 s): com outro que o falado, o modelo traduz ou escreve hesitações, e
  muitas legendas caem; a página avisa quando as respostas vêm seguidas em outro idioma. Canto vira a letra cantada (é fala: fica). Fala tocada de trás para a frente vira texto inventado: o
  detector a ouve como fala e o modelo escreve palavras. Precisa do `kalango-agente` do KalangoOS com o modelo de voz
  (`kalango-agente transcrever`); nada sai do computador. O servidor do modelo de voz (LFM3-Audio, uns 2,5 GB de
  memória da GPU) é do `kalango-agente`, não da janela: continua rodando depois que a janela fecha. O `kalango-agente`
  encerra os servidores ociosos há mais de 10 min — voz, visão e, no ramo `agente-cast-seguro`, também o de texto — a
  cada vez que roda um comando que usa modelo (`encerrar_ociosos`, no KalangoOS; consultas como `capacidades` não
  encerram nada); se nada mais o chamar, o servidor fica até a sessão acabar. Se o `kalango-agente` desistir de iniciar o
  modelo (ele espera uns 2 min; disco ou GPU lentos levam mais), as legendas esperam 3 min antes de tentar de novo: um
  segundo começo subiria outro servidor enquanto o primeiro ainda carrega, e o primeiro ficaria sem dono (limite do
  `kalango-agente`, na lista do KalangoOS). As legendas nunca pedem dois pedaços ao mesmo tempo (um trabalhador só). Com o Diretor ligado, o servidor do modelo
  de texto (LFM3) também fica depois que a janela fecha, até o `encerrar_ociosos` o achar ocioso há mais de 10 min.
- **Diretor IA** (página Diretor): desligado ("Modo manual" ligado) até a pessoa escolher Só observa, Propõe ou Age com
  limites; então lê as legendas da gravação e pergunta ao modelo local se começou um assunto novo; propõe o capítulo,
  ou o marca sozinho se a pessoa deixou (`record.mark`), e desfaz pela própria gravação (`record.unmark`). Desligado,
  não guarda nada do que se diz. Precisa do comando `kalango-agente diretor`, que vem com a integração do Kalango Cast
  no KalangoOS (ramo `cast-integracao`). O Kalango Cast nunca roda um `kalango-agente` com um comando que ele talvez
  não tenha: o publicado (0.1.2) toma uma palavra que não conhece como um pedido ao agente geral do sistema, com as
  ferramentas dele. Por isso, ao ligar o Diretor, procura no próprio arquivo do programa (sem rodá-lo, uma vez por
  sessão) a marca `kalango-agente:comando:diretor` ou a pergunta do Diretor da integração; sem elas o Diretor não liga
  e a página diz por quê. Um script que embrulha o `kalango-agente` pode trazer a marca num comentário. O que roda é uma cópia selada
  em memória dos bytes verificados; um programa a recebe fechada para tudo o que ele inicia, mas um script não (o
  interpretador a abre pelo nome), então o descritor da cópia fica aberto para o script e para o que ele iniciar.
- **O Diretor depois de gravar** (Pós-gravação, e "Pedir resumo ao Diretor" no cartão da recuperação): **resumo** pelas
  legendas (`.vtt`), em partes quando é longa, com Parar; sem legendas, diz que não há (nada é transcrito em silêncio).
  **Títulos**: um clique copia, "Renomear" dá o nome à gravação e aos arquivos dela, todos ou nenhum, com Desfazer.
  **Destaques em 9:16**: momentos em volta dos marcadores e dos trechos falados, com nota do modelo; a pessoa escolhe, e
  cada um vira um MP4 1080 × 1920 ao lado da gravação (do arquivo 9:16 dela, quando há; senão o meio da imagem, ou ela
  toda entre faixas), com as faixas de som misturadas e a legenda na imagem, no codificador das gravações, fora da
  interface; nunca durante uma gravação. Precisa de `kalango-agente diretor-gravacao` (procurado no arquivo, como o
  `diretor`); sem ele, só os destaques dos marcadores.
- **Buscar ou pedir ao Diretor** (Ctrl+K): uma lista fechada do que o app já faz (páginas, cenas, marcar, clipe, mudo,
  pausa, esconder telas, pasta). As palavras decidem primeiro, sempre do mesmo jeito; o que elas não resolvem vai, com
  Enter, ao modelo local, que só escolhe um item da lista, e ele espera outro aperto. Começar ou parar uma gravação ou
  transmissão não está na lista. Trocar de cena e mudo enquanto grava pedem a permissão da página do Diretor e a
  aprovação, e valem só para a gravação e a cena em que foram pedidos.
- **Esconder janelas privadas e senhas** (página Diretor; desligado até a pessoa ligar): enquanto um gerenciador de
  senhas conhecido, ou uma janela marcada (pelo app ou por palavras do título), está aberto numa tela, **a tela inteira**
  vira um quadro liso antes do codificador: no arquivo, na transmissão, nos clipes e na prévia. Nunca só o retângulo da
  janela: menus e dicas saem dele, ele se mexe ao abrir e fechar, e os espaços da tela deslizam num gesto que o compositor
  não avisa; por isso conta em qualquer espaço daquela tela, e por mais 1,5 s depois de fechar. Quais janelas estão abertas
  quem diz é o niri (IPC); o que não se sabe (o niri sumiu, uma janela sendo arrastada) cobre tudo, e numa sessão que não
  diz a opção some e a página explica. Não cobre o que não é janela (avisos, telas de senha em camada própria). Não usa
  modelo de visão.
- **Testado**: testes de unidade e de integração com o serviço de verdade num socket (inclusive pelo caminho real da
  janela: registro, `live.start` pela conexão registrada, perguntas pelo `call()`); os testes `#[ignore]` das legendas
  usam o modelo de voz real (`KALANGO_AGENTE=… KALANGO_CAST_FALA=… KALANGO_CAST_RUNAWAY=… KALANGO_CAST_CORPUS=… cargo
  test -p kalango-cast-app captions -- --ignored`). De ponta a ponta, com os binários de verdade num Xvfb (a janela
  iniciando o próprio `kalango-castd`, um ScreenCast de teste num barramento privado, gravação pedida pelo RPC com
  som desligado, "Ir ao ar" clicado na janela, um `ffmpeg -listen` local como plataforma): a transmissão ficou no ar
  enquanto a janela respondia (o `ffmpeg` recebeu 64,8 s) e, com a janela congelada (SIGSTOP), acabou 16 s depois
  com o motivo no `live.status` e na página.

## obs-websocket (Stream Deck, macros)

A página Controle tem um servidor do protocolo obs-websocket 5, para o Stream Deck, macros e programas que já falam
com o OBS. É um servidor de rede dentro da janela, e por isso:

- **Desligado por padrão.** Liga na chave da página; a escolha fica em `$XDG_CONFIG_HOME/kalango/cast/obs-websocket.json`
  (só do dono: modo 0600, escrito ao lado e renomeado, nunca por um link). Porta 4455 (a do OBS; 1024 ou acima). Se a
  porta já é de outro programa (o próprio OBS aberto), a página diz na hora que não deu para ouvir nela.
- **Senha sempre.** Gerada aqui com 24 caracteres do gerador do kernel (sem aleatoriedade o servidor não liga); a
  página mostra, copia e troca. Todo cliente se autentica pelo desafio do obs-websocket 5 (SHA-256 com sal e desafio
  novos a cada conexão; a senha nunca passa pela rede), comparado em tempo constante.
- **Só esta máquina**, a menos que a pessoa marque "rede local": então ouve em todas as interfaces (0.0.0.0) mas
  fecha na hora quem não vem de um endereço privado (IPv4 privado ou de enlace local, IPv6 fc00::/7 e fe80::/10). A
  conexão não é cifrada (o protocolo é ws://): na rede local, quem vê o tráfego vê os comandos.
- **Limites.** No máximo 8 clientes; quem não se identifica em 10 s, ou abre a conexão um byte por vez por mais de
  3 s, é fechado; mensagens de até 64 KiB.
- **O que um cliente pode pedir:** GetVersion, GetRecordStatus, GetStats, StartRecord, StopRecord, ToggleRecord,
  PauseRecord, ResumeRecord, ToggleRecordPause, CreateRecordChapter, SaveReplayBuffer, GetReplayBufferStatus,
  GetSceneList e SetCurrentProgramScene (as cenas são os perfis do Estúdio). **Começar a gravar, ou retomar uma
  pausa, passa pela pessoa**: a janela pergunta antes, como no botão Gravar, e só um "sim" grava (decidido de novo com
  o estado da hora da resposta). Parar, pausar, marcar capítulo e salvar o replay não perguntam.

## Controle pelo celular

A página Controle serve, da própria janela, uma página pequena para o celular na rede local: Gravar/Parar, Marcar,
as cenas do perfil e o estado (gravando, pausado, há quanto tempo). Não há app nem nuvem: o navegador do celular abre
`https://<endereço deste computador>:4460/`. É um servidor de rede dentro da janela; o raciocínio de segurança:

- **Desligado por padrão.** Liga na chave do painel; a escolha, o certificado, a chave dele e a lista de celulares
  ficam em `$XDG_CONFIG_HOME/kalango/cast/celular/` (pasta 0700, arquivos 0600 escritos ao lado e renomeados, nunca
  por um link). Desligar fecha a porta na hora.
- **Só a rede local.** Ouve em todas as interfaces, mas fecha na hora, sem thread, quem não vem de um endereço privado
  (IPv4 privado ou de enlace local, IPv6 fc00::/7 e fe80::/10) ou desta máquina. Nunca a internet. (`KALANGO_CAST_CELULAR_ENDERECO`
  limita a escuta a um endereço deste computador.) No máximo 8 conexões; a negociação TLS e o pedido inteiro (cabeçalho até 8 kB, corpo até 4 kB pelo `Content-Length`; corpo em
  pedaços não é aceito) têm de chegar em 5 s; uma conexão, um pedido.
- **HTTPS com certificado deste computador.** ECDSA P-256 feito aqui (rcgen) para os endereços locais e guardado; com
  outro endereço, outro certificado. O navegador avisa uma vez (não há autoridade que o assine); o painel mostra a
  impressão digital (os 8 primeiros bytes do SHA-256) para a pessoa conferir nos detalhes do aviso. Um navegador não
  aceita "fixar" um certificado por um QR code, por isso a confiança não depende só dele: vem do emparelhamento.
- **Emparelhamento.** Nada do estúdio aparece sem ele. O QR code leva o endereço com um segredo de 128 bits depois do
  `#` (o navegador nunca o manda num pedido nem num Referer; a página o apaga da barra de endereço e o usa uma vez); o
  código de 6 dígitos é o mesmo convite para digitar. Os dois valem 2 minutos, uma vez só, e só há um convite
  enquanto a página Controle está à vista; 5 tentativas erradas de um
  convite fazem outro; 5 falhas de um endereço (códigos ou chaves erradas) o bloqueiam por 10 minutos. Código certo
  não basta: **a janela pergunta à pessoa** ("Emparelhar este celular?", com o nome que ele deu e o endereço). Com o
  sim, o celular recebe uma chave própria de 256 bits, que guarda no navegador e manda em cada pedido
  (`Authorization: Bearer`); aqui fica só o SHA-256 dela, comparado em tempo constante. A lista mostra cada celular,
  quando foi usado e de onde. "Revogar" vale na hora: a chave deixa de abrir, as conexões abertas daquele celular são
  cortadas e um pedido dele à espera de resposta não vale mais; desligar a chave do painel corta todas.
- **O que não se consegue gravar não volta.** Se a lista (ou a escolha de desligar) não puder ser gravada, o arquivo
  antigo é apagado, a janela diz por quê e tenta de novo; se nem apagar der, o controle fica desligado. Um celular que
  não pôde ser gravado não é emparelhado, e numa pasta em que não se pode gravar nem a lista nem a chave ligada valem.
  Fechar a janela logo depois de revogar espera a gravação (até 5 s). Sobram dois casos: disco só de leitura ao revogar,
  Kalango Cast fechado assim e disco gravável de novo ao reabrir (a lista antiga vale, e por isso a janela pede para
  conferi-la); e o processo morto à força, ou o disco parado por mais de 5 s, no instante em que se revoga.
- **O que um celular pode.** Ver o estado, parar, marcar e trocar de cena (como os botões e o Alt+1…9 do Estúdio);
  **começar ou retomar uma gravação
  sempre pergunta na janela**, mesmo com `consent = "allow"`: Enter, Esc e o silêncio são "não" (a pergunta some
  sozinha em 55 s, antes de o celular desistir), o sim só vale se o celular ainda está emparelhado e o controle ligado,
  e é decidido de novo com o estado da hora. Uma pergunta por vez; quem ouviu um "não" espera 20 s. Parar, marcar e ver
  o estado respondem mesmo com a pergunta aberta. Cada celular faz no máximo 3 pedidos por segundo (5 de uma vez).
- **A página.** HTML sem nada de fora, `Content-Security-Policy` que só deixa rodar o script e o estilo da própria
  resposta (nonce novo a cada vez), sem quadros (`frame-ancestors 'none'`, `X-Frame-Options`), `no-store`,
  `no-referrer`; os textos entram como texto, nunca como marcação. A chave vai num cabeçalho, nunca num cookie: outra
  página não a envia por engano (sem CSRF); um pedido com o `Origin` de outro site é recusado, e um POST que não é
  JSON também (o de um formulário de outra página, que o navegador mandaria sem perguntar). O certificado é só para
  os endereços locais: um nome de outro site que aponte para cá (DNS rebinding) não passa do TLS.
- **O que sobra.** Alguém na mesma rede que intercepte o celular no momento do emparelhamento e o faça aceitar o
  certificado dele (o aviso é parecido com o deste) poderia repassar o código e receber a chave, se a pessoa confirmar
  na janela; por isso a janela mostra o endereço de quem pede, a lista mostra de onde cada celular fala, e com a chave
  ninguém começa a gravar sem a pessoa. Na rede local o tráfego é cifrado; quem só olha não vê a chave nem os comandos.

## Usar

```sh
cargo build --release
target/release/kalango-cast sources                         # monitores e janelas
target/release/kalango-cast caps                            # codificadores desta máquina

target/release/kalango-castd &                              # o serviço (o app inicia o seu; sem app, este)
target/release/kalango-cast record --seconds 30 --out gravacao.mp4   # pede ao serviço: a pessoa aprova no app ou com o approve
target/release/kalango-cast record --window 12 --no-mic --out janela.mp4   # --overwrite troca uma gravação anterior
target/release/kalango-cast record --area DP-1:100,100,1280x720 --codec hevc --out area.mp4
target/release/kalango-cast rpc record.start '{"source":{"kind":"monitor","connector":"DP-1"},"path":"'"$HOME"'/Videos/a.mp4"}'   # consent_required: o código aparece no terminal do kalango-castd, e este comando espera
target/release/kalango-cast approve CÓDIGO                  # a pessoa aprova (outro terminal); o record.start que espera segue sozinho
target/release/kalango-cast rpc record.status
target/release/kalango-cast rpc record.stop
```

Métodos do serviço: `capabilities` (com `ids_from`: todo id deste serviço vem depois dele), `sources.list` (com as câmeras), `record.start` (`source` ou `scene`, `path`, e opcionais `collection` — as cenas para onde a gravação pode trocar —, `formats`, `encoder`,
`codec`, `fps`, `bitrate_kbps`, `desktop_audio`, `mic` (ligado, desligado ou o nome de um dispositivo), `cursor`,
`overwrite`, `iso_audio` (um arquivo a mais por som, ao lado), `replay_s` (0 a 600: os últimos segundos guardados na
memória) e `request_id` (o pedido em espera, perguntado de novo); um campo de tipo errado é recusado), `record.status`
(durante um início lento responde `starting: true`, e `record.stop` cancela esse início; fora isso: quadros por segundo,
perdidos, codificador, latência, taxa de bits, CPU, GPU, marcadores, pausa, o que capta, `origin_ns` — o começo desta
gravação, um por gravação — e `running_since_ns` — desde quando grava sem pausa; `finishing`, o que está terminando no
disco; e, sem gravação, `last`: o que a última gravação parada cobriu), `record.stop`, `record.pause` e
`record.resume`, `record.mark` (`label`: um marcador no arquivo de marcadores ao lado; opcional `at_s`, um momento já
gravado) e `record.unmark` (`at_s`, `label`), os dois com `path` e `origin_ns` opcionais que recusam a marca feita para
outra gravação, `record.replay` (salva os últimos `replay_s` segundos como um clipe), a transmissão: `live.start`
(`destinations`: lista de `{name, url, key}`), `live.stop` e `live.status` (`live`: o estado de cada destino — o que o
servidor confirmou ter recebido, `sent_bytes` pelo `bytes_acked` do TCP e `kbps` dos últimos 2 s; `frames` escritos,
`dropped` e `dropped_audio` deixados de fora; `queued_bytes` no socket, `delay_ms` de atraso e `slow` com um aviso em
palavras quando a rede é mais lenta que a transmissão (2 s de atraso ou quadros perdidos nos últimos 10 s; com 4 s de
atraso o que espera é descartado até o próximo quadro-chave e contado); um servidor que recusa a chave (resposta de
erro, ou três fechamentos seguidos antes de aceitar a publicação) deixa o destino parado com "chave recusada…", e uma
rede fora do ar continua reconectando com espera crescente até 30 s; `ended`: por que o serviço encerrou a última),
`live.caption` (`text`, `top`, `spoken`: uma legenda na faixa de legendas da
transmissão, CEA-608 no vídeo; só a janela, com o segredo, e só o que foi dito — `from_ns` a `to_ns` — com a gravação
correndo sem pausa, o microfone captado e sem mudo e a transmissão já no ar), as cenas: `scene.switch` (`index`,
`transition`) e `scene.relink` (só a janela registrada, sob `ask`), `audio.mute` (`desktop` e/ou `mic`: silêncio no lugar
do som do computador e/ou do microfone, no arquivo e na live, ou o som de volta: a tecla de pânico; vale para uma gravação
que ainda está começando, desde a primeira amostra, e `record.start` aceita o mesmo em `muted`; o que se diz com o
microfone mudo também não vira legenda, e a que estava na imagem some na hora: `mic_muted_since_ns` e `mic_back_ns` no
estado; só a janela registrada, sob `ask`), `privacy.set` (`on`, `marked`: cobre as telas com janelas privadas),
`privacy.now` (`on`: cobre todas as telas e janelas na hora) e `privacy.status` (só a janela registrada, sob `ask`),
`scene.picture` (uma imagem da cena mudou: as legendas), `preview.start`/`preview.status`/
`preview.stop`/`preview.open` (a imagem ao vivo antes de gravar, só para a janela, aprovada como uma gravação), e o
consentimento: `consent.approve` (`token`, e `scope`: `once`,
`session` ou `always`, como `facts.scopes` diz) e `consent.deny` (`token`), `consent.grants` e `consent.revoke` (`key`),
`consent.cancel` (quem perguntou retira o pedido) e `consent.handler.register` (para a janela; veja "Privacidade e
consentimento"). Pausar, retomar, marcar, desfazer um marcador, salvar replay e parar uma gravação só valem para o
programa que a iniciou com a aprovação da pessoa (ou um processo seguinte do mesmo executável, quando não foi a janela)
e para a janela — pausar e retomar seguem a mesma regra, então quem pausou pode retomar e uma gravação nunca fica presa
na pausa sem a janela; começar a transmissão, só a janela; qualquer outro recebe -32009 ou -32003 (num serviço com
`consent = "allow"` não há essa restrição). `record.start` confere a pasta e o arquivo (a pasta existe e dá para
gravar nela, o arquivo não existe — ou `overwrite`) antes de perguntar à pessoa. O `last_error` do `record.status` é o
erro mais novo para quem lê: a falha da última gravação (só some quando outra gravação começa de fato) ou, para o
programa que pediu, o fim do seu próprio último pedido que não gravou nada (recusado, negado, expirado), quando é mais
novo. Um pedido nunca apaga nem esconde a falha de outra gravação para os demais.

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

## Arquivos de projeto para outros editores

Em **Pós-gravação**, "Outros editores (arquivo de projeto)" salva a gravação escolhida como um projeto que outro editor
abre, sem copiar nem recodificar nada: o arquivo aponta para o MP4 onde ele está (URL `file://`, com espaços, `·` e
acentos codificados). Cada botão abre o diálogo de salvar na pasta da gravação, com o nome já pronto ao lado dela; o
resultado aparece logo abaixo dos botões. O código está em `crates/kalango-cast-app/src/project_export.rs`.

O que vai no projeto:

- **A imagem** da gravação, numa faixa de vídeo, do começo ao fim (arredondado para baixo: o clipe nunca pede mais
  quadros do que o arquivo tem).
- **O som**: das faixas ISO (`<nome> · ISO <som>.mp4`) quando há uma para cada som da gravação, cada uma numa faixa de
  áudio, alinhadas no início; senão, das faixas de som da própria gravação. Nunca os dois: as faixas ISO têm os mesmos
  sons da gravação, e cada som tocaria em dobro.
- **Os marcadores** (`<arquivo>.marcadores.json`, tecla M ou a bandeira durante a gravação), cada um no quadro mais
  próximo, com o seu nome (sem nome: o horário); um feito depois do último quadro fica no último. Um arquivo de formato
  (`<nome> · 9x16.mp4`) ou uma faixa ISO escolhidos na lista levam os marcadores da gravação a que pertencem.
- **Trocas de cena: não.** O motor não registra quando a cena mudou (nenhum arquivo ao lado da gravação diz isso), então
  a gravação é um clipe só.
- **Taxa de quadros**: a captura de tela tem taxa variável (um quadro quando a tela muda, nenhum enquanto ela está
  parada), então a média fica abaixo da taxa da captura (no laboratório, 25,1 quadros por segundo de uma fonte de
  30 Hz cujo primeiro quadro ficou 0,8 s). O projeto usa o intervalo mais comum entre quadros (lido do MP4, em ms),
  arredondado para 24, 25, 30, 50 ou 60; sem ele, a média. Abaixo de 20 quadros por segundo (tela quase parada) nenhum
  dos dois diz a taxa da captura, e vale 60, a do motor. Todo tempo do projeto é um número inteiro de quadros.

| Botão | Arquivo salvo | Formato | Como abrir | O que o editor lê |
|---|---|---|---|---|
| DaVinci Resolve | `<nome> (DaVinci Resolve).fcpxml` | FCPXML 1.9 | File › Import › Timeline | uma linha do tempo com a gravação, as faixas ISO ligadas abaixo dela (a gravação entra só com a imagem), e os marcadores como marcadores (`marker`) |
| Premiere Pro | `<nome> (Premiere Pro).xml` | XML do Final Cut Pro 7 (`xmeml` versão 4) | File › Import | uma sequência: a imagem em V1, cada som numa faixa de áudio (as faixas da própria gravação ligadas à imagem; as ISO, cada uma de seu arquivo), os marcadores no clipe da imagem |
| Final Cut Pro | `<nome> (Final Cut Pro).fcpxml` | FCPXML 1.9 | File › Import › XML | o evento "Kalango Cast" com um projeto igual ao do Resolve, mas com os marcadores como marcadores de capítulo (`chapter-marker`), que o Final Cut leva para os capítulos do arquivo exportado |
| .otio | `<nome>.otio` | OpenTimelineIO (JSON: `Timeline.1`, `Clip.2`, `ExternalReference.1`, `Marker.2`) | editores que leem OTIO | uma faixa de vídeo com a gravação e os marcadores no clipe; uma faixa de áudio por faixa ISO (sem ISO, uma faixa com o arquivo da gravação: o OTIO não aponta para uma faixa de dentro de um arquivo) |

O FCPXML 1.9 é o primeiro com `media-rep` (Final Cut Pro 10.4.7 em diante; o DaVinci Resolve importa FCPXML). O som das
gravações é Opus dentro do MP4: o arquivo de projeto só aponta para ele, e um editor que não decodifica Opus mostra os
clipes sem som (o Kalango Cast não recodifica).

**Como foi conferido.** Os testes (`cargo test -p kalango-cast-app project_export`) geram os quatro arquivos de
gravações escritas pelo próprio gravador (com e sem faixas ISO, sem imagem, sem marcadores, com 1000 marcadores, 48
horas a 60 q/s, nomes com acentos, `&<>"'`, `#`, `%`, `?` e bytes que não são UTF-8) e os leem de volta: estrutura,
cada referência resolvida (`ref`, `format`, `file id`, `linkclipref`), cada tempo na grade de quadros e dentro do clipe,
cada URL decodificada de volta ao caminho; o `xmllint` (libxml2) confere os XML, quando está instalado. O FilmCraft
deste computador abriu pela linha de comando (`filmcraft <arquivo>`) os de uma gravação feita e exportada pela janela: a
imagem e o som nos três formatos, o marcador na régua no FCPXML (nos outros ele vai no clipe, e não se viu). DaVinci
Resolve, Premiere Pro e Final Cut Pro não estão nesta máquina: o que a tabela diz deles segue a documentação dos
formatos, não um teste neles.

**Automático ao terminar.** Com a chave ligada, quando uma gravação feita por este app acaba (o arquivo terminado no
disco), os arquivos de projeto escolhidos ali são gravados ao lado dela — nunca por cima de um arquivo que já existe
(`<nome> (2).otio`, `(3)`…) — e, se pedido e o FilmCraft estiver instalado, o projeto abre no FilmCraft (o `.otio`
quando escolhido). A escolha fica em `$XDG_CONFIG_HOME/kalango/cast/pos-gravacao.json` (arquivo privado, 0600). Gravações
de outros programas que este app parou não entram. O que o desenho diz do Diretor IA ("envia os destaques para o
FilmCraft") não está aqui: o motor ainda não acha destaques.
