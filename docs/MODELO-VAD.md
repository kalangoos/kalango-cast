# Detecção de fala das legendas: o modelo, de onde veio e o que foi medido

As legendas ao vivo mandam ao modelo de voz (LFM3-Audio, pelo `kalango-agente transcrever`) só os pedaços de 4 s em
que alguém fala. Quem decide é o crate `crates/cast-vad`: o **Silero VAD**, um detector de atividade de voz treinado,
dentro do binário (`include_bytes!`, nada é baixado) e rodado na CPU com o [tract](https://github.com/sonos/tract)
(`tract-onnx` 0.23.11, MIT OR Apache-2.0, a mesma versão e os mesmos recursos do desfoque de fundo, `cast-segment`).
Não é um modelo de linguagem: só diz, a cada 32 ms de som a 16 kHz, a probabilidade de haver fala.

Ele substitui o portão feito à mão (`voice.rs`: altura, harmônicos, regras por família de som), que passava nos
conjuntos em que foi ajustado e falhava nos outros (o 8º crítico: 52 de 385 sons que não eram fala passaram, 14 legendas
falsas em português e 19 em inglês, os sons de carregador do KalangoOS passaram 58 de 58).

Tudo aqui foi feito e medido em 2026-12-02; os números são medidos, não projetados.

## 1. O modelo

**Silero VAD 6.2.1** (https://github.com/snakers4/silero-vad), do Silero Team, a versão do pacote `silero-vad` 6.2.1
(PyPI). Entrada: 512 amostras de 16 kHz (mais as 64 anteriores, como o pacote faz) e o estado recorrente (2 × 1 × 128);
saída: a probabilidade de fala e o estado seguinte.

| Arquivo | De onde | SHA-256 | Bytes |
|---|---|---|---|
| `crates/cast-vad/model/silero_vad_op18_ifless.onnx` (embutido, sem mudança) | `silero_vad/data/silero_vad_op18_ifless.onnx` do pacote `silero-vad` 6.2.1 (o mesmo hash do `RECORD` do pacote) | `7671cd04b004e9076da0d4a7b1a5aec36adf161c39230c1cb94a4fd5db6bbd28` | 2 845 718 |

### Licença: MIT

`Copyright (c) 2020-present Silero Team`, licença MIT (o `LICENSE` do pacote, copiado em
`crates/cast-vad/model/LICENSE-MIT.txt`). MIT é compatível com a GPL-3.0-or-later do Kalango Cast; o aviso está no
`NOTICE`.

### Por que esta exportação (o tract e o `If`)

O pacote traz três exportações ONNX do mesmo modelo. Testadas no tract 0.23.11:

| Exportação | No tract |
|---|---|
| `silero_vad.onnx` (opset 16, 8 e 16 kHz) | não tipa: entradas sem forma fixa e um `If` (8 ou 16 kHz) que o tract não resolve ("Source node without a determined fact") |
| `silero_vad_16k_op15.onnx` | não tipa: o `If` do decodificador falha ("Attempt to squeeze an axis which dimension is not one") |
| `silero_vad_op18_ifless.onnx` | **roda**: a exportação dos próprios autores sem o `If`; é a embutida |

O tract roda a exportação sem `If` exatamente como o pacote: num trecho de fala real (LibriSpeech), a diferença máxima
entre as probabilidades do tract e as do modelo do próprio pacote (`load_silero_vad()`, PyTorch) foi 9 × 10⁻⁷; o teste
`tract_runs_the_model_as_the_package_does` confere 62 passos de um som de vogais contra os números do pacote (até
10⁻³), e `the_model_is_the_published_one` confere o SHA-256. O script que fez os números de referência:

```python
# silero-vad 6.2.1 + torch; o mesmo som de vowels() em crates/cast-vad/src/lib.rs
import math, numpy as np, torch
from silero_vad import load_silero_vad
RATE, TAU = 16000, 2 * math.pi
phase, xs = 0.0, []
for i in range(RATE * 2):
    t = i / RATE
    f0 = 120.0 + 15.0 * math.sin(TAU * 1.5 * t)
    phase += TAU * f0 / RATE
    x = sum(sum(1 / (1 + ((h * f0 - c) / bw) ** 2) for c, bw in [(700, 90), (1200, 110), (2600, 160)]) * math.sin(h * phase)
            for h in range(1, 31))
    xs.append(0.08 * x * (0.5 - 0.5 * math.cos(TAU * 4.0 * t)) ** 2)
pcm = torch.tensor(np.array(xs, dtype=np.float32))
m = load_silero_vad(); m.reset_states()
print([float(m(pcm[i:i + 512], RATE)) for i in range(0, len(pcm) - 511, 512)])
```

## 2. Como as legendas usam o detector

Cada pedaço (48 kHz estéreo, como a captura entrega) vira 16 kHz mono do mesmo jeito que o WAV do modelo de voz, e o
detector dá 125 probabilidades (`captions::Gate::hear`). O limiar de fala é o padrão do próprio Silero; os de certeza e
de voz e o limite de palavras foram escolhidos nos conjuntos de ajuste (seção 3) e conferidos depois em conjuntos que
não foram olhados durante o ajuste:

- **Fala** (o pedaço vai ao modelo de voz): um trecho de pelo menos 250 ms que começa em probabilidade 0,5 e acaba
  abaixo de 0,35 — o `get_speech_timestamps` do pacote com `threshold = 0.5` e `min_speech_duration_ms = 250`.
- **Certeza**: um trecho de 250 ms em 0,95 ou mais.
- **Voz**: do primeiro passo de 32 ms em 0,3 ou mais ao último (fala num salão, ou longe, fica entre 0,3 e 0,5 e
  mergulha abaixo entre as palavras; um bipe quase nunca chega lá).
- **Ganho antes do detector**: o Silero ouve níveis; um pedaço baixo (longe do microfone, ganho baixo) é levado com
  seus 32 ms mais altos a −20 dBFS, no máximo +30 dB, e nunca tanto que o décimo mais baixo (o ruído da sala) passe de
  −50 dBFS. O modelo de voz recebe o pedaço como veio.
- **Silêncio** (pré-filtro barato): se os 32 ms mais altos do pedaço ficam abaixo de −70 dBFS (microfone mudo), o
  detector nem roda. Nos 2 269 pedaços medidos nenhum que o detector deixaria passar estava abaixo disso.

O texto do modelo de voz é julgado pela forma e pelo detector (`looks_made_up`): "Obrigado.", "Thank you." e
"python3" ditos com fala clara são legendas. Não vira legenda:

- só códigos e símbolos ("RKA4JL –": quatro ou mais letras maiúsculas e dígitos não são palavras);
- uma resposta de uma ou duas palavras quando o detector não teve certeza (o que o modelo inventa de um som é curto:
  "Obrigado.", "Thank you.", "Hmm.");
- uma palavra repetida ("O, o, o, o.", ou uma palavra que é 60% ou mais de quatro ou mais);
- uma descrição entre colchetes ou parênteses ("[Música]", "(aplausos)");
- só hesitações, com ou sem "so", "e", "então"… ("So uhm, uh,": o que o modelo escreve para fala em outra língua que
  a escolhida);
- sozinha, uma das respostas que o modelo escreve a partir de sons ("Obrigado.", "Thank you.", "Tchau", "Legendas
  pela comunidade Amara.org"…) com menos de 1 s de fala de que o detector teve certeza: o carregador do KDE deu
  0,8 s de certeza e "Obrigado."; dita numa frase, é legenda como outra qualquer;
- mais palavras que a voz ouvida comporta: 1 mais 6 por segundo de voz (fala rápida é 4 a 6 por segundo; o modelo
  escreve uma frase inteira a partir de meio segundo de um som de jogo: "So, what do you think?").

O descanso do trabalhador (pedaços desperdiçados seguidos fazem pular os próximos) nunca pula um pedaço de que o
detector tem certeza: só os incertos.

## 3. O que foi medido

Com o modelo de voz real (LFM3-Audio pelo `kalango-agente`, numa GPU), em português e em inglês, pelo próprio código
das legendas: o teste `a_corpus_through_the_gate_and_the_model` (portão, modelo, `looks_made_up`). Pedaços de 4 s,
48 kHz estéreo. "Antes" é o código da rodada 7 (portão `voice.rs` e listas de frases), com as mesmas respostas do
modelo; no r8 ele dá exatamente os números do 8º crítico. Uma resposta que deu erro (o modelo cortado por correr) nunca
conta como legenda: o teste imprimia o erro como texto e o marcava `caption=true` (o 9º crítico viu); agora o imprime
à parte (`error=…`) e conta à parte. Os números desta tabela já os deixavam de fora (contados por script a partir das
linhas do teste).

| Conjunto | Não fala: passam o portão | Legendas falsas pt / en | Respostas cortadas (corridas) pt / en | Fala: passa o portão | Fala com legenda pt / en |
|---|---|---|---|---|---|
| r6 (do 6º crítico; o portão antigo foi ajustado nele), antes | 4 de 271 | 0 / 0 | 0 / 0 | 203 de 208 | 200 / 203 |
| r6, agora | 25 de 271 | 4 / 4 | 0 / 1 | 204 de 208 | 202 / 202 |
| r7 (do 7º crítico e os meus da rodada 7), antes | 3 de 111 | 0 / 0 | 0 / 0 | 211 de 225 | 210 / 209 |
| r7, agora | 2 de 111 | 0 / 0 | 0 / 0 | 217 de 225 | 216 / 217 |
| r8 (do 8º crítico, refeito com o gerador dele), antes | 52 de 385 | 14 / 19 | 0 / 5 | 324 de 349 | 323 / 311 |
| r8, agora | 31 de 385 | 0 / 5 | 2 / 5 | 341 de 349 | 339 / 339 |
| sons do KalangoOS (41 sons × posições × volumes, 720 pedaços), agora | 42 de 720 | 0 / 0 | 0 / 0 | — | — |
| separado h8 (olhado uma vez, com a regra antes do limite de palavras), agora | 1 de 94 | 0 / 0 | 0 / 0 | 163 de 165 | 162 / 161 |
| **separado h8b (feito depois da regra final, nunca olhado antes desta medida)**, agora | 6 de 155 | 0 / 1 | 0 / 0 | 232 de 235 | 230 / 230 |

O que sobra:

- r6: dois sinais de acessibilidade do editor ("requestSent", "taskFailed") e duas linhas de baixo ácido que o detector
  dá como fala com certeza (0,95 por mais de 250 ms); o modelo escreve "Obrigado."/"Thank you.". O portão antigo tinha
  sido ajustado nesses mesmos sons; um trecho de certeza mais longo os tiraria, mas tira palavras curtas reais (medido:
  384 ms deixam 2 + 2 falsas e perdem 6 legendas de fala em português e 5 em inglês no r6).
- r8: as 5 falsas em inglês são do "metal que imita fala" sintético do crítico (4) e um sinal; nenhuma em português.
- h8b: uma, em inglês, sobre um som do KalangoOS ("So, what do you think?", 5 palavras em 0,5 s de voz).
- Fala perdida: vozes subidas 2,3 vezes (esquilo) no r7, falas de cinema do Lineage II com efeitos (8 de 50 no r8; o
  portão antigo deixava 4 delas passar e o modelo escrevia 2), um sussurro, uma fala sob música a 0 dB e uma a
  −54 dBFS no r7.

Fala sob música alta (o achado 3 do 8º crítico), no r8: órgão 6 dB abaixo 8 de 8 (antes 0 de 8), música do jogo no
mesmo volume 12 de 12 (antes 5 de 12 entre 0 e −6 dB), pad 12 dB abaixo 8 de 8 (antes 6 de 8), música do jogo 10, 15 e
20 dB abaixo 12 de 12 cada; no h8b, música 6 dB abaixo 24 de 25, sussurro 14 de 14, salão 27 de 28, −50 dBFS 27 de 28,
sobre um som do sistema 28 de 28.

De ponta a ponta (a janela, o serviço e o modelo reais, o microfone de teste num PipeWire privado), está no relatório do
commit.

### Rodada 9: a regra mais justa

Medido do mesmo jeito (modelo real, pt/en, o teste que agora conta erro à parte), antes = a regra da rodada 8,
agora = a de hoje (códigos, hesitações, respostas de sons, 1 + 6 palavras por segundo de voz). O r9 é o conjunto do
9º crítico (sons do KDE Ocean, sintéticos novos, fala invertida, canto); o h9 foi feito depois da regra pronta e não
foi olhado antes desta medida.

| Conjunto | Legendas falsas pt / en (antes → agora) | Fala com legenda pt / en (antes → agora) |
|---|---|---|
| r9, não fala (239) | 3 / 3 → **0 / 0** | — |
| r9, fala (227) | — | 223 / 222 → 223 / 174 |
| r9, fala invertida (12) | 12 / 12 → 12 / 6 | — |
| r9, canto (11) | — | 10 / 10 → 10 / 9 (a letra: fica) |
| r8, não fala (385) / fala (349) | 0 / 5 → 0 / 4 | 339 / 339 → 339 / 328 |
| h8 (94 / 165) | 0 / 0 → 0 / 0 | 162 / 161 → 162 / 154 |
| h8b (155 / 235) | 0 / 1 → 0 / 0 | 230 / 230 → 229 / 230 |
| **h9, nunca olhado (183 / 233)** | 2 / 10 → **0 / 2** | 213 / 214 → 211 / 211 |

As legendas em inglês que somem da fala são, quase todas, hesitações: fala em português com o idioma em inglês vira
"So uhm," (46 vezes no r9), "So uhm, uh," (13) e afins, que não são legenda. Em português, a fala perde 2 legendas no
h9 e 1 no h8b ("Obrigado." de 1,2 s de uma voz do Lineage II, com menos de 1 s de certeza). Fala invertida ainda vira
texto inventado: o detector a ouve como fala e o modelo escreve palavras numa língua real.

De ponta a ponta (o mkmic.py do crítico: o som de carregador do KDE 4 vezes no microfone, entre falas), duas vezes:
nenhuma deixa durante os sons (antes: "Obrigado." ×2, e "Obrigado." ×2 + "RKA4JL –").

### Rodada 10: fala baixa e fala de sala

O 10º crítico mediu que a fala baixa se perdia no portão (de 18 pedaços que o modelo legenda limpos: −40 dBFS 16,
−45 dBFS 14, −50 dBFS 13, −55 dBFS 2 de 6; o "−50 dBFS 27 de 28" acima vale para o h8b, de fala mais cheia) e que o
limite de palavras derrubava frases certas quando o detector subestimava a voz (sala, fala baixa). Com o ganho e a voz
medida de ponta a ponta (modelo real, pt/en; antes = rodada 9):

| Conjunto | Antes | Agora |
|---|---|---|
| r10, os 18 trechos a −40, −45 e −50 dBFS (54) | legendas 42 / 43 | **54 / 54** |
| r10, sala RT60 0,8 e 1,5 s, música, ruído (126) | 82 / 81 | 83 / 82 |
| r10, condições extremas (69) | 27 / 26 | 33 / 34 |
| r10, não fala nova (36) | 0 / 0 falsas | 0 / 0 |
| r9, não fala (239) | 0 / 0 falsas | 0 / 0 (passam o portão 43 → 51) |
| r9, fala (227) | 223 / 174 | 224 / 175 |
| h9 (183 / 233) | 0 / 2 falsas; 211 / 211 | 0 / 2 falsas; 212 / 212 |
| h8b (155 / 235) | 0 / 0 falsas; 229 / 230 | 0 / 0 falsas; 230 / 231 |
| r8 (385 / 349) | 0 / 4 falsas; 339 / 328 | 0 / 5 falsas; 339 / 328 |

O que ainda se perde (as condições extremas do r10): sala enorme (RT60 2,5 s) 1 de 7 passa o portão e dá 1 legenda;
sussurro LPC 5 de 11 passam e dão 4 (pt) / 5 (en); "Próximo." numa sala grande vem certo, mas, com uma ou duas
palavras e o detector sem certeza, não vira legenda (abrir isso traria de volta o "Obrigado." dos sons). A fala abaixo
de −55 dBFS não foi medida de novo nesta rodada.

### Rodada 11: fala abafada e frases repetidas

O ganho da rodada 10 fazia o detector ouvir também fala abafada (uma TV na outra sala, alguém atrás de uma porta: o
corpus do 11º crítico, quatro falas por um passa-baixa de 500 Hz ou 1 kHz, sala de 0,5/0,8 s, a −46/−52/−56 dBFS), e o
modelo escrevia frases que ninguém disse ("O nosso foco é a justiça, a verdade e a paz."). Agora:

- uma resposta de um pedaço levantado pelo ganho cujo som perdeu o que distingue a fala não é legenda: nos 40% mais
  altos dos passos de 32 ms, a energia de 1,5 a 4 kHz (as consoantes) mais de 35 dB abaixo da de 100 Hz a 1 kHz
  (`clarity_db`). Medido: fala limpa, baixa, de sala, ao telefone, cantada, de −23 dB para cima (3 de 233 pedaços do
  h9, vozes abaixadas de tom, abaixo de −35); a mesma fala pelo passa-baixa, de −45 a −99 dB;
- uma resposta que repete uma frase ("It is the truth. It is the truth. It is the truth.": duas ou mais palavras três
  vezes, ou a mesma frase de três ou mais duas vezes e a maior parte da resposta) não é legenda.

Medido com o modelo real (pt/en), antes (rodada 10) → agora:

| Conjunto | Antes | Agora |
|---|---|---|
| abafada (48: TV/porta) | 25 passam o portão, 37 legendas (quase todas inventadas) | 25 passam, **0 legendas** |
| abafada, outros (15) | 2 | 0 |
| fala baixa inteligível do r11 (71) | 33 / 34 | 33 / 34 |
| fala de sala do r11 (27) | 21 (pt) | 21 / 18 |
| fala baixa limpa do r10 (54) | 54 / 54 | 54 / 54 |
| r10 extremos (69) | 33 / 34 | 33 / 34 |
| não fala nova do r11 (241) e do r10 (36) | 0 / 0 | 0 / 0 |
| r9 não fala (239) | 0 / 0 | 0 / 0 |
| r9 fala (227) | 224 / 175 | 223 / 175 |
| r9 canto (11) | 10 / 9 | 9 / 8 (a letra repete) |
| h9 (183 / 233) | 0 / 2 falsas; 212 / 212 | 0 / 2 falsas; 212 / 212 |

O preço: fala abafada que ainda se entende (as de passa-baixa de 1 kHz, numa sala pequena, a −46 dBFS) também não vira
mais legenda; o modelo, com ela, acertava só pedaços ("A memória de uma placa antiga guarda…" virava "O modelo de uma
plataforma…"). Uma frase cantada que se repete pode cair pela regra de repetição.

### Rodada 12: abafada sobre chiado, ventilador, teclado, ou alta

O teste da rodada 11 (a razão das bandas em todo o pedaço) só funcionava sobre silêncio digital: o chiado de um
microfone de verdade enche 1,5–4 kHz, e a fala abafada passava como clara. Agora (`muffled`, para todo pedaço, com ou
sem ganho): os passos de fala (probabilidade 0,5 ou mais) contra o chão de ruído do próprio pedaço (os passos abaixo de
0,2; com menos de 3, o décimo mais baixo), com medianas (os cliques de um teclado não contam). A fala que se entende
levanta as duas bandas acima do chão; a abafada levanta a de 100 Hz–1 kHz e quase nada a de 1,5–4 kHz. Abafado: a banda
alta sobe menos de 3 dB acima do chão enquanto a baixa sobe 20 dB a mais que ela; ou, sobre silêncio, a alta mais de
35 dB abaixo da baixa.

Medido com o modelo real (pt/en). Antes = os números do 12º crítico no corpus dele; agora = no corpus refeito com o
gerador dele (as frases de TTS dele não estavam mais no disco: os mesmos efeitos sobre falas reais daqui, em
português e em inglês; o mesmo número de pedaços por família):

| Conjunto | Antes (crítico) | Agora |
|---|---|---|
| abafada (LP 600 Hz/1 kHz, sala 0,6 s, −50 dBFS) + chiado −85/−80/−75/−70 dBFS (8 cada) | 0/0, 1/2, 8/7, 8/8 | 0/0 nas quatro |
| TV abafada + chiado −68 (32) | 22 pt / 14 en | 2 / 2 |
| abafada + ventilador/zumbido −47 (16) | 8 / 8 | 0 / 0 |
| abafada + teclado (32) | 8 / 8 | 0 / 0 |
| abafada alta, −16 dBFS (16) | 13 / 10 | 0 / 0 |
| fala limpa, GSM, Opus 6k, codec2, MP3 8k, criança, gritada, balbúrdia, duas vozes (12 cada) | 14/14 cada | 12/12 cada (MP3: 12/11) |
| fala longe (1 s de sala + chiado) (12) | 14/14 | 10 / 10 |
| fala dos vídeos (8), longe (8), GSM (8) | — | 6/6, 3/4, 7/7 |
| r11 abafada (48) | 0 | 0 |
| r10 fala baixa limpa (54) | 54 / 54 | 54 / 54 |
| r9 fala (155) | 152 / 119 | 147 / 114 |
| h9 (183 / 233) | 0/2 falsas; 212/212 | **0/0** falsas; 212/212 |

O preço: no r9, 5 pedaços de fala viram "abafados" (um podcast com música por baixo, uma voz de telefone muito
estreita: a banda alta não sobe acima do chão) e não viram legenda.

### Limites conhecidos do detector (medidos na rodada 11)

- **Fala gritada de dublagem** (o trecho "My passport, Jessica!" do r11): o Silero não a ouve como fala nem limpa, a
  −20 dBFS: a probabilidade passa de 0,5 em só 5 passos (160 ms, máximo 0,83), menos que os 250 ms do portão; mais
  baixa, nem chega a 0,3; com corte digital (19% das amostras no teto), 4 passos. Baixar o portão para 160 ms deixaria
  passar mais sons que não são fala (medido na rodada 8: no r8, 31 → 49 sons); fica como limite.
- **Eco longo**: numa sala de 1,8 s, 4 de 9 pedaços passam o portão, e do trecho u3a os 3 que passam saem errados; numa
  de 2,5 s, 1 de 7. Sussurro (LPC): 5 de 11.
- **Fala muito curta sem certeza** ("Próximo." numa sala grande): o texto vem certo, mas uma ou duas palavras sem a
  certeza do detector não viram legenda (é o que segura o "Obrigado." dos sons).
- **Fala abafada que ainda se entende**: não vira legenda (ver acima).

## 4. Custo

Medido em release, numa linha (o tract roda o detector na linha do trabalhador das legendas): 36 pedaços de 4 s em
5,5 s, uns 0,15 s de CPU por pedaço, perto de 4% de um núcleo enquanto as legendas estão ligadas. Num pedaço em
silêncio (abaixo de −70 dBFS) o detector nem roda. Carregar o modelo leva dezenas de milissegundos, quando as legendas
são ligadas. O modelo ocupa 2,8 MB do binário.

Memória: os buffers do portão (o pedaço a 16 kHz e as probabilidades) são reusados de pedaço em pedaço, mas o tract
cria os tensores de saída de cada passo (125 por pedaço): o trabalhador das legendas aloca a cada pedaço (ver
`docs/DESEMPENHO.md`, "Alocações por quadro").
