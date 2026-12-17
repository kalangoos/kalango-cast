# Desempenho do Kalango Cast: método e resultados medidos

Este documento tem duas partes: **como medir** (o método, que vale mesmo para o que ainda não foi medido) e
**o que foi medido de verdade** (só isso; o resto está marcado como não medido). Nenhum número aqui é projeção.

## 1. O que foi medido

Só o **caminho de codificação do NVENC**, num teste de máquina sem tela, em 2026-11-25:

- GPU: NVIDIA GeForce RTX 3090, driver 580.178.04; contexto OpenGL sem janela (plataforma de dispositivo do EGL).
- Perfil `dev` do workspace (`opt-level = 2`), não `--release`.
- 1920×1080, 300 quadros, 60 quadros/s nominais, bitrate padrão (~12 Mbit/s a 1080p60), IDR forçado no quadro 120.
- Os quadros são **sintéticos e vêm da memória compartilhada** (uma textura enviada da CPU a cada quadro), não DMA-BUF.

| Codec | Quadros/s no total | `encode()` p50 / p99 / máx | CPU do processo | Taxa de bits |
|---|---|---|---|---|
| H.264 | 149,4 | 4,90 / 7,28 / 27,66 ms | 60 % de um núcleo | 14,0 Mbit/s |
| HEVC | 132,3 | 6,00 / 7,47 / 11,32 ms | 49 % de um núcleo | 14,2 Mbit/s |

Como ler estes números (leia antes de citá-los):

- **"Quadros/s no total" não é a velocidade do codificador.** O total divide 300 quadros pelo tempo de parede do laço,
  que inclui o tempo de CPU que o próprio teste gasta preenchendo cada quadro sintético (cerca de 0,45 s dos ~2 s) e o
  envio do quadro da CPU para a GPU. Numa gravação real, os quadros chegam por DMA-BUF e não passam pela CPU.
- **A latência que vale é a de `encode()`** (importar/enviar a textura, desenhar o recorte na GPU, codificar e ler o
  fluxo de bits), medida por chamada, em ms. O máximo (27,66 ms no H.264) é o primeiro quadro e a abertura do contexto
  entrando em regime; com 300 quadros, p99 e máximo são ruído de poucos quadros.
- **A CPU (49–60 %) está inflada**: inclui preencher os quadros sintéticos e enviá-los pelo barramento. Não é o custo
  de CPU de uma gravação; esse número **não foi medido**.
- A saída foi conferida **só por estrutura** (quadros não vazios, o primeiro é IDR, o IDR forçado aparece). Os arquivos
  **não foram decodificados** nem comparados com a origem: qualidade de imagem não foi avaliada.

### Buffer de replay (memória)

Medido com `cargo test -p cast-engine replay_memory -- --ignored --nocapture` (o anel cheio de 2 min, de verdade):

| Ritmo | Reservado | Residente | Guardado |
|---|---|---|---|
| 3 Mbit/s (Podcast) | 68 MB | +54 MB | 120 s |
| 6 Mbit/s (Trabalho) | 135 MB | +107 MB | 120 s |
| 15 Mbit/s (Gamer) | 338 MB | +268 MB | 120 s |

Por isso o buffer vem ligado só no perfil Gamer (o de clipes); nos outros a pessoa liga em Desempenho › Energia e
leveza. O anel é alocado uma vez no começo da gravação; não há alocação por quadro (cada amostra é copiada para ele).

### Desfoque do fundo (cenas)

Medido em 2026-12-02 (RTX 3090, Ryzen 7 5700G, `--release`, máquina ocupada por outros builds), cena 1920×1080:

- **GPU** (`cargo test --release -p cast-encode layer_cost -- --ignored --nocapture`, máscara de pessoa 256×144):
  1 camada 1080p desfocada 0,062 ms por quadro; 8 camadas 1080p 0,146–0,164 ms sem efeito → 0,427–0,433 ms com o
  desfoque (força 0,6) e 0,464–0,467 ms com a força máxima. O desfoque roda na parte mostrada reduzida a ≤ 300
  linhas (1080p → 480×270): o custo não cresce com o tamanho da fonte.
