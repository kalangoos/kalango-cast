# Telas do Kalango Cast: plano de construção

Desenho: página "34 · Kalango Cast" do `KalangoOS-DesignSystem.figcraft` (worktree `conhecimento` do repositório de
design) e os PNGs em `exports/vitrine/34-Kalango_Cast/`. O desenho é a fonte da verdade.

## Ordem
1. **Casca** igual aos apps irmãos (Mind, Train): barra lateral de ícones, cabeçalho com marca, busca ("Buscar ou pedir ao
   Diretor"), Ctrl K, menu e botões da janela; tokens escuro/claro; widgets; molas; ícones gerados do desenho.
2. **Estúdio** (perfil Trabalho e Gamer; larga e estreita 960 px): Cenas, Prévia, Programa, Marcadores, Fontes, Mixer,
   Saúde da saída, faixa do Diretor IA. Ativo com o motor: lista de fontes (`sources.list`), gravar/parar com o
   consentimento, status (tempo, tamanho, quadros perdidos), erro. O que o motor não tem: estado vazio honesto.
3. **Estados** e **Primeiro uso** (perfil, teste da máquina, primeira cena).
4. **Adicionar fonte** (+ aprovação do sistema), **Pós-gravação**, **Recuperação após falha**, **Desempenho**,
   **Gravação ISO**.
5. **Cascas honestas** (estado vazio verdadeiro + o que falta no motor): Áudio (mixer completo), Controle, Editor de
   cena e fonte, Integração com o sistema.
6. **Com o motor**: Transmissão, Legendas ao vivo e Diretor IA (ramo `controle`; veja o README).

## Regras
Identificadores em inglês; textos pt-BR por `tr("English")`; sem sombras; cantos 8/6/4; telas que se ajustam; cores só
dos tokens; Inter; nada de IO no fio do GTK; texto do compositor é dado (escapado); nada de dado inventado na tela.
Fidelidade medida contra o ouro 1:1 (comparação tolerante a 1 px: 1,5 % larga, 3 % estreita).

## Estúdio: de onde vem cada região (decisão de construção)
Geometria exata: `scripts/arvore.py <ds.json> "<quadro>"` (o JSON do desenho fica em `~/.cache/kalango-design/ds.json`,
gerado com `figcraft-cli convert`). Janela 1792 × 962 no quadro de 1920 × 1080 (em 64, 44).
A lógica do app (`app.rs`: `Model`, efeitos, consentimento, status) fica; muda só a montagem dos widgets:
- Trilho (64 px) e barra de ferramentas (48 px): casca igual à do Mind (`ui/`), busca de 300 px.
- Barra da sessão (64 px): título; **Gravação** = `record_btn`, `dot`, `state_label`, `timer_label` (real);
  **Ao vivo** = o selo da Transmissão (real); pausa e marcador = casca; Modo estúdio = casca.
- Cenas (240 px): o motor não tem cenas: estado vazio honesto; Coleção/Transição: casca.
- Prévia e Programa: o motor não manda imagem ao app: `preview_title`/`preview_body` com o estado real.
- Marcadores: casca. Fontes: `sources_list` real (`sources.list`). Mixer: som do sistema e microfone
  = `desktop_switch`/`mic_switch` (reais); níveis: casca. Saúde da saída: `stat_values`, `cpu_bar`, `gpu_bar` (reais).
- Pasta e arquivo (`folder_label`, `folder_btn`, `file_label`): rodapé da Saúde da saída ("Caminho").
- Faixa do Diretor IA (borda direita): recolhida; o Diretor de verdade está na página Diretor, e o que se pede em
  palavras, na busca (Ctrl K: `ask.rs`).

## Andamento
- [x] Casca (trilho, barra, tokens, widgets, ícones do desenho) — `ui/`, `studio.rs`.
- [x] Estúdio largo: geometria a 0–1 px do desenho (`KALANGO_CAST_GEOMETRIA`), Fontes reais com o estilo do desenho.
- [x] Estados: o quadro "Estados" é um catálogo de avisos dentro do Estúdio (sem encoder de hardware → OpenH264,
      captura negada, disco quase cheio, transmissão caiu, ilha da barra). Fazer o `banner` com o cartão de aviso do
      desenho (560 px, borda ouro = atenção, coral = erro) e os textos reais do motor.
- [x] Primeiro uso (3 passos, dados reais: perfis, sonda de encoders, fontes).
- [x] Adicionar fonte (12 tipos; Tela/Janela/Microfone/Som do sistema reais) + aprovação do sistema (texto exato do
      serviço, "Só agora") + escurecer atrás dos diálogos. `fa0ecc8`.
- [x] Pós-gravação: MP4 da pasta de saída (lista, player, Mostrar na pasta, Abrir em FilmCraft/EffectCraft/
      SoundCraft instalados); o resumo, os destaques em 9:16 e os títulos são do Diretor (`after_director.rs`). Captura com arquivos de
      teste: `VIDEOS=~/.cache/cast-teste-videos kalango-cast-ver …`.
- [x] Recuperação após falha (página Gravação): acha as gravações do Cast interrompidas (sem `mfra`, só cabeçalhos),
      termina com `cast_mux::recover` (corta o pedaço rasgado para `.recuperação` por 7 dias, escreve índice e
      durações, nada recodificado) e traz a pessoa para a página. Nunca com o motor gravando/começando/sem responder.
      `inspect_file` agora lê por posição (antes carregava o arquivo inteiro). Captura: `VIDEOS=~/.cache/cast-teste-recuperacao`.
- [x] Desempenho: indicadores e caminho do quadro do `record.status` (gravando), GPU/VRAM pela NVML e CPU por
      /proc/stat a cada 1 s com a página aberta, encoders do probe, teste de capacidade REAL (`cast_encode::capacity`:
      1/3/5 sessões × 720p/1080p/1440p, resultado salvo; nesta RTX 3090: 1080p60 = 189/105/63 fps por sessão), perfil
      de energia do power-profiles-daemon (troca de verdade), animações reduzidas de verdade.
- [x] Gravação ISO (página Gravação durante a gravação; troca sozinha com a de recuperação): faixas que o motor grava
      de verdade (programa + som do computador/microfone, num arquivo só), relógio, tamanho do arquivo, disco livre e
      quanto cabe no ritmo, checklist real, Parar gravação pelo mesmo fluxo do Estúdio; ISO separado, pausa, replay e
      marcadores dizem que não estão no motor. Captura sem niri: `CASTD=~/.cache/cast-motor-falso/kalango-castd`
      (motor de mentira que só responde record.status; nunca usado em teste).
- [x] Áudio: os dois sons que a gravação pega (microfone e som do computador) com nomes do PipeWire (wpctl),
      medidores de pico reais (pw-record 8 kHz, só com a página aberta e o som ligado), M e a rota Gravação ligados aos
      interruptores do Estúdio, Abrir no Kalango Audio; efeitos/fader/outras rotas no lugar, desligados.
- [x] Telas sem motor com a ESTRUTURA do desenho e o estado verdadeiro dentro (planned.rs): Editor de cena (camadas =
      fonte do Estúdio + cursor real); controles que dependem do motor desligados dizendo por quê.
- [x] Com o motor (ramo `controle`): Transmissão (`broadcast.rs` + `live.rs`: RTMP/RTMPS da gravação, até 8 destinos,
      estado de cada um, o motivo quando o serviço encerra), Legendas ao vivo (`captions.rs` + `voice.rs`: microfone em
      pedaços de 4 s, portão de voz, LFM3-Audio, `.vtt` ao lado da gravação) e Diretor IA (`director.rs`: capítulos pelo
      assunto das legendas com `kalango-agente diretor`, autonomia, desfazer na própria gravação).
- [ ] Integração com o sistema (ilha, menu, dock, barra lateral): é tela do SHELL do KalangoOS, não do app Cast
      (não há item no trilho) — fica para a frente do shell.
- [x] Controle: atalhos reais na janela (Ctrl+Shift+R grava/para, Ctrl+Shift+M microfone, Alt+1…3 perfil);
      configuração como código real (.kalcast.toml exporta/importa as escolhas do Estúdio, leitura estrita);
      celular e obs-websocket no lugar, desligados, sem QR/código falsos. A pasta de saída virou um estado só
      (w.out_folder) usado por todas as telas.
- [x] Estreito: pontos de quebra do desenho no Estúdio (≥1600 desenho; <1600 painéis da 2ª linha estreitam; <1280
      faixa de cenas no alto; <1100 programa em cima e prévia embaixo; <1024 Fontes/Mixer/Saúde em abas; "Modo estúdio"
      sai). Todas as páginas seguem a largura da janela (ui::widgets::on_window_width/reflow/subtitle), rolam na
      vertical e nunca de lado; a pilha toma o tamanho da página visível. Medido: janela fica em 944 px em todas.
      O despejo de geometria agora mostra min= (largura mínima) de cada widget.
- [x] Tema claro: o GTK segue o tema escolhido (antes forçava escuro e o texto das cenas/fontes sumia).
- [x] Comparação de pixel (Estúdio escuro × vitrine "perfil Trabalho", 1792×962): trilho 91 %, barra de ferramentas
      94,8 %, barra da sessão 85,4 %, faixa do Diretor 91,5 % de pixels iguais (±8); tela inteira 72,8 % porque o
      desenho mostra conteúdo de exemplo e o app mostra o estado real. Geometria dos painéis a 0–2 px.

## Ferramentas
- `scripts/arvore.py ~/.cache/kalango-design/ds.json "<quadro>" 9`: árvore com posição, tamanho, cor, fonte, raio.
- `~/.local/bin/kalango-cast-ver <display> <saida.png> [LxA] [tema]` (com `GEO=arquivo` grava a geometria real);
  um Xvfb `:95` de 1792×962 serve para capturar sem atrapalhar a tela da pessoa.
