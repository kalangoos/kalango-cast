# Segmentação de pessoa (desfoque de fundo): o modelo, de onde veio e o que foi medido

O crate `crates/cast-segment` diz quais pixels de um quadro da câmera são a pessoa, para o filtro de desfoque de fundo.
O modelo vai **dentro do binário** (`include_bytes!`); nada é baixado em tempo de execução. A inferência é Rust puro, na
CPU, com o [tract](https://github.com/sonos/tract) (`tract-onnx` 0.23.11, MIT OR Apache-2.0).

Tudo aqui foi feito e medido em 2026-12-01/02; os números são medidos, não projetados.

## 1. O modelo escolhido

**MediaPipe Selfie Segmentation, variante paisagem** (`selfie_segmenter_landscape.tflite`), do Google, a do
[Image Segmenter do MediaPipe](https://ai.google.dev/edge/mediapipe/solutions/vision/image_segmenter#selfie-model)
("SelfieSegmenter (landscape)", 144 × 256, float16).

- Autores (cartão do modelo): Tingbo Hou, Siargey Pisarchyk, Karthik Raveendran, Google. Data do cartão: 6 de maio
  de 2021. Nome interno no arquivo: `keras2tflite_meet_1655.tflite.generated`.
- Rede: CNN "MobileNetV3-like with customized decoder blocks"; entrada RGB em [0, 1], 144 × 256; saída 144 × 256 × 1,
  a probabilidade de pessoa em [0, 1].
- Uso previsto (cartão): realidade aumentada e videoconferência — uma pessoa diante da câmera. Fora do escopo:
  várias pessoas de tamanhos diferentes, pessoas a mais de ~4 m, vigilância ou reconhecimento de identidade.

### De onde (só fontes oficiais)

| O quê | URL | SHA-256 |
|---|---|---|
| Modelo (fixado na revisão `f04c07a5598479d0b03c796c0806329e9fab4082` do repositório) | https://huggingface.co/litert-community/MediaPipe-ImageSegmenter-Selfie-Landscape/resolve/f04c07a5598479d0b03c796c0806329e9fab4082/selfie_segmenter_landscape.tflite | `490e9ea734313e0de10fa0cd9e3c6133e36ea4db2b7a49bde9ef019f72796b8e` (250 177 bytes) |
| O mesmo arquivo no armazenamento do MediaPipe (bytes idênticos) | https://storage.googleapis.com/mediapipe-models/image_segmenter/selfie_segmenter_landscape/float16/latest/selfie_segmenter_landscape.tflite | igual |
| Cartão do modelo (PDF do Google) | https://huggingface.co/litert-community/MediaPipe-ImageSegmenter-Selfie-Landscape/resolve/f04c07a5598479d0b03c796c0806329e9fab4082/Model%20Card%20MediaPipe%20Selfie%20Segmentation.pdf | `ef2e8d350891ba71699ac1e079658e697fc8d48c0f9253922990e907ecdade60` |

`litert-community` é a organização do Google no Hugging Face para os modelos LiteRT/MediaPipe; a página oficial do
Image Segmenter (acima) aponta para lá tanto o download quanto o cartão do modelo.

### Licença: Apache-2.0 (na lista de `deny.toml`)

- O **cartão do modelo** (PDF do Google, página 1, campo "LICENSED UNDER"): **"Apache License, Version 2.0"**.
- O **repositório oficial** no Hugging Face declara `license: apache-2.0` nos metadados, e o README diz:
  "License: `apache-2.0` — Stated as Apache License, Version 2.0 in the bundled upstream Google model-card PDF", e
  que o binário é "byte-identical (unmodified FlatBuffer weights and embedded `TFLITE_METADATA` bytes) to the official
  artifact served by Google from `storage.googleapis.com/mediapipe-models`" (conferido: mesmo SHA-256).

Apache-2.0 é compatível com a GPL-3.0-or-later do Kalango Cast. O que a licença pede, e onde está:

- cópia da licença: `crates/cast-segment/model/LICENSE-APACHE-2.0.txt` (o texto de
  https://www.apache.org/licenses/LICENSE-2.0.txt, SHA-256
  `cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30`);
- aviso de modificação: o arquivo convertido diz no próprio `doc_string` de onde veio (com o SHA-256 da origem), e o
  `NOTICE` registra a atribuição e o que mudou. O original não traz arquivo NOTICE.

### Por que este e não outro

| Candidato | Licença dos pesos | Por que não |
|---|---|---|
| Selfie Segmentation **quadrado** (256 × 256, mesmo cartão, Apache-2.0) | Apache-2.0 | Num quadro 16:9 espremido em 256 × 256 errou feio: na foto do Lindgren (abaixo) marcou 0,0 % de pessoa, contra 4,3 % do paisagem com a mesma foto (as duas reduzidas do mesmo jeito, bilinear). E tem 78 % mais pixels. |
| Multiclass selfie (256 × 256) | Apache-2.0 | Transformer, 217 ms num Pixel 6 segundo o Google (o paisagem: 34 ms); classes que o desfoque não usa. |
| PP-HumanSeg (PaddleSeg) | Apache-2.0 | O lançamento oficial é no formato do Paddle (pede `paddlepaddle` + `paddle2onnx`); o ONNX que circula (OpenCV Zoo) é conversão de terceiros, não dos autores. |

A variante paisagem casa com quadros 16:9 de webcam (256 × 144 é 16:9); o nome interno (`meet_1655`) sugere que veio
do Google Meet.

## 2. A conversão para ONNX (feita uma vez, aqui; nada disso vai no pacote)

O `.tflite` termina num operador **próprio do MediaPipe**, `Convolution2DTransposeBias`, que nem o `tf2onnx` nem o
`tflite2onnx` conhecem. O resto é uma CNN pequena e estática (CONV_2D, DEPTHWISE_CONV_2D, HARD_SWISH, RELU, LOGISTIC,
ADD, MUL, MEAN global, RESIZE_BILINEAR e DEQUANTIZE de constantes fp16), então o conversor
`crates/cast-segment/tools/tflite_to_onnx.py` mapeia cada operador explicitamente e para em qualquer outro:

| TFLite | ONNX |
|---|---|
| tensores NHWC | NCHW; entrada `input` [1, 3, 144, 256] (RGB planar em [0, 1]), saída `mask` [1, 1, 144, 256] |
| DEQUANTIZE (pesos fp16) | constantes fp32 (o que o TFLite faz ao carregar) |
| CONV_2D / DEPTHWISE_CONV_2D, padding SAME/VALID | `Conv` (depthwise com `group`), pads explícitos do SAME do TensorFlow |
| HARD_SWISH, RELU, LOGISTIC, ADD, MUL | `HardSwish`, `Relu`, `Sigmoid`, `Add`, `Mul` |
| MEAN (eixos 1, 2) | `GlobalAveragePool` |
| RESIZE_BILINEAR (half-pixel centres) | duas `MatMul` com as matrizes de interpolação do TFLite (veja §5: o `Resize` do tract custava 1,8 ms) |
| `Convolution2DTransposeBias` (MediaPipe; opções = struct C `{padding, stride_w, stride_h}` = SAME, 2, 2; kernel 2 × 2) | `ConvTranspose` com bias, stride 2, sem recorte |

Os pesos não são treinados de novo nem quantizados: o modelo é o mesmo, em outro formato.

### Passos exatos

```sh
# ambiente só para converter, fora do repositório
uv venv --python 3.12 ~/.cache/kalango-segment-venv
uv pip install --python ~/.cache/kalango-segment-venv/bin/python tflite numpy onnx onnxruntime mediapipe pillow
#   versões usadas: Python 3.12.3, tflite 2.18.0, numpy 2.5.5, onnx 1.23.2, onnxruntime 1.32.0,
#   mediapipe 1.2.3, pillow 13.0.0
~/.cache/kalango-segment-venv/bin/python -I crates/cast-segment/tools/tflite_to_onnx.py \
    selfie_segmenter_landscape.tflite crates/cast-segment/model/selfie_segmenter_landscape.onnx
```

Resultado: `selfie_segmenter_landscape.onnx`, 494 853 bytes, 139 nós, opset 17, SHA-256
**`eb073f9247eb40f278f9badeefee7bc5da05a925fdd48366caa2fefb6daf8354`**. A conversão é reprodutível: rodar de novo dá
os mesmos bytes.

### Conferido contra o runtime do próprio Google

`crates/cast-segment/tools/check_against_mediapipe.py` roda o `.tflite` original no **MediaPipe** (Tasks
`ImageSegmenter`, que registra o operador próprio) e o ONNX convertido no `onnxruntime`, com a mesma entrada (cada
foto reduzida a 256 × 144 antes, para que o pré e o pós-processamento do MediaPipe sejam a identidade):

| Foto (§4) | Maior diferença | Pixels que mudam de lado em 0,5 |
|---|---|---|
| Lindgren | 5,6 × 10⁻⁵ | 1 de 36 864 |
| Acaba | 1,6 × 10⁻⁵ | 0 |
| Escritório escuro | 1,3 × 10⁻⁴ | 0 |
| Mesa com computador | 2,9 × 10⁻⁷ | 0 |

Ou seja: a conversão é exata até o arredondamento de float32. O MediaPipe também confirma a normalização da entrada
([0, 1]): com outra, a diferença seria grande.

## 3. A API (`cast_segment::Segmenter`)

```rust
let mut segmenter = Segmenter::new()?;                  // carrega o modelo embutido, plano otimizado, 1 execução de aquecimento
let (w, h) = segmenter.mask_size();                     // (256, 144)
let mask: &[u8] = segmenter.segment(rgba, width, height, stride);      // ou segment_bgra(...) para o BGRx da captura
```

- **O quadro pode ter qualquer tamanho**: `segment` mesmo o reduz para a entrada do modelo (filtro caixa: média exata
  até 4:1; acima disso, 4 × 4 amostras espalhadas pela área de cada pixel do modelo, para o custo não crescer com o
  quadro), direto no tensor de entrada. Um quadro já em 256 × 144 é usado como está. O quadro inteiro vai para o
  modelo (sem tarja): um 4:3 fica levemente espremido; a máscara cobre o quadro inteiro do mesmo jeito.
- **A máscara**: 256 × 144, linha a linha sem preenchimento; 0 = fundo, 255 = pessoa, valores no meio onde o modelo
  hesita (borda suave para misturar; 128 é a linha dos 50 %). Quem desfoca a amplia para o quadro.
- **Buffers**: o tensor de entrada, as tabelas da redução e a máscara são alocados uma vez e reaproveitados (o teste
  `our_part_of_a_frame_does_not_allocate` mede **0 alocações** da nossa parte por quadro; `buffers_are_reused_between_frames`
  confere os ponteiros). **O tract ainda aloca os tensores intermediários da rede a cada execução**: 532 alocações,
  10,9 MiB no total, pico de 1,7 MiB, tudo devolvido no fim (medido). Isso só some trocando o tract.
- **Erros**: `new()` devolve `Err(String)` (texto para registro, em inglês, não para a pessoa: quem usa mostra o seu
  `tr(...)`). Uma falha de inferência depois de `new()` (não deve acontecer: o plano é fixo e já rodou) mantém a
  máscara anterior e fica em `last_error()`.
- `Segmenter` é `Send` (pode ser criado numa thread e usado em outra).
- **Threads**: `new()` roda na thread de quem chama. `with_threads(n)` existe só com a feature `threads`, desligada por
  padrão: para esta rede dois threads foram **mais lentos** que um (§5), e o pool acrescenta 8,6 MB ao binário.

## 4. Provas

### Testes que rodam sempre (`cargo test -p cast-segment`: 12 testes, 13 com `--features threads`; sem foto)

- o modelo embutido carrega, máscara 256 × 144;
- quadros uniformes (preto, cinzas, branco; 256 × 144, 1280 × 720, 640 × 480) não têm pessoa (máximo < 32 de 255);
- **figura desenhada** (cabelo, rosto, pescoço e camisa sobre uma parede lisa, num quadro 1280 × 720 com linhas
  preenchidas — o caminho inteiro: redução, ordem dos canais, stride): **99,9 % da figura é pessoa, 0,3 % da parede**
  (os limites do teste: > 95 % e < 2 %);
- as **mesmas cores em outras formas** (um bloco cor de camisa e um cor de pele) não são pessoa (< 0,5 %): o modelo
  responde à forma, não à cor;
- BGRA e linhas preenchidas dão a mesma máscara que RGBA; um quadro com cada pixel dobrado (512 × 288) dá a mesma
  máscara (±1) que o original;
- buffers reaproveitados (mesmos ponteiros), 0 alocações da nossa parte, quadro curto ou stride curto recusados.

### Fotos reais (opt-in: `KALANGO_SEGMENT_PHOTOS=<pasta> cargo test -p cast-segment --test photos -- --ignored --nocapture`)

As fotos **não estão no repositório** (são de pessoas reais; ficam em `~/.cache/kalango-segment-test/`). Todas do
Wikimedia Commons:

| Foto | Licença | Página | SHA-256 do original |
|---|---|---|---|
| Kjell Lindgren no Kibo (NASA/Bob Hines), 3840 × 2160 | Domínio público (obra da NASA) | https://commons.wikimedia.org/wiki/File:ISS-67_NASA_astronaut_Kjell_Lindgren_poses_for_a_portrait.jpg | `ba5937210989fc235d36265415cd5c8049d1e43cd94610acafe7775a62df95f7` |
| Joe Acaba no Columbus (NASA), 4928 × 3280 | Domínio público (obra da NASA) | https://commons.wikimedia.org/wiki/File:ISS-53_Joseph_Acaba_works_inside_the_Columbus_lab.jpg | `f3e500b144978d9bbf1062f422b9e7f4597fed94a4749b3c9f9ac4c4cd5e1274` |
| Escritório escuro, sem ninguém (Mustysummy) | CC0 | https://commons.wikimedia.org/wiki/File:Computer_office.jpg | `460680e38c56ae8e3f4888dc8ade6afa57177b2971208da216ca83b93d087bf8` |
| Mesa com computador e livros, sem ninguém (jons2) | CC0 | https://commons.wikimedia.org/wiki/File:Office_with_computer.jpg | `e9d63ecd97fea08b8f2437e8bbb4cfb54981f4838b71015494a14f9d3b0f4427` |

Os quadros PPM que o teste lê, feitos com Pillow (no mesmo ambiente da conversão):

```python
from PIL import Image, ImageOps
load = lambda name: ImageOps.exif_transpose(Image.open(name)).convert("RGB")
lind = load("ISS-67_NASA_astronaut_Kjell_Lindgren_poses_for_a_portrait.jpg"); w, h = lind.size
lind.resize((1280, 720), Image.LANCZOS).save("lindgren-full.ppm")
# a mesma foto recortada à distância de webcam (x 0,16–0,86, y 0,30–1,0), ainda 16:9
lind.crop((int(0.16 * w), int(0.30 * h), int(0.86 * w), h)).resize((1280, 720), Image.LANCZOS).save("lindgren-close.ppm")
load("ISS-53_Joseph_Acaba_works_inside_the_Columbus_lab.jpg").resize((1280, 852), Image.LANCZOS).save("acaba.ppm")
load("Computer_office.jpg").resize((960, 1280), Image.LANCZOS).save("office-dark.ppm")
load("Office_with_computer.jpg").save("office-desk.ppm")
```

As caixas foram marcadas à mão (coordenadas relativas ao quadro, em `tests/photos.rs`) e conferidas desenhadas sobre
cada foto e sua máscara: uma caixa larga em volta da pessoa inteira (pixel de pessoa fora dela é falso positivo) e
caixas "núcleo" que são certamente a pessoa (rosto, peito). Resultado da `Segmenter` (máscara ≥ 128):

| Quadro | Pessoa no quadro | Núcleos cobertos | Pixels de pessoa dentro da caixa | Fora da caixa que é pessoa |
|---|---|---|---|---|
| Lindgren, quadro inteiro (pessoa pequena no quadro, módulo cheio de coisas) | 7,1 % | 98,7 % | 100,0 % | 0,00 % |
| Lindgren, distância de webcam | 17,2 % | 98,9 % | 91,8 % | 2,01 % |
| Acaba (3:2, braço esticado, segurando um aparelho) | 10,9 % | 88,4 % | 96,5 % | 0,64 % |
| Escritório escuro (retrato 3:4, ninguém) | 0,0 % | — | — | 0,04 % |
| Mesa com computador (ninguém) | 0,0 % | — | — | 0,00 % |

O que se vê nas máscaras (e é limite do modelo, não da integração — o MediaPipe dá o mesmo):

- no recorte de webcam do Lindgren, parte do **anel branco da escotilha** atrás da cabeça vira pessoa (os 2,01 %
  fora da caixa): uma auréola clara em volta da cabeça confunde o modelo;
- no Acaba, o **aparelho que ele segura** entra na máscara, e as **pernas** (sentado, calça cáqui) ficam incertas:
  média 0,42 na caixa 0,46–0,60 × 0,57–0,72, logo abaixo da linha dos 50 %. O modelo é feito para cabeça e ombros
  diante da câmera; por isso os núcleos do Acaba são rosto e peito;
- o quadro inteiro do Lindgren dá máscara mais macia que o recorte (a pessoa é pequena no quadro): o filtro de caixa
  ajuda aqui (com a redução bilinear simples a fração de pessoa caía de 6,9 % para 4,3 %).

## 5. Desempenho

Máquina: AMD Ryzen 7 5700G (8 núcleos/16 threads, AVX2 + FMA), Linux 6.17, rustc 1.98.0, perfil `release` do
workspace (`lto = "thin"`) sem informação de depuração; **máquina ocupada** por outros builds (carga média ~8–10 em 16
CPUs durante as medidas), então conte com ±0,2 ms de ruído. Comando:
`cargo test --release -p cast-segment --features threads --test benchmark -- --ignored --nocapture`
(mediana de 100 quadros depois de 10 de aquecimento).

| Quadro de entrada | 1 thread (`new`) | 2 threads (`with_threads(2)`) |
|---|---|---|
| 256 × 144 (já no tamanho do modelo) | **3,32 ms** (mín 3,10, p90 4,66) | 3,99 ms |
| 1280 × 720 (redução incluída) | **3,67 ms** (mín 3,48, p90 4,33) | 4,25 ms |
| 1920 × 1080 (redução incluída) | **3,79 ms** (mín 3,56, p90 5,15) | 4,49 ms |

- Meta "bem abaixo de 10 ms": cumprida. A 30 quadros/s são ~11 % de um núcleo.
- Dois threads não ajudam: as multiplicações de matriz desta rede são pequenas demais para dividir (o tract nem
  paraleliza abaixo de um limiar, e o resto é custo de despacho). Por isso a feature `threads` fica desligada.
- A redução do quadro custa ~0,35 ms (720p) a ~0,47 ms (1080p); o resto é a rede.
- Carregar e planejar o modelo (`new`): ~75 ms, uma vez.
- Referência: o `onnxruntime` (C++, 1 thread) roda o mesmo ONNX em 1,34 ms; o tract é ~2,5× mais lento, mas é Rust
  puro e não traz uma biblioteca C++ para o pacote.

### Onde o tempo vai, e a otimização feita

`cargo test --release -p cast-segment --test benchmark milliseconds_per_operator -- --ignored --nocapture` mede o
tempo por operador do tract. Com o `Resize` do ONNX, a rede levava 4,5–4,7 ms e **o `Resize` sozinho, 1,8 ms** (3 nós).
Testadas quatro formas exatas de escrever o mesmo ×2 bilinear (todas conferidas contra o MediaPipe, diferença máxima
≤ 1,3 × 10⁻⁴): duas `MatMul` com as matrizes de interpolação **3,37–3,40 ms**; `ConvTranspose` depthwise com bordas
repetidas 3,40–3,52 ms; a mesma separada por eixo 3,53 ms; vizinho mais próximo + conv [¼ ½ ¼] 4,65 ms. Ficou a
`MatMul`. Depois dela: `OptMatMul` 1,42 ms (49 nós), `DepthWiseConv` 0,91 ms (11), empacotamento 0,25 ms, a primeira
conv 0,23 ms, `MoveAxis` 0,21 ms; o resto < 0,1 ms cada.

### Tamanho no binário

O exemplo `mask` (`cargo build --release -p cast-segment --example mask`, sem depuração e com `strip`) comparado com um
"olá mundo" de Rust no mesmo nível de otimização:

| Build | Binário | Acrescentado |
|---|---|---|
| padrão (sem `threads`) | 23,07 MB | **≈ 22,7 MB** |
| com `--features threads` | 31,70 MB | ≈ 31,3 MB |

O modelo embutido é só 0,49 MB disso; o resto é o código do tract (tract-core, ndarray, tract-linalg com os kernels de
cada CPU, rustfft que o tract-core puxa, os operadores ONNX). Se o tamanho pesar, o passo seguinte seria embutir o
modelo no formato NNEF do próprio tract e carregar só com `tract-nnef` (sem `tract-onnx`/`tract-hir`); não foi medido.

## 6. O que não foi feito (e por quê)

- **Suavização no tempo** (máscara média entre quadros) e o desfoque em si: ficam no motor (`cast-engine/src/blur.rs`:
  uma thread por fonte desfocada, média móvel exponencial de 60 ms; o desfoque é da GPU, em `cast-encode/src/gl.rs`).
- **Zero alocação dentro do tract**: não há como com o tract; a nossa parte não aloca (medido).
- **Fotos no repositório**: não; são de pessoas reais. O teste com fotos é opt-in e esta página diz como refazê-lo.
- **`cargo deny`**: rodado aqui (0.22.2): `licenses ok`, `bans ok`, `sources ok`, `advisories ok`.
