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
5. **Cascas honestas** (estado vazio verdadeiro + o que falta no motor): Áudio (mixer completo), Controle, Diretor IA,
   Editor de cena e fonte, Integração com o sistema, Legendas ao vivo, Transmissão.

## Regras
Identificadores em inglês; textos pt-BR por `tr("English")`; sem sombras; cantos 8/6/4; telas que se ajustam; cores só
dos tokens; Inter; nada de IO no fio do GTK; texto do compositor é dado (escapado); nada de dado inventado na tela.
Fidelidade medida contra o ouro 1:1 (comparação tolerante a 1 px: 1,5 % larga, 3 % estreita).