- **CPU da thread do compositor** (`cargo test --release -p cast-engine --test scene_frame blur_frame_cost -- --ignored
  --nocapture`: uma câmera de teste 1080p a 30 qps, gst `videotestsrc` como nó do PipeWire, compositor a 120 qps, 1200
  quadros, duas rodadas): 1 camada 85 → 123–133 µs por quadro (p50); 8 camadas da mesma câmera 161–162 → 378–394 µs
  (p50). **0 alocações por quadro** com o desfoque ligado (teste `a_blurred_cameras_steady_frame_allocates_nothing`).
- **Segmentação** (thread própria por fonte desfocada): 4,1–4,4 ms por máscara, 29,3–29,6 máscaras/s com uma fonte de
  30 qps (o teto é 30/s; com várias fontes desfocadas elas dividem 60/s, nunca menos de 15/s cada). A thread não aloca
  nada seu por máscara; o tract aloca os tensores intermediários da rede a cada execução (MODELO-SEGMENTACAO.md).
- **Gravação de verdade** (`kalango-castd` de release, câmera de teste com uma foto de pessoa, 1280×720 a 30 qps): CPU do
  processo 6,9 % sem desfoque → 21,6 % com ele (a segmentação a ~24 máscaras/s, 4,3–5,4 ms cada), 30 qps, 0 perdidos.

### Formatos simultâneos (16:9, 9:16, 1:1)

Medido em 2026-12-02 (RTX 3090, driver 580, `--release`, máquina dividida com outros builds; a GPU fica em P8/P5 a 60 qps,
então os tempos de GPU são os do relógio baixo). Cada fonte é capturada **uma vez**; o compositor desenha cada formato
das mesmas texturas no mesmo tique e cada formato tem o seu codificador.

- **Compositor** (`cargo test --release -p cast-engine --test scene_frame frame_cost -- --ignored --nocapture`: 8
  camadas de imagem 1080p, cada formato com o seu layout, 60 qps, 1200 quadros; tempo de GPU por carimbos
  `GL_TIMESTAMP` no começo e no fim do tique), p50 por quadro: 1 formato CPU 185 µs, GPU 0,21 ms; 2 formatos (16:9 +
  9:16) CPU 278 µs, GPU 1,09 ms; 3 formatos CPU 392 µs, GPU 1,55 ms. **0 alocações por quadro** nos três casos, firme
  e durante uma transição (testes `a_steady_frame_and_a_transitions_frame_allocate_nothing` e
  `three_formats_a_frame_allocate_nothing`).
- **Codificadores** (`cargo test --release -p cast-engine --test formats encoder_cost -- --ignored --nocapture`: a
  mesma cena gravada 8 s a 60 qps, sem som): um NVENC por formato no contexto GL do principal (um alias: nada é
  copiado), 3 sessões abertas sem problema. Codificação síncrona por quadro: 16:9 2,8 ms, 9:16 2,7–2,9 ms, 1:1 1,7 ms;
  uso do NVENC 14 % → 28 % → 37 %; CPU do processo 3,5 % → 5,8 % → 8,1 % de um núcleo; 0 quadros perdidos.
  Um formato que não consegue sessão tenta o OpenH264 e, sem ele, não é gravado (o status diz por quê); o principal
  nunca é afetado.
- **Prévia**: os formatos vão lado a lado num só quadro da região (1280 × 432: 768 × 432 + 244 × 432 + 268 × 268),
  uma leitura de volta por quadro, do tamanho da de antes (960 × 540).

### Memória do `kalango-castd` parado

Medido em 2026-12-02 (RTX 3090, driver 580.178, `--release`, laboratório privado: 2 telas de teste numa cena, 3
gravações de 10 s seguidas; `VmRSS`/`RssAnon`/`RssFile` de `/proc/<pid>/status`, que é o que o processo deixa ler —
ele se marca não despejável, então `smaps` fica fechado).

