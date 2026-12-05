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

Este repositório tem o **motor** (fase 1): grava um monitor, uma janela ou uma área da tela, com o som do computador
e o microfone, num MP4 que sobrevive a quedas, e **transmite a gravação ao vivo** (RTMP/RTMPS, até 8 destinos); e a
**janela** (`kalango-cast-app`, GTK4) que fala com o serviço, com a Transmissão, as **Legendas ao vivo** (o modelo de
voz local, LFM3-Audio) e o **Diretor IA** (capítulos pelo assunto, com o modelo local). A janela é o começo do estúdio
desenhado no Design System do KalangoOS (página "34 · Kalango Cast"): não há cenas com várias fontes nem mixer ainda.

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

- **O que mostra**: no alto, o indicador (ponto, estado, cronômetro quando grava), o estado do serviço e o botão
  Gravar/Parar; à esquerda, as **cenas** (perfis Gamer, Trabalho e Podcast: só mudam a configuração do motor,
  quadros/s, taxa de bits e quais sons) e as **fontes** (monitores e janelas que o niri oferece); à direita, cartões
  que se arrumam em quantas colunas couberem (prévia, saúde da gravação com quadros/s, perdidos, codificador, taxa
  de bits, tamanho, CPU e GPU, e a saída com a pasta, `~/Vídeos` por padrão, que precisa ser sua). Em janela estreita
  a barra lateral vai para cima dos cartões.
- **A prévia não é uma imagem**: o motor ainda não manda quadros para a janela. A área diz, com o motivo real, se a
  captura está disponível, se faltam fontes ou se o serviço não está lá; durante a gravação diz o tamanho e o
  codificador. Nada é simulado.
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
- **O que não faz**: várias fontes e cenas compostas, mixer, gravação ISO separada; não
  mostra a imagem ao vivo; não queima a legenda no vídeo nem a manda como faixa da transmissão; não escolhe codificador nem codec (H.264 e o melhor disponível); a escolha de fonte
  só tem monitor inteiro ou janela (a área está no serviço, não na janela).

## Transmissão, legendas e Diretor

- **Transmissão** (página Transmissão, `live.*` no serviço): a gravação vai também para os destinos ligados (YouTube,
  Twitch e outros por RTMPS, ou um servidor RTMP), sem codificar de novo; acaba com a gravação. Começar a transmitir é
  decisão da pessoa: sob `consent = "ask"` só a janela registrada pode (`live.start`). A janela pergunta pela
  transmissão que ela começou a cada segundo; se para de perguntar por 15 s (travou) ou fecha, o serviço encerra essa
  transmissão e diz por quê (`live.status` traz `ended`, o terminal do `kalango-castd` e a janela mostram). Uma
  transmissão que um script começou (sob `consent = "allow"`) é do script: segue com a janela aberta ou travada, e com
  ela fechada quando o serviço roda à parte (o `kalango-castd` iniciado no terminal ou pelo sistema). Se foi a janela
  que iniciou o serviço, fechá-la encerra o serviço, e com ele a gravação e a transmissão, de quem quer que sejam. A
  chave nunca vai para registros nem mensagens.
- **Legendas ao vivo** (página Legendas): só com a chave ligada o microfone é lido; cada 4 s de fala vira uma legenda
  na tela e, durante uma gravação, uma deixa de `<arquivo>.vtt` ao lado dela (nunca troca um `.vtt` de outro programa;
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
- **Diretor IA** (página Diretor): desligado (Manual) até a pessoa escolher Só observa, Propõe ou Age com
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

Métodos do serviço: `capabilities`, `sources.list`, `record.start` (`source`, `path`, e opcionais `encoder`,
`codec`, `fps`, `bitrate_kbps`, `desktop_audio`, `mic`, `cursor`, `overwrite`, `iso_audio`, `replay_s`; um campo de tipo
errado é recusado), `record.status` (durante um início lento responde `starting: true`, e `record.stop` cancela esse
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