| Momento | Residente | Anônima | De arquivo | Threads |
| --- | --- | --- | --- | --- |
| Recém-aberto, sem gravar | 15 MiB | 2 MiB | 12 MiB | 5 |
| Gravando (10 s) | 295–309 MiB | 74–85 MiB | 196–199 MiB | 21 |
| Depois de parar, antes (sem devolver) | 178–237 MiB | 55–111 MiB | 117–124 MiB | 6 |
| Depois de parar, agora | 142–149 MiB | 25–30 MiB | 112–116 MiB | 6 |

- O que a gravação soltou (filas de quadros, buffers do codificador e do mux, modelo do desfoque) ficava nas arenas
  do glibc; ao fim de cada gravação e de cada prévia o daemon chama `malloc_trim(0)` (`give_back_memory`): a parte
  anônima cai de 55–60 MiB para 26–31 MiB na hora (log com `KALANGO_CASTD_TIMING=1`). Não cresce entre gravações.
- O que fica é do driver da GPU, que o processo não consegue descarregar: ~100 MiB são páginas das bibliotecas da
  NVIDIA mapeadas de arquivo (`libcuda` 92 MiB, `libnvidia-gpucomp` 69, `libnvidia-glcore` 35, `libnvidia-eglcore`
  33 no disco; o glvnd nunca descarrega o fornecedor de EGL e o NVENC abre um contexto CUDA cuja thread
  `cuda0000…` segue viva), compartilhadas com outros processos e devolvíveis pelo kernel sob pressão; ~25 MiB anônimos
  são o estado do driver (CUDA). Os contextos GL, as texturas, os codificadores e o display EGL são todos fechados
  (`eglTerminate` pelo último usuário).

### Atraso das legendas queimadas (modelo real)

Medido em 2026-12-02 com o LFM3-Audio-2B (Q4_K_M, llama-server iniciado pelo app) num PipeWire privado do app (a única
fonte é uma virtual alimentada por um trecho do LibriSpeech, CC BY 4.0), RTX 3090, `--release`, duas rodadas do e2e das
legendas (16:9 + 9:16 + 1:1, 33,5–33,9 s, 981–985 quadros por formato, sem buracos). O atraso é o do primeiro texto novo na
faixa do vídeo depois do começo de cada fala:

- falas 2 a 4 de cada rodada: **1,13–1,24 s** (rodada 1: 1,18 / 1,24 / 1,14 s; rodada 2: 1,16 / 1,19 / 1,13 s);
- a primeira fala da gravação: 4,1–4,2 s (o primeiro pedaço inteiro de 4 s);
- a frase inteira de cada pedaço chega 0,11–0,24 s depois do fim do pedaço;
- modelo frio (o primeiro texto no editor depois de ligar as legendas): 6,6–6,8 s.
### Tradução das legendas e vozes (modelo real)

Na RTX 3090, sem outra carga: a tradução de uma legenda (LFM3 1.7B, pelo `kalango-agente`) leva 302 ms para 3 idiomas e
381 ms para 5 (medianas), numa linha própria; separar as vozes custa 6 ms por pedaço de 4 s (perfil `dev`, máquina
ocupada). Os números e o método estão em `docs/MODELO-VAD.md`, seções 5 e 8.

### Alocações por quadro: o que é zero e o que não é

Contado por um alocador de teste (`counting`, só nos testes), não estimado:

- **Transmissão**: o caminho de cada quadro (hub, AAC, FLV, pedaços RTMP) não aloca em regime: os corpos vêm de um
  pool e voltam a ele (`the_hub_allocates_nothing_per_frame` e `a_message_is_chunked_into_a_reused_buffer` em `cast-engine`).
- **Faixa de legendas da transmissão**: um quadro que leva um par do CEA-608 também não aloca (a SEI e o corpo são
  reusados; `a_caption_goes_in_the_frames_that_follow_without_allocating`). Uma legenda aloca os seus pares uma vez.
- **Legendas, na captura**: a linha da captura do microfone não aloca por pedaço de 4 s; cada pedaço (1,5 MB) volta
  do trabalhador e é enchido de novo (`a_piece_is_filled_again_never_allocated`).
- **Legendas, no trabalhador: aloca, sim.** A frase do commit f771d72 ("as legendas não alocam … nem por pedaço") foi
  além do que o teste mostra: ele cobre só a captura. Por pedaço, o trabalhador ainda aloca: o detector de fala (o
  tract cria os tensores de saída de cada passo de 32 ms, 125 por pedaço; os buffers do próprio portão são reusados),
  o WAV do pedaço e o processo do modelo de voz (`kalango-agente`). É uma vez a cada 4 s, fora da captura e fora da
  transmissão; o custo medido do detector está em `docs/MODELO-VAD.md`.

## 2. Como medir

Faça os testes pelo diretório de alvo persistente (`CARGO_TARGET_DIR`) e em `debug`; use `--release` só para
comparar números. Nada disso roda no CI.

### 2.1 NVENC sem tela (o que foi feito acima)

```sh
KALANGO_CAST_GPU=1 cargo test -p cast-encode --test nvenc -- --ignored --nocapture --test-threads=1
```

Imprime uma linha por codec com quadros/s no total, p50/p99/máximo de `encode()`, CPU do processo (leitura de
`/proc/self/stat`, em % de um núcleo) e taxa de bits. Cuidado ao comparar:

- **quadros/s** mistura o preenchimento dos quadros; use a **latência de `encode()`** para falar do codificador;
- a CPU inclui o teste; para a CPU **do codificador**, meça uma gravação real (2.3);
- rode mais de uma vez e com a GPU parada (`nvidia-smi` sem outro trabalho), ou os números dizem sobre a vizinhança.

### 2.2 Sincronia de áudio e vídeo (claquete)

`crates/cast-testkit` tem a claquete (`kalango-cast-clap`: um clarão e um bipe no mesmo instante) e a análise
(`cast_testkit::analysis`) que mede a diferença entre o quadro do clarão e o bipe no MP4 gravado. Precisa de um niri
aninhado com o patch de `tests/niri/` (`KALANGO_CAST_NIRI`) e de uma tela; faz parte do teste de sessão:

```sh
KALANGO_CAST_NIRI=/caminho/do/niri cargo test -p cast-testkit --test niri_session -- --ignored --nocapture
```

**Não foi executado**: não há resultado de sincronia neste repositório.

### 2.3 Gravação real contra o gravador atual do KalangoOS

`kalango-cast-bench` grava a mesma cena (uma animação em tela cheia, num niri aninhado) com o Kalango Cast e com o
gravador atual do shell (`gst-launch`: pipewiresrc → videoconvert → vp8enc → webmmux) e mede, por gravador: CPU (% de um
núcleo, só do processo gravador), pico de RSS, uso da GPU e do NVENC (`nvidia-smi`, menos a mesma cena sem gravar),
quadros no arquivo contra quadros mostrados, tamanho do arquivo e, no Kalango Cast, a latência da chegada do quadro até
o disco.

```sh
KALANGO_CAST_NIRI=/caminho/do/niri target/release/kalango-cast-bench --cast target/release/kalango-cast \
  --clap target/release/kalango-cast-clap --size 1920x1080 --seconds 20
```

**Não foi executado.** Enquanto não for, não há número de CPU, de latência até o disco, nem de perda de quadros de uma
gravação real, e nenhuma comparação com o gravador atual.

### 2.4 Memória e vazamentos

Meça o RSS ao longo de gravações longas (o `status` do serviço traz `rss_mb`, `dropped`, `audio_dropped`,
`latency_ms_*`). **Não medido.**

## 3. O que NÃO foi medido

- CPU, GPU e latência de uma gravação real (monitor, janela, área), com DMA-BUF.
- Sincronia de áudio e vídeo, correções de deriva, comportamento sob xrun.
- Qualidade do vídeo (nenhuma saída foi decodificada), VA-API e OpenH264 (não rodam).
- Disco lento ou cheio em gravação real (o tratamento do erro tem teste de unidade com um disco que recusa escrita, não
  uma medição).
- Qualquer comparação com o gravador atual do KalangoOS.
